//! Direct in-process Rust WinRT `UserNotificationListener` service.
//! Replaces the PowerShell/WPF `NotificationPopup.ps1` host with event-driven
//! `NotificationChanged` callbacks + async `GetNotificationsAsync(Toast)` + `RemoveNotification`.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use windows::ApplicationModel::AppDisplayInfo;
use windows::Foundation::{Size, TypedEventHandler};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamWithContentType};
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{NotificationKinds, UserNotificationChangedEventArgs};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SHCreateMemStream, SIIGBF_ICONONLY,
};
use windows::core::HSTRING;

use crate::event_bus::EventSender;
use caelestia_core::state::{NotificationItem, SharedBitmap, ShellEvent};

const LOGO_TARGET_PX: u32 = 64;
const LOGO_CACHE_LIMIT: usize = 64;
const MAX_LOGO_BYTES: u64 = 4 * 1024 * 1024;

pub enum NotifCommand {
    Refresh,
    Dismiss(u32),
    ClearAll,
}

#[derive(Clone)]
pub struct NotificationController {
    tx: Sender<NotifCommand>,
}

impl NotificationController {
    pub fn refresh(&self) {
        let _ = self.tx.send(NotifCommand::Refresh);
    }
    pub fn dismiss(&self, id: u32) {
        let _ = self.tx.send(NotifCommand::Dismiss(id));
    }
    pub fn clear_all(&self) {
        let _ = self.tx.send(NotifCommand::ClearAll);
    }
}

pub fn spawn_notification_service(sender: EventSender) -> NotificationController {
    let (tx, rx) = mpsc::channel();
    let tx_clone = tx.clone();
    thread::Builder::new()
        .name("winrt-notifs".into())
        .spawn(move || notif_thread(sender, tx_clone, rx))
        .ok();
    NotificationController { tx }
}

fn notif_thread(sender: EventSender, tx: Sender<NotifCommand>, rx: Receiver<NotifCommand>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let Ok(listener) = UserNotificationListener::Current() else {
        return;
    };
    if listener.GetAccessStatus().ok() != Some(UserNotificationListenerAccessStatus::Allowed) {
        // Attempt one non-blocking status check; do not crash if denied
        return;
    }

    let tx_ev = tx.clone();
    let _ = listener.NotificationChanged(&TypedEventHandler::<
        UserNotificationListener,
        UserNotificationChangedEventArgs,
    >::new(move |_, _| {
        let _ = tx_ev.send(NotifCommand::Refresh);
        Ok(())
    }));

    let mut seen_ids: HashSet<u32> = HashSet::new();
    let mut logo_cache = LogoCache::new(LOGO_CACHE_LIMIT);
    let mut initial_loaded = false;
    let _ = tx.send(NotifCommand::Refresh);

    while let Ok(cmd) = rx.recv() {
        match cmd {
            NotifCommand::Dismiss(id) => {
                let _ = listener.RemoveNotification(id);
                let _ = tx.send(NotifCommand::Refresh);
            }
            NotifCommand::ClearAll => {
                if let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) {
                    if let Ok(list) = op.get() {
                        for n in list {
                            if let Ok(id) = n.Id() {
                                let _ = listener.RemoveNotification(id);
                            }
                        }
                    }
                }
                let _ = tx.send(NotifCommand::Refresh);
            }
            NotifCommand::Refresh => {
                let Ok(items) = read_notification_items(&listener, &mut logo_cache) else {
                    continue;
                };

                let mut newest_toast = None;
                if initial_loaded {
                    for it in &items {
                        if !seen_ids.contains(&it.id) {
                            newest_toast = Some(it.clone());
                            break;
                        }
                    }
                }
                seen_ids.clear();
                for it in &items {
                    seen_ids.insert(it.id);
                }
                initial_loaded = true;

                sender.send(ShellEvent::NotificationsUpdated { items, newest_toast });
            }
        }
    }
}

fn read_notification_items(
    listener: &UserNotificationListener,
    logo_cache: &mut LogoCache,
) -> windows::core::Result<Vec<NotificationItem>> {
    let list = listener.GetNotificationsAsync(NotificationKinds::Toast)?.get()?;
    let mut items: Vec<(i64, NotificationItem)> = Vec::new();
    for n in list {
        let Ok(id) = n.Id() else { continue };
        let app_info = n.AppInfo().ok();
        let display_info = app_info.as_ref().and_then(|ai| ai.DisplayInfo().ok());
        let app_name = display_info
            .as_ref()
            .and_then(|di| di.DisplayName().ok())
            .map(|h| h.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Notification".into());
        let icon = app_info.as_ref().and_then(|ai| {
            let aumid = ai.AppUserModelId().ok().map(|h| h.to_string()).unwrap_or_default();
            logo_cache.get_or_load(&aumid, || {
                display_info.as_ref().and_then(load_app_logo).or_else(|| shell_logo(&aumid))
            })
        });
        let creation = n.CreationTime().map(|t| t.UniversalTime).unwrap_or(0);

        let mut texts: Vec<String> = Vec::new();
        if let Ok(notif) = n.Notification() {
            if let Ok(vis) = notif.Visual() {
                if let Ok(binding) = vis.GetBinding(&HSTRING::from("ToastGeneric")) {
                    if let Ok(els) = binding.GetTextElements() {
                        for el in els {
                            if let Ok(t) = el.Text() {
                                let s = t.to_string();
                                if !s.is_empty() {
                                    texts.push(s);
                                }
                            }
                        }
                    }
                }
            }
        }

        let title = texts.first().cloned().unwrap_or_else(|| app_name.clone());
        let body = if texts.len() > 1 {
            texts[1..].join(" ")
        } else {
            String::new()
        };

        items.push((
            creation,
            NotificationItem {
                id,
                app_name,
                title,
                body,
                time_label: format_filetime_hm(creation),
                icon,
            },
        ));
    }

    // Newest first
    items.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(items.into_iter().map(|(_, i)| i).collect())
}

struct LogoCache {
    capacity: usize,
    entries: VecDeque<(String, Option<SharedBitmap>)>,
}

impl LogoCache {
    fn new(capacity: usize) -> Self {
        Self { capacity, entries: VecDeque::with_capacity(capacity) }
    }

    fn get_or_load(
        &mut self,
        aumid: &str,
        load: impl FnOnce() -> Option<SharedBitmap>,
    ) -> Option<SharedBitmap> {
        if aumid.is_empty() || self.capacity == 0 {
            return load();
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == aumid) {
            let entry = self.entries.remove(pos)?;
            let icon = entry.1.clone();
            self.entries.push_front(entry);
            return icon;
        }
        let icon = load();
        if self.entries.len() >= self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front((aumid.to_owned(), icon.clone()));
        icon
    }
}

fn load_app_logo(display_info: &AppDisplayInfo) -> Option<SharedBitmap> {
    let logo_ref = display_info
        .GetLogo(Size { Width: LOGO_TARGET_PX as f32, Height: LOGO_TARGET_PX as f32 })
        .ok()?;
    let stream = logo_ref.OpenReadAsync().ok()?.get().ok()?;
    let bytes = read_stream_bytes(&stream)?;
    decode_logo_bytes(&bytes)
}

/// Most desktop apps give no logo, but their Start menu entry has an icon.
fn shell_logo(aumid: &str) -> Option<SharedBitmap> {
    if aumid.is_empty() {
        return None;
    }
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(format!("shell:AppsFolder\\{aumid}")), None).ok()?;
        let size = SIZE { cx: LOGO_TARGET_PX as i32, cy: LOGO_TARGET_PX as i32 };
        let bitmap = item.GetImage(size, SIIGBF_ICONONLY).ok()?;
        let pixels = bitmap_bgra(bitmap);
        let _ = DeleteObject(bitmap.into());
        pixels
    }
}

/// Top-down BGRA from a 32-bit shell bitmap, which is already premultiplied.
unsafe fn bitmap_bgra(bitmap: HBITMAP) -> Option<SharedBitmap> {
    let mut info = BITMAP::default();
    let size = std::mem::size_of::<BITMAP>() as i32;
    if unsafe { GetObjectW(bitmap.into(), size, Some((&mut info as *mut BITMAP).cast())) } == 0 {
        return None;
    }
    let (w, h) = (info.bmWidth, info.bmHeight.abs());
    if !(1..=512).contains(&w) || !(1..=512).contains(&h) {
        return None;
    }
    let mut header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (w * h * 4) as usize];
    let dc = unsafe { CreateCompatibleDC(None) };
    let lines = unsafe {
        GetDIBits(dc, bitmap, 0, h as u32, Some(pixels.as_mut_ptr().cast()), &mut header, DIB_RGB_COLORS)
    };
    let _ = unsafe { DeleteDC(dc) };
    if lines == 0 {
        return None;
    }
    // Bitmaps without an alpha channel would otherwise be invisible.
    if pixels.chunks_exact(4).all(|px| px[3] == 0) {
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Some(SharedBitmap::new((w as u32, h as u32, pixels)))
}

fn read_stream_bytes(stream: &IRandomAccessStreamWithContentType) -> Option<Vec<u8>> {
    let size = stream.Size().ok()?;
    if size == 0 || size > MAX_LOGO_BYTES {
        return None;
    }
    let total = size as usize;
    let reader = DataReader::CreateDataReader(stream).ok()?;
    let mut bytes = Vec::with_capacity(total);
    while bytes.len() < total {
        let remaining = (total - bytes.len()) as u32;
        let loaded = reader.LoadAsync(remaining).ok()?.get().ok()? as usize;
        if loaded == 0 {
            break;
        }
        let start = bytes.len();
        bytes.resize(start + loaded, 0);
        reader.ReadBytes(&mut bytes[start..]).ok()?;
    }
    if bytes.is_empty() {
        return None;
    }
    Some(bytes)
}

fn fit_logo_size(w: u32, h: u32, max_px: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 || max_px == 0 {
        return None;
    }
    if w <= max_px && h <= max_px {
        return Some((w, h));
    }
    if w >= h {
        let scaled_h =
            ((u64::from(h) * u64::from(max_px) + u64::from(w) / 2) / u64::from(w)).max(1) as u32;
        Some((max_px, scaled_h))
    } else {
        let scaled_w =
            ((u64::from(w) * u64::from(max_px) + u64::from(h) / 2) / u64::from(h)).max(1) as u32;
        Some((scaled_w, max_px))
    }
}

fn decode_logo_bytes(bytes: &[u8]) -> Option<SharedBitmap> {
    if bytes.is_empty() {
        return None;
    }
    unsafe {
        let mem = SHCreateMemStream(Some(bytes))?;
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = wic
            .CreateDecoderFromStream(&mem, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut orig_w, mut orig_h) = (0u32, 0u32);
        frame.GetSize(&mut orig_w, &mut orig_h).ok()?;
        let (dst_w, dst_h) = fit_logo_size(orig_w, orig_h, LOGO_TARGET_PX)?;

        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;

        let stride = dst_w.checked_mul(4)?;
        let mut bgra = vec![0u8; stride.checked_mul(dst_h)? as usize];
        if dst_w != orig_w || dst_h != orig_h {
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler.Initialize(&conv, dst_w, dst_h, WICBitmapInterpolationModeFant).ok()?;
            scaler.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
        } else {
            conv.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
        }
        Some(SharedBitmap::new((dst_w, dst_h, bgra)))
    }
}

fn format_filetime_hm(universal_time_100ns: i64) -> String {
    if universal_time_100ns <= 0 {
        return String::new();
    }
    unsafe {
        let ft = windows::Win32::Foundation::FILETIME {
            dwLowDateTime: (universal_time_100ns as u64 & 0xFFFF_FFFF) as u32,
            dwHighDateTime: ((universal_time_100ns as u64) >> 32) as u32,
        };
        let mut local_ft = windows::Win32::Foundation::FILETIME::default();
        let mut st = windows::Win32::Foundation::SYSTEMTIME::default();
        if windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime(&ft, &mut local_ft).is_ok()
            && windows::Win32::System::Time::FileTimeToSystemTime(&local_ft, &mut st).is_ok()
        {
            return format!("{:02}:{:02}", st.wHour, st.wMinute);
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn logo_cache_reuses_entries_caches_failures_and_evicts_lru() {
        let mut cache = LogoCache::new(2);
        let mut loads = 0usize;
        let bmp_a = SharedBitmap::new((1, 1, vec![1, 2, 3, 255]));
        let bmp_c = SharedBitmap::new((1, 1, vec![4, 5, 6, 255]));

        let a1 = cache.get_or_load("App.A", || {
            loads += 1;
            Some(bmp_a.clone())
        });
        let a2 = cache.get_or_load("App.A", || {
            loads += 1;
            None
        });
        assert_eq!(loads, 1);
        assert!(Arc::ptr_eq(a1.as_ref().unwrap(), a2.as_ref().unwrap()));

        // Negative result is cached so repeated refreshes do not retry decoding.
        assert!(cache.get_or_load("App.Missing", || {
            loads += 1;
            None
        }).is_none());
        assert!(cache.get_or_load("App.Missing", || {
            loads += 1;
            Some(bmp_c.clone())
        }).is_none());
        assert_eq!(loads, 2);

        // Touch App.A so App.Missing becomes least recently used, then insert App.C.
        assert!(cache.get_or_load("App.A", || {
            loads += 1;
            None
        }).is_some());
        assert!(cache.get_or_load("App.C", || {
            loads += 1;
            Some(bmp_c.clone())
        }).is_some());
        assert_eq!(loads, 3);
        assert_eq!(cache.entries.len(), 2);

        // App.A stayed cached; App.Missing was evicted and invokes loader again.
        assert!(cache.get_or_load("App.A", || {
            loads += 1;
            None
        }).is_some());
        assert_eq!(loads, 3);
        assert!(cache.get_or_load("App.Missing", || {
            loads += 1;
            None
        }).is_none());
        assert_eq!(loads, 4);

        // Empty AUMID is never cached.
        assert!(cache.get_or_load("", || {
            loads += 1;
            None
        }).is_none());
        assert!(cache.get_or_load("", || {
            loads += 1;
            None
        }).is_none());
        assert_eq!(loads, 6);
    }

    #[test]
    fn fit_logo_size_caps_dimensions_and_preserves_aspect() {
        assert_eq!(fit_logo_size(0, 64, 64), None);
        assert_eq!(fit_logo_size(44, 44, 64), Some((44, 44)));
        assert_eq!(fit_logo_size(64, 64, 64), Some((64, 64)));
        assert_eq!(fit_logo_size(150, 150, 64), Some((64, 64)));
        assert_eq!(fit_logo_size(128, 64, 64), Some((64, 32)));
        assert_eq!(fit_logo_size(64, 128, 64), Some((32, 64)));
    }

    fn make_rgba32_bmp(width: u32, height: u32, bgra_pixel: [u8; 4]) -> Vec<u8> {
        let pixel_bytes = (width * height * 4) as usize;
        let header_size = 14u32 + 108u32;
        let file_size = header_size + pixel_bytes as u32;
        let mut out = Vec::with_capacity(file_size as usize);
        // BITMAPFILEHEADER
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&file_size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&header_size.to_le_bytes());
        // BITMAPV4HEADER (108 bytes) with BI_BITFIELDS for straight BGRA
        out.extend_from_slice(&108u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(-(height as i32)).to_le_bytes()); // top-down
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // xppm
        out.extend_from_slice(&0u32.to_le_bytes()); // yppm
        out.extend_from_slice(&0u32.to_le_bytes()); // clrUsed
        out.extend_from_slice(&0u32.to_le_bytes()); // clrImportant
        out.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // R mask
        out.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G mask
        out.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // B mask
        out.extend_from_slice(&0xFF00_0000u32.to_le_bytes()); // A mask
        out.extend_from_slice(b"BGRs"); // LCS_sRGB
        out.resize(header_size as usize, 0);
        for _ in 0..(width * height) {
            out.extend_from_slice(&bgra_pixel);
        }
        out
    }

    #[test]
    fn decode_logo_bytes_outputs_premultiplied_bgra_and_downscales() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        assert!(decode_logo_bytes(&[]).is_none());
        assert!(decode_logo_bytes(b"not an image").is_none());

        // Straight BGRA (B=200, G=100, R=50, A=128) -> premultiplied ~(100, 50, 25, 128).
        let bmp = make_rgba32_bmp(128, 64, [200, 100, 50, 128]);
        let decoded = decode_logo_bytes(&bmp).expect("valid bmp should decode");
        assert_eq!((decoded.0, decoded.1), (64, 32));
        assert_eq!(decoded.2.len(), 64 * 32 * 4);
        let px = &decoded.2[0..4];
        assert!((px[0] as i16 - 100).abs() <= 1, "B premult: {px:?}");
        assert!((px[1] as i16 - 50).abs() <= 1, "G premult: {px:?}");
        assert!((px[2] as i16 - 25).abs() <= 1, "R premult: {px:?}");
        assert_eq!(px[3], 128);
    }

    #[test]
    #[ignore]
    fn live_notification_listener_access_and_icons() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let listener = match UserNotificationListener::Current() {
            Ok(l) => l,
            Err(err) => {
                println!("UserNotificationListener::Current failed: 0x{:08x}", err.code().0 as u32);
                return;
            }
        };
        let status = listener.GetAccessStatus();
        match &status {
            Ok(s) => {
                let label = match *s {
                    UserNotificationListenerAccessStatus::Unspecified => "Unspecified",
                    UserNotificationListenerAccessStatus::Allowed => "Allowed",
                    UserNotificationListenerAccessStatus::Denied => "Denied",
                    other => {
                        println!("UserNotificationListener access status: Unknown({})", other.0);
                        "Unknown"
                    }
                };
                if label != "Unknown" {
                    println!("UserNotificationListener access status: {label}");
                }
            }
            Err(err) => {
                println!("GetAccessStatus failed: 0x{:08x}", err.code().0 as u32);
            }
        }

        let mut cache = LogoCache::new(LOGO_CACHE_LIMIT);
        match read_notification_items(&listener, &mut cache) {
            Ok(items) => {
                let with_icon = items.iter().filter(|it| it.icon.is_some()).count();
                println!(
                    "notifications_seen={} with_icon={} cache_entries={}",
                    items.len(),
                    with_icon,
                    cache.entries.len()
                );
            }
            Err(err) => {
                println!("GetNotificationsAsync failed: 0x{:08x}", err.code().0 as u32);
            }
        }
    }
}

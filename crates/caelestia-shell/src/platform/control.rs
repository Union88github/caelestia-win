//! Persistent hidden Win32 control host (`CaelestiaShellControlWnd`) owning global
//! hotkeys, cross-process CLI control commands, Explorer `TaskbarCreated` recovery,
//! and Caelestia Win's own system tray icon and context menu.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, FindWindowW, GetCursorPos,
    GetWindowLongPtrW, PostMessageW, RegisterClassW, RegisterWindowMessageW, SendMessageTimeoutW,
    SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, GWLP_USERDATA, HICON, ICONINFO,
    MF_SEPARATOR, MF_STRING, MSGFLT_ALLOW, SMTO_ABORTIFHUNG, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_CONTEXTMENU, WM_HOTKEY, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use caelestia_core::config::HotkeyConfig;
use caelestia_core::state::{ShellControlCommand, ShellEvent};

use crate::platform::hotkeys;

const CONTROL_CLASS_NAME: PCWSTR = w!("CaelestiaShellControlWnd");
const TRAY_ICON_UID: u32 = 1;
const TRAY_ICON_SIZE: usize = 32;
const WM_TRAY_CALLBACK: u32 = WM_USER + 0x40;

const IDM_TOGGLE: usize = 1001;
const IDM_REFRESH_TRAY: usize = 1002;
const IDM_SETTINGS: usize = 1003;
const IDM_RESTART: usize = 1004;
const IDM_EXIT: usize = 1005;

const CMD_TOGGLE_BAR: u32 = 1;
const CMD_SHOW_BAR: u32 = 2;
const CMD_HIDE_BAR: u32 = 3;
const CMD_WAKE_IF_HIDDEN: u32 = 4;
const CMD_RESTART: u32 = 5;
const CMD_EXIT: u32 = 6;
const CMD_REFRESH_TRAY: u32 = 7;
const CMD_OPEN_SETTINGS: u32 = 8;

fn control_message_id() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("CaelestiaWinControlCommand")) })
}

fn taskbar_created_message_id() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn command_to_code(cmd: ShellControlCommand) -> u32 {
    match cmd {
        ShellControlCommand::ToggleBar => CMD_TOGGLE_BAR,
        ShellControlCommand::ShowBar => CMD_SHOW_BAR,
        ShellControlCommand::HideBar => CMD_HIDE_BAR,
        ShellControlCommand::WakeIfHidden => CMD_WAKE_IF_HIDDEN,
        ShellControlCommand::Restart => CMD_RESTART,
        ShellControlCommand::Exit => CMD_EXIT,
        ShellControlCommand::RefreshTray => CMD_REFRESH_TRAY,
        ShellControlCommand::OpenSettings => CMD_OPEN_SETTINGS,
    }
}

fn code_to_command(code: u32) -> Option<ShellControlCommand> {
    match code {
        CMD_TOGGLE_BAR => Some(ShellControlCommand::ToggleBar),
        CMD_SHOW_BAR => Some(ShellControlCommand::ShowBar),
        CMD_HIDE_BAR => Some(ShellControlCommand::HideBar),
        CMD_WAKE_IF_HIDDEN => Some(ShellControlCommand::WakeIfHidden),
        CMD_RESTART => Some(ShellControlCommand::Restart),
        CMD_EXIT => Some(ShellControlCommand::Exit),
        CMD_REFRESH_TRAY => Some(ShellControlCommand::RefreshTray),
        CMD_OPEN_SETTINGS => Some(ShellControlCommand::OpenSettings),
        _ => None,
    }
}

fn parse_cli_control_flag(args: &[String]) -> Option<std::result::Result<ShellControlCommand, String>> {
    let mut found: Option<(ShellControlCommand, &str)> = None;
    for arg in args.iter().skip(1) {
        let cmd = match arg.as_str() {
            "--toggle" => ShellControlCommand::ToggleBar,
            "--hide" | "--off" => ShellControlCommand::HideBar,
            "--show" | "--on" => ShellControlCommand::ShowBar,
            "--restart" => ShellControlCommand::Restart,
            "--exit" | "--quit" => ShellControlCommand::Exit,
            "--refresh-tray" => ShellControlCommand::RefreshTray,
            _ => continue,
        };
        if let Some((prev_cmd, prev_flag)) = found {
            if prev_cmd != cmd {
                return Some(Err(format!(
                    "Conflicting control flags: '{prev_flag}' and '{arg}' cannot be used together."
                )));
            }
        } else {
            found = Some((cmd, arg.as_str()));
        }
    }
    found.map(|(cmd, _)| Ok(cmd))
}

fn find_control_window() -> Option<HWND> {
    unsafe {
        FindWindowW(CONTROL_CLASS_NAME, PCWSTR::null())
            .ok()
            .filter(|h| !h.is_invalid() && !h.0.is_null())
    }
}

fn send_command_to_hwnd(hwnd: HWND, cmd: ShellControlCommand) -> bool {
    let msg = control_message_id();
    if msg == 0 {
        return false;
    }
    let mut result = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(command_to_code(cmd) as usize),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            1000,
            Some(&mut result),
        )
    };
    sent.0 != 0 && result == 1
}

/// Handles one-shot CLI control flags (`--toggle`, `--hide`, `--off`, `--show`,
/// `--on`, `--restart`, `--exit`, `--quit`, `--refresh-tray`).
///
/// Returns:
/// - `None` when no control flag is present.
/// - `Some(Ok(true))` when the command was fully handled and the process should exit.
/// - `Some(Ok(false))` when the process should continue launching a fresh instance.
/// - `Some(Err(msg))` on conflicting flags or when the command could not be delivered.
pub fn handle_cli_control(args: &[String]) -> Option<std::result::Result<bool, String>> {
    let cmd = match parse_cli_control_flag(args)? {
        Ok(c) => c,
        Err(e) => return Some(Err(e)),
    };

    if let Some(hwnd) = find_control_window() {
        return if send_command_to_hwnd(hwnd, cmd) {
            Some(Ok(true))
        } else {
            Some(Err("Failed to deliver control command to running Caelestia Win instance.".into()))
        };
    }

    match cmd {
        ShellControlCommand::ShowBar
        | ShellControlCommand::Restart
        | ShellControlCommand::ToggleBar => Some(Ok(false)),
        ShellControlCommand::HideBar | ShellControlCommand::Exit => Some(Ok(true)),
        ShellControlCommand::RefreshTray => {
            Some(Err("Caelestia Win is not currently running.".into()))
        }
        ShellControlCommand::WakeIfHidden | ShellControlCommand::OpenSettings => Some(Ok(false)),
    }
}

/// Signals an existing Caelestia Win instance to wake if its bar is currently hidden.
pub fn notify_running_instance_wake() -> bool {
    find_control_window().is_some_and(|hwnd| send_command_to_hwnd(hwnd, ShellControlCommand::WakeIfHidden))
}

struct OwnedIcon(HICON);

impl OwnedIcon {
    fn raw(&self) -> HICON {
        self.0
    }
}

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// Generates a 32x32 top-down BGRA8 pixel buffer for the Caelestia Win tray icon.
fn build_tray_icon_pixels(enabled: bool) -> Vec<u8> {
    let size = TRAY_ICON_SIZE;
    let mut pixels = vec![0u8; size * size * 4];
    let center = (size as f32 - 1.0) * 0.5;
    let outer_r = 13.5f32;
    let ring_inner_r = 11.2f32;
    let moon_r = 8.4f32;
    let cutout_r = 6.9f32;
    let cutout_cx = center + 3.6;
    let cutout_cy = center - 2.3;

    let clamp01 = |v: f32| v.clamp(0.0, 1.0);
    let blend = |dst: &mut [u8], r: f32, g: f32, b: f32, a: f32| {
        let sa = clamp01(a);
        if sa <= 0.001 {
            return;
        }
        let da = dst[3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.001 {
            return;
        }
        let db = dst[0] as f32 / 255.0;
        let dg = dst[1] as f32 / 255.0;
        let dr = dst[2] as f32 / 255.0;
        // Premultiplied-safe straight-alpha composite into BGRA bytes.
        let out_r = (r * sa + dr * da * (1.0 - sa)) / out_a;
        let out_g = (g * sa + dg * da * (1.0 - sa)) / out_a;
        let out_b = (b * sa + db * da * (1.0 - sa)) / out_a;
        dst[0] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[2] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
        dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    };

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 - center;
            let fy = y as f32 - center;
            let d = (fx * fx + fy * fy).sqrt();
            let px = &mut pixels[(y * size + x) * 4..(y * size + x) * 4 + 4];

            let disc_cov = clamp01(outer_r + 0.5 - d);
            if disc_cov > 0.0 {
                if enabled {
                    // Deep indigo backing disc keeps the violet crescent crisp on both light and dark taskbars.
                    blend(px, 0.11, 0.09, 0.19, disc_cov * 0.94);
                } else {
                    // Subtle slate backing disc with hollow outline for OFF state.
                    blend(px, 0.16, 0.17, 0.21, disc_cov * 0.42);
                }
            }

            let ring_cov = clamp01(outer_r + 0.5 - d) * clamp01(d - (ring_inner_r - 0.5));
            if ring_cov > 0.0 {
                if enabled {
                    let grad = clamp01(0.5 + 0.5 * (-fy / outer_r));
                    blend(px, 0.72 + 0.14 * grad, 0.58 + 0.14 * grad, 1.0, ring_cov * 0.75);
                } else {
                    blend(px, 0.56, 0.59, 0.66, ring_cov * 0.88);
                }
            }

            let cdx = x as f32 - cutout_cx;
            let cdy = y as f32 - cutout_cy;
            let cd = (cdx * cdx + cdy * cdy).sqrt();
            let crescent_cov = clamp01(moon_r + 0.5 - d) * clamp01(cd - (cutout_r - 0.5));
            if crescent_cov > 0.0 {
                if enabled {
                    let glow = clamp01(1.0 - (fx + fy * 0.5) / 18.0);
                    blend(px, 0.72 + 0.22 * glow, 0.56 + 0.24 * glow, 1.0, crescent_cov);
                } else {
                    // Outlined crescent in OFF state.
                    let edge_outer = clamp01(moon_r + 0.5 - d) * clamp01(d - (moon_r - 1.6));
                    let edge_inner = clamp01(cutout_r + 1.6 - cd) * clamp01(cd - (cutout_r - 0.5));
                    let outline_cov = crescent_cov.min(edge_outer.max(edge_inner));
                    blend(px, 0.60, 0.63, 0.70, outline_cov * 0.92);
                }
            }
        }
    }

    pixels
}

fn create_tray_icon(enabled: bool) -> Result<OwnedIcon> {
    let pixels = build_tray_icon_pixels(enabled);
    let size = TRAY_ICON_SIZE as i32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut c_void = std::ptr::null_mut();
    let color_bmp: HBITMAP = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)? };
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        }
        return Err(windows::core::Error::from_win32());
    }

    unsafe {
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
    }

    // All-zero 1bpp mask lets the 32bpp DIB alpha channel define transparency.
    let mask_bytes = vec![0u8; (TRAY_ICON_SIZE * TRAY_ICON_SIZE) / 8];
    let mask_bmp: HBITMAP =
        unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bytes.as_ptr() as *const c_void)) };
    if mask_bmp.is_invalid() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        }
        return Err(windows::core::Error::from_win32());
    }

    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon_res = unsafe { CreateIconIndirect(&info) };
    unsafe {
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
    }
    Ok(OwnedIcon(icon_res?))
}

fn fill_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (slot, unit) in dst.iter_mut().take(127).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

struct ControlWndState {
    events: Mutex<VecDeque<ShellEvent>>,
    bar_enabled: AtomicBool,
    icon_on: OwnedIcon,
    icon_off: OwnedIcon,
    ctrl_msg: u32,
    taskbar_created_msg: u32,
}

impl ControlWndState {
    fn push_event(&self, ev: ShellEvent) -> bool {
        if let Ok(mut q) = self.events.lock() {
            q.push_back(ev);
            true
        } else {
            false
        }
    }

    fn drain_events(&self) -> Vec<ShellEvent> {
        self.events
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
    fn build_notify_icon_data(&self, hwnd: HWND) -> NOTIFYICONDATAW {
        let enabled = self.bar_enabled.load(Ordering::Acquire);
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_CALLBACK;
        nid.hIcon = if enabled { self.icon_on.raw() } else { self.icon_off.raw() };
        let tip = if enabled {
            "Caelestia Win — Bar On"
        } else {
            "Caelestia Win — Bar Off"
        };
        fill_tip(&mut nid.szTip, tip);
        nid
    }

    fn add_tray_icon(&self, hwnd: HWND) {
        let nid = self.build_notify_icon_data(hwnd);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn modify_tray_icon(&self, hwnd: HWND) {
        let nid = self.build_notify_icon_data(hwnd);
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool() {
            return;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn remove_tray_icon(&self, hwnd: HWND) {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ICON_UID;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn show_context_menu(&self, hwnd: HWND) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let enabled = self.bar_enabled.load(Ordering::Acquire);
        let toggle_label = if enabled {
            w!("Turn bar off")
        } else {
            w!("Turn bar on")
        };

        let mut pt = POINT::default();
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, IDM_TOGGLE, toggle_label);
            let _ = AppendMenuW(menu, MF_STRING, IDM_REFRESH_TRAY, w!("Refresh tray icons"));
            let _ = AppendMenuW(menu, MF_STRING, IDM_SETTINGS, w!("Open Settings"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, IDM_RESTART, w!("Restart Caelestia"));
            let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("Exit Caelestia"));

            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);

            let cmd = match picked.0 as usize {
                IDM_TOGGLE => Some(ShellControlCommand::ToggleBar),
                IDM_REFRESH_TRAY => Some(ShellControlCommand::RefreshTray),
                IDM_SETTINGS => Some(ShellControlCommand::OpenSettings),
                IDM_RESTART => Some(ShellControlCommand::Restart),
                IDM_EXIT => Some(ShellControlCommand::Exit),
                _ => None,
            };
            if let Some(cmd) = cmd {
                let _ = self.push_event(ShellEvent::ControlCommand(cmd));
            }
        }
    }
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ControlWndState };
    if !state_ptr.is_null() {
        let state = unsafe { &*state_ptr };
        if msg == WM_HOTKEY {
            if let Some(name) = hotkeys::hotkey_action_name(wparam.0 as i32) {
                let _ = state.push_event(ShellEvent::HotkeyTriggered(name.into()));
            }
            return LRESULT(0);
        }
        if state.ctrl_msg != 0 && msg == state.ctrl_msg {
            if let Some(cmd) = code_to_command(wparam.0 as u32)
                && state.push_event(ShellEvent::ControlCommand(cmd))
            {
                return LRESULT(1);
            }
            return LRESULT(0);
        }
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            state.add_tray_icon(hwnd);
            return LRESULT(0);
        }
        if msg == WM_TRAY_CALLBACK {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP => {
                    let _ = state.push_event(ShellEvent::ControlCommand(ShellControlCommand::ToggleBar));
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    state.show_context_menu(hwnd);
                }
                _ => {}
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct ControlHost {
    hwnd: HWND,
    // Owned raw pointer via Box::into_raw; zeroed out of GWLP_USERDATA before DestroyWindow and reclaimed in Drop.
    state: *mut ControlWndState,
}

impl ControlHost {
    pub fn create(
        hinst: HINSTANCE,
        hotkeys_cfg: &HotkeyConfig,
        bar_enabled: bool,
    ) -> Result<Self> {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(control_wnd_proc),
            hInstance: hinst,
            lpszClassName: CONTROL_CLASS_NAME,
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&wc);
        }

        // Top-level hidden WS_POPUP (not HWND_MESSAGE) so HWND_BROADCAST TaskbarCreated messages arrive.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CONTROL_CLASS_NAME,
                w!("Caelestia Win Control"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst),
                None,
            )?
        };

        let icon_on = match create_tray_icon(true) {
            Ok(icon) => icon,
            Err(err) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(err);
            }
        };
        let icon_off = match create_tray_icon(false) {
            Ok(icon) => icon,
            Err(err) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return Err(err);
            }
        };

        let ctrl_msg = control_message_id();
        let taskbar_created_msg = taskbar_created_message_id();
        unsafe {
            if ctrl_msg != 0 {
                let _ = ChangeWindowMessageFilterEx(hwnd, ctrl_msg, MSGFLT_ALLOW, None);
            }
            if taskbar_created_msg != 0 {
                let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_created_msg, MSGFLT_ALLOW, None);
            }
        }

        let state_ptr = Box::into_raw(Box::new(ControlWndState {
            events: Mutex::new(VecDeque::new()),
            bar_enabled: AtomicBool::new(bar_enabled),
            icon_on,
            icon_off,
            ctrl_msg,
            taskbar_created_msg,
        }));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            hotkeys::register_all(hwnd, hotkeys_cfg);
            (&*state_ptr).add_tray_icon(hwnd);
        }

        Ok(Self { hwnd, state: state_ptr })
    }

    pub fn drain_events(&self) -> Vec<ShellEvent> {
        unsafe { (&*self.state).drain_events() }
    }

    pub fn update_hotkeys(&self, hotkeys_cfg: &HotkeyConfig) {
        hotkeys::register_all(self.hwnd, hotkeys_cfg);
    }

    pub fn set_bar_enabled(&mut self, enabled: bool) {
        let state = unsafe { &*self.state };
        state.bar_enabled.store(enabled, Ordering::Release);
        state.modify_tray_icon(self.hwnd);
    }
}

impl Drop for ControlHost {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
        }
        hotkeys::unregister_all(self.hwnd);
        unsafe {
            (&*self.state).remove_tray_icon(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.state));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn command_code_roundtrips_all_variants() {
        let all = [
            ShellControlCommand::ToggleBar,
            ShellControlCommand::ShowBar,
            ShellControlCommand::HideBar,
            ShellControlCommand::WakeIfHidden,
            ShellControlCommand::Restart,
            ShellControlCommand::Exit,
            ShellControlCommand::RefreshTray,
            ShellControlCommand::OpenSettings,
        ];
        for cmd in all {
            assert_eq!(code_to_command(command_to_code(cmd)), Some(cmd));
        }
        assert_eq!(code_to_command(0), None);
        assert_eq!(code_to_command(999), None);
    }

    #[test]
    fn parse_cli_control_flag_handles_aliases_none_and_conflicts() {
        assert!(parse_cli_control_flag(&s(&["caelestia.exe"])).is_none());
        assert!(parse_cli_control_flag(&s(&["caelestia.exe", "--no-appbar"])).is_none());

        let cases = [
            ("--toggle", ShellControlCommand::ToggleBar),
            ("--hide", ShellControlCommand::HideBar),
            ("--off", ShellControlCommand::HideBar),
            ("--show", ShellControlCommand::ShowBar),
            ("--on", ShellControlCommand::ShowBar),
            ("--restart", ShellControlCommand::Restart),
            ("--exit", ShellControlCommand::Exit),
            ("--quit", ShellControlCommand::Exit),
            ("--refresh-tray", ShellControlCommand::RefreshTray),
        ];
        for (flag, expected) in cases {
            assert_eq!(parse_cli_control_flag(&s(&["caelestia.exe", flag])), Some(Ok(expected)));
        }

        assert!(matches!(
            parse_cli_control_flag(&s(&["caelestia.exe", "--hide", "--show"])),
            Some(Err(_))
        ));
        assert!(matches!(
            parse_cli_control_flag(&s(&["caelestia.exe", "--toggle", "--exit"])),
            Some(Err(_))
        ));
        assert_eq!(
            parse_cli_control_flag(&s(&["caelestia.exe", "--hide", "--off"])),
            Some(Ok(ShellControlCommand::HideBar))
        );
    }

    #[test]
    fn tray_icon_pixels_have_alpha_and_distinct_on_off_colors() {
        let on = build_tray_icon_pixels(true);
        let off = build_tray_icon_pixels(false);
        assert_eq!(on.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
        assert_eq!(off.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);

        let on_visible = on.chunks_exact(4).filter(|px| px[3] > 0).count();
        let off_visible = off.chunks_exact(4).filter(|px| px[3] > 0).count();
        assert!(on_visible > 100);
        assert!(off_visible > 100);
        assert_ne!(on, off);
    }
}

//! Objective acceptance-gate verification runner (`--verify <out_dir>`) and
//! minimal zero-dependency PNG encoder (also reused by render unit tests).

use std::mem::{size_of, zeroed};
use std::path::Path;
use std::time::{Duration, Instant};

use windows::core::Result;
use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetGuiResources, GetProcessIoCounters, GetProcessTimes, GR_GDIOBJECTS,
    GR_USEROBJECTS, IO_COUNTERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetWindowRect, IsWindowVisible, MsgWaitForMultipleObjectsEx, PeekMessageW,
    TranslateMessage, WindowFromPoint, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
};

use caelestia_core::state::{PopoutKind, ShellEvent};

use crate::platform::monitors::enumerate_monitors;
use crate::services::system::sample_sys_gauges;
use crate::{get_dwm_timing, MonitorHost, RightPanelMode, ShellApp, UI_QUEUE};

impl ShellApp {
    pub(crate) fn run_verification_suite(
        mut self,
        out_dir: std::path::PathBuf,
        idle_secs: u64,
        cycles: u32,
    ) -> Result<()> {
        std::fs::create_dir_all(&out_dir).ok();
        let mut events = Vec::with_capacity(64);
        let mut report = String::from("=== CAELESTIA-WIN OBJECTIVE VERIFICATION SUITE ===\n");
        macro_rules! log_line { ($($arg:tt)*) => {{ use std::fmt::Write; let _ = writeln!(report, $($arg)*); }}; }

        // Let services settle for 2.5s (MotionWM WS, Tray proxy, SMTC, WinRT Notifs, Core Audio, Weather)
        let settle_end = Instant::now() + Duration::from_millis(2500);
        let mut last_render_err: Option<String> = None;
        while Instant::now() < settle_end {
            self.drain_all_queues(&mut events);
            self.check_timers(Instant::now());
            if let Err(e) = self.render_dirty(1.0 / 60.0) { last_render_err = Some(format!("{e:?}")); }
            unsafe { let _ = DwmFlush(); }
        }
        let (cd_cnt, map_cnt) = crate::services::tray::tray_debug_counts();
        log_line!(
            "SERVICES: motionwm_connected={} monitors={} tray_icons={} (copydata={} map={}) notifs={} media_active={} weather_loaded={} render_err={:?}",
            self.motionwm.connected, self.hosts.len(), self.tray_icons.len(), cd_cnt, map_cnt,
            self.notifications.len(), self.media.active, self.weather.loaded, last_render_err
        );
        for m in enumerate_monitors() {
            log_line!(
                "ACTIVE_WORKAREA: dev={} mon=({},{},{},{}) work=({},{},{},{})",
                m.device_name, m.rect.left, m.rect.top, m.rect.right, m.rect.bottom,
                m.work.left, m.work.top, m.work.right, m.work.bottom
            );
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let (mut wr, mut cloaked) = (RECT::default(), 0u32);
            let (vis, hit_hwnd) = unsafe {
                let _ = GetWindowRect(h.visual_hwnd, &mut wr);
                let _ = DwmGetWindowAttribute(h.visual_hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
                let pt = POINT { x: (h.desc.rect.left + h.desc.rect.right) / 2, y: (h.desc.rect.top + h.desc.rect.bottom) / 2 };
                (IsWindowVisible(h.visual_hwnd).as_bool(), WindowFromPoint(pt))
            };
            let click_through_ok = hit_hwnd != h.visual_hwnd && hit_hwnd != h.bar_input_hwnd && hit_hwnd != h.panel_input_hwnd;
            log_line!(
                "HOST[{}]: dev={} hwnd={:?} visible={} cloaked={} click_through={} (center_hit={:?}) rect=({},{},{},{}) is_fs={} root_vis={:?} surface=#{:06X}",
                i, h.desc.device_name, h.visual_hwnd, vis, cloaked, click_through_ok, hit_hwnd,
                wr.left, wr.top, wr.right, wr.bottom, h.is_fullscreen, h.tree.root.IsVisible().ok(),
                self.palette.surface.to_argb() & 0xFFFFFF
            );
        }

        // 1. Settle all animations completely, then measure BASELINE & IDLE resources.
        for _ in 0..45 {
            self.drain_all_queues(&mut events);
            let _ = self.render_dirty(1.0 / 30.0);
        }
        unsafe { let _ = DwmFlush(); }
        self.gfx.trim_gpu();
        let (cpu_before, io_before) = sample_cpu_and_io();
        let idle_start = Instant::now();
        let idle_end = idle_start + Duration::from_secs(idle_secs);
        let (mut idle_wakes, mut ev_wakes, mut msg_wakes, mut to_wakes, mut anim_wakes) = (0u32, 0u32, 0u32, 0u32, 0u32);
        while Instant::now() < idle_end {
            idle_wakes += 1;
            self.drain_all_queues(&mut events);
            self.check_timers(Instant::now());
            let _ = self.render_dirty(1.0 / 60.0);
            let nwm = self.next_wait_ms(Instant::now());
            if nwm == 0 { anim_wakes += 1; }
            let wait_ms = (idle_end.saturating_duration_since(Instant::now()).as_millis() as u32).min(nwm).max(1);
            match unsafe { MsgWaitForMultipleObjectsEx(Some(&[self.bus.wake_handle()]), wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }.0 {
                0 => ev_wakes += 1,
                1 => msg_wakes += 1,
                _ => to_wakes += 1,
            }
        }
        let idle_wall_ms = idle_start.elapsed().as_secs_f64() * 1000.0;
        let (cpu_after, io_after) = sample_cpu_and_io();
        let (idle_ram, idle_gdi, idle_user) = sample_proc_resources();
        log_line!(
            "IDLE_RESOURCES ({}s, wakes={} [ev={} msg={} to={} anim={}]): cpu={:.4}% private_ram={:.2}MB disk_write_bytes={} gdi={} user={}",
            idle_secs, idle_wakes, ev_wakes, msg_wakes, to_wakes, anim_wakes,
            ((cpu_after - cpu_before) / idle_wall_ms.max(1.0)) * 100.0, idle_ram,
            io_after.WriteTransferCount.saturating_sub(io_before.WriteTransferCount), idle_gdi, idle_user
        );

        // 2. Endurance Leak Proof: N automated popout/dashboard/session open-close cycles.
        self.open_dashboard(0); let _ = self.render_dirty(0.5);
        self.open_right_panel(0, RightPanelMode::Session); let _ = self.render_dirty(0.5);
        self.close_all_panels(0); let _ = self.render_dirty(0.5);
        self.drain_all_queues(&mut events);
        unsafe { let _ = DwmFlush(); }
        self.gfx.trim_gpu();
        let (ram_before, gdi_before, user_before) = sample_proc_resources();

        for c in 0..cycles {
            match c % 3 {
                0 => self.open_popout(0, PopoutKind::Audio, 900.0),
                1 => self.open_dashboard(0),
                _ => self.open_right_panel(0, RightPanelMode::Session),
            }
            let _ = self.render_dirty(0.5);
            self.close_all_panels(0);
            let _ = self.render_dirty(0.5);
            self.drain_all_queues(&mut events);
            if c % 5 == 0 { unsafe { let _ = DwmFlush(); } }
        }
        for _ in 0..20 {
            self.drain_all_queues(&mut events);
            let _ = self.render_dirty(0.05);
            unsafe { let _ = DwmFlush(); }
        }
        self.gfx.trim_gpu();
        let (ram_after, gdi_after, user_after) = sample_proc_resources();
        log_line!(
            "ENDURANCE ({} cycles): ram_before={:.2}MB ram_after={:.2}MB (delta={:+.2}MB) | gdi={}->{} user={}->{}",
            cycles, ram_before, ram_after, ram_after - ram_before, gdi_before, gdi_after, user_before, user_after
        );

        // 3. Frame Pacing & Visual Parity Screenshots.
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);
        capture_monitors(&self.hosts, &out_dir, "idle");

        if let Some(h) = self.hosts.first_mut() {
            h.ws_trail.set_bounds(0.0, 42.0, true);
            h.ws_trail.set_bounds(126.0, 168.0, true);
            h.bar_dirty = true;
        }
        let (ws_work_p99, ws_vsync_p50, ws_dropped, refresh_ms) = self.animate_and_measure_frames(35, &mut events);

        self.open_dashboard(0);
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(0); h.dashboard.step(1.); h.clip_dirty = true; h.panel_dirty = true;
        }
        let (dash_work_p99, dash_vsync_p50, dash_dropped, _) = self.animate_and_measure_frames(45, &mut events);
        capture_monitors(&self.hosts, &out_dir, "dashboard");
        for (tab, frames, tag) in [(1u8, 25usize, "dash_media"), (2, 18, "dash_perf"), (3, 22, "dash_weather")] {
            if let Some(h) = self.hosts.first_mut() { h.dashboard.select(tab); h.panel_dirty = true; }
            let _ = self.animate_and_measure_frames(frames, &mut events);
            if tab == 2 {
                self.handle_shell_event(ShellEvent::SysGaugesUpdated(sample_sys_gauges()));
                let _ = self.animate_and_measure_frames(15, &mut events);
            }
            capture_monitors(&self.hosts, &out_dir, tag);
        }
        if let Some(h) = self.hosts.first_mut() { h.dashboard.select(0); h.dashboard.step(1.); h.clip_dirty = true; }
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_popout(0, PopoutKind::Audio, 950.0);
        let (pop_work_p99, pop_vsync_p50, pop_dropped, _) = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_audio");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_popout(0, PopoutKind::ActiveWindow, 620.0);
        let _ = self.animate_and_measure_frames(5, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_active_mid");
        let _ = self.animate_and_measure_frames(25, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_active_full");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_popout(0, PopoutKind::TrayOverflow, 1250.0);
        if let Some(h) = self.hosts.first_mut() { h.hovered_tray_idx = Some(0); h.panel_dirty = true; }
        let _ = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_tray");
        log_line!("TRAY_OVERFLOW_VERIFY: captured_icons={} rendered_hit_tiles={}", self.tray_icons.len(), self.hosts.first().map_or(0, |h| h.panel_hits.len()));
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        for (mode, tag) in [(RightPanelMode::Session, "session"), (RightPanelMode::Notifications, "notifications")] {
            self.open_right_panel(0, mode);
            let _ = self.animate_and_measure_frames(30, &mut events);
            capture_monitors(&self.hosts, &out_dir, tag);
            self.close_all_panels(0);
            let _ = self.animate_and_measure_frames(20, &mut events);
        }

        log_line!(
            "FRAME_PACING (refresh={:.2}ms): ws_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={}) | dash_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={}) | pop_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={})",
            refresh_ms, ws_work_p99, ws_vsync_p50, ws_dropped, dash_work_p99, dash_vsync_p50, dash_dropped, pop_work_p99, pop_vsync_p50, pop_dropped
        );

        // 4. Fullscreen toggle check.
        let monitor_device = self.hosts.first().map(|h| h.desc.device_name.clone()).unwrap_or_default();
        self.handle_shell_event(ShellEvent::FullscreenChanged { monitor_device: monitor_device.clone(), is_fullscreen: true });
        let expected_hidden = self.config.interaction.hide_on_fullscreen;
        let fs_hidden = self.hosts.first().is_some_and(|h| h.is_fullscreen == expected_hidden);
        let visual_hidden = self.hosts.first().is_some_and(|h| unsafe { !IsWindowVisible(h.visual_hwnd).as_bool() == expected_hidden });
        self.handle_shell_event(ShellEvent::FullscreenChanged { monitor_device, is_fullscreen: false });
        let fs_restored = self.hosts.first().is_some_and(|h| !h.is_fullscreen);
        let visual_restored = self.hosts.first().is_some_and(|h| unsafe { IsWindowVisible(h.visual_hwnd).as_bool() });
        log_line!("FULLSCREEN_TOGGLE: expected_hidden={expected_hidden} hidden={fs_hidden} restored={fs_restored} visual_hidden={visual_hidden} visual_restored={visual_restored}");

        let _ = std::fs::write(out_dir.join("verify_report.txt"), &report);

        self.destroy_hosts();
        if !(fs_hidden && fs_restored && visual_hidden && visual_restored) {
            return Err(windows::core::Error::new(
                E_FAIL,
                "Fullscreen toggle did not match the configured visibility and restore the visual window",
            ));
        }
        Ok(())
    }

    fn animate_and_measure_frames(&mut self, frames: usize, events: &mut Vec<ShellEvent>) -> (f64, f64, u64, f64) {
        let pump_win32 = || unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        };
        let dwm_before = get_dwm_timing();
        let (mut work_ms, mut vsync_ms) = (Vec::with_capacity(frames), Vec::with_capacity(frames));
        for _ in 0..frames {
            let t0 = Instant::now();
            pump_win32();
            UI_QUEUE.with(|q| q.borrow_mut().clear());
            events.clear();
            self.bus.drain(events);
            for ev in events.drain(..) { self.handle_shell_event(ev); }
            let _ = self.render_dirty(1.0 / 60.0);
            pump_win32();
            work_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            unsafe { let _ = DwmFlush(); }
            vsync_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        work_ms.sort_by(|a, b| a.total_cmp(b));
        vsync_ms.sort_by(|a, b| a.total_cmp(b));
        let (dropped, refresh_ms) = match (dwm_before, get_dwm_timing()) {
            (Some(b), Some(a)) => (
                a.cFramesDropped.saturating_sub(b.cFramesDropped),
                if a.rateRefresh.uiNumerator > 0 {
                    1000.0 * a.rateRefresh.uiDenominator as f64 / a.rateRefresh.uiNumerator as f64
                } else { 16.67 },
            ),
            _ => (0, 16.67),
        };
        (work_ms[(work_ms.len() * 99) / 100], vsync_ms[vsync_ms.len() / 2], dropped, refresh_ms)
    }
}

fn sample_proc_resources() -> (f64, u32, u32) {
    unsafe {
        let proc = GetCurrentProcess();
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ok = GetProcessMemoryInfo(proc, &mut pmc as *mut _ as *mut _, pmc.cb).is_ok();
        let ram_mb = if ok { pmc.PrivateUsage as f64 / (1024.0 * 1024.0) } else { 0.0 };
        (ram_mb, GetGuiResources(proc, GR_GDIOBJECTS), GetGuiResources(proc, GR_USEROBJECTS))
    }
}

fn sample_cpu_and_io() -> (f64, IO_COUNTERS) {
    unsafe {
        let proc = GetCurrentProcess();
        let (mut c, mut e, mut k, mut u) = (zeroed(), zeroed(), zeroed(), zeroed());
        let cpu_ms = if GetProcessTimes(proc, &mut c, &mut e, &mut k, &mut u).is_ok() {
            let kt = ((k.dwHighDateTime as u64) << 32) | k.dwLowDateTime as u64;
            let ut = ((u.dwHighDateTime as u64) << 32) | u.dwLowDateTime as u64;
            (kt + ut) as f64 / 10_000.0
        } else { 0.0 };
        let mut io: IO_COUNTERS = zeroed();
        let _ = GetProcessIoCounters(proc, &mut io);
        (cpu_ms, io)
    }
}

fn capture_monitors(hosts: &[MonitorHost], out_dir: &Path, tag: &str) {
    for h in hosts {
        let dev = h.desc.device_name.replace("\\\\.\\", "");
        let _ = capture_rect_png(h.desc.rect, &out_dir.join(format!("caelestia_{tag}_{dev}.png")));
    }
}

fn capture_rect_png(rc: RECT, path: &Path) -> Result<()> {
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    if w <= 0 || h <= 0 { return Ok(()); }
    let buf_len = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4))
        .ok_or_else(|| windows::core::Error::new(E_OUTOFMEMORY, "capture rectangle size overflow"))?;
    struct GdiGuard { screen: windows::Win32::Graphics::Gdi::HDC, mem: windows::Win32::Graphics::Gdi::HDC, bm: windows::Win32::Graphics::Gdi::HBITMAP, old: windows::Win32::Graphics::Gdi::HGDIOBJ }
    impl Drop for GdiGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.old.is_invalid() { SelectObject(self.mem, self.old); }
                if !self.bm.is_invalid() { let _ = DeleteObject(self.bm.into()); }
                if !self.mem.is_invalid() { let _ = DeleteDC(self.mem); }
                if !self.screen.is_invalid() { ReleaseDC(None, self.screen); }
            }
        }
    }
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() { return Err(windows::core::Error::new(E_FAIL, "GetDC failed")); }
        let mut g = GdiGuard { screen, mem: Default::default(), bm: Default::default(), old: Default::default() };
        g.mem = CreateCompatibleDC(Some(screen));
        if g.mem.is_invalid() { return Err(windows::core::Error::new(E_FAIL, "CreateCompatibleDC failed")); }
        g.bm = CreateCompatibleBitmap(screen, w, h);
        if g.bm.is_invalid() { return Err(windows::core::Error::new(E_FAIL, "CreateCompatibleBitmap failed")); }
        g.old = SelectObject(g.mem, g.bm.into());
        if g.old.is_invalid() { return Err(windows::core::Error::new(E_FAIL, "SelectObject failed")); }
        let _ = BitBlt(g.mem, 0, 0, w, h, Some(screen), rc.left, rc.top, SRCCOPY);
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h,
            biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
        };
        let mut pixels = vec![0u8; buf_len];
        // GetDIBits requires the bitmap not be selected into a device context.
        SelectObject(g.mem, g.old);
        g.old = Default::default();
        GetDIBits(g.mem, g.bm, 0, h as u32, Some(pixels.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
        write_png(path, w as u32, h as u32, &pixels);
    }
    Ok(())
}

/// Streams uncompressed RGB PNG directly into a single output buffer (no intermediate
/// scanline or zlib buffers).
pub(crate) fn write_png(path: &Path, w: u32, h: u32, bgra: &[u8]) {
    let row_bytes = (w as usize) * 3 + 1;
    let total_raw = row_bytes * (h as usize);
    let block_count = total_raw.div_ceil(65535).max(1);
    let idat_cap = 2 + total_raw + block_count * 5 + 4;
    let mut out = Vec::with_capacity(8 + 25 + 12 + idat_cap + 12);

    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr[8..13].copy_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);

    // Reserve IDAT header; patch length and CRC once streamed.
    let idat_len_pos = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    let idat_tag_pos = out.len();
    out.extend_from_slice(b"IDAT");
    out.extend_from_slice(&[0x78, 0x01]);

    let (mut a, mut b) = (1u32, 0u32);
    let mut remaining = total_raw;
    let mut block_rem = 0usize;
    let mut feed_byte = |out: &mut Vec<u8>, byte: u8| {
        if block_rem == 0 {
            let chunk = remaining.min(65535);
            out.push(if chunk == remaining { 0x01 } else { 0x00 });
            let l16 = chunk as u16;
            out.extend_from_slice(&l16.to_le_bytes());
            out.extend_from_slice(&(!l16).to_le_bytes());
            block_rem = chunk;
        }
        out.push(byte);
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
        block_rem -= 1;
        remaining -= 1;
    };

    for row in 0..h as usize {
        feed_byte(&mut out, 0u8);
        let rs = row * (w as usize) * 4;
        for col in 0..w as usize {
            let i = rs + col * 4;
            feed_byte(&mut out, bgra[i + 2]);
            feed_byte(&mut out, bgra[i + 1]);
            feed_byte(&mut out, bgra[i]);
        }
    }
    if total_raw == 0 {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let idat_len = (out.len() - (idat_tag_pos + 4)) as u32;
    out[idat_len_pos..idat_len_pos + 4].copy_from_slice(&idat_len.to_be_bytes());
    let crc = crc32(&out[idat_tag_pos..]);
    out.extend_from_slice(&crc.to_be_bytes());

    push_chunk(&mut out, b"IEND", &[]);
    let _ = std::fs::write(path, &out);
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let tag_pos = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&out[tag_pos..]).to_be_bytes());
}

#![allow(non_snake_case)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod event_bus;
#[cfg(test)]
mod motion_tests;
mod platform;
mod render;
mod services;

use std::cell::RefCell;
use std::env;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Result};
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetGuiResources, GetProcessIoCounters, GetProcessTimes, GR_GDIOBJECTS,
    GR_USEROBJECTS, IO_COUNTERS,
};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, IsWindowEnabled, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetWindowLongPtrW, GetWindowLongW, IsWindowVisible, LoadCursorW, MsgWaitForMultipleObjectsEx,
    PeekMessageW, RegisterClassW, SetCursor, SetLayeredWindowAttributes, SetWindowLongPtrW,
    SetWindowLongW, SetWindowPos, ShowWindow, TranslateMessage, WindowFromPoint, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_EXSTYLE, HTTRANSPARENT, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, MA_NOACTIVATE, MA_NOACTIVATEANDEAT, MSG,
    MWMO_INPUTAVAILABLE, PBT_POWERSETTINGCHANGE, PM_REMOVE, QS_ALLINPUT, SPI_SETDESKWALLPAPER,
    SPI_SETWORKAREA, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNA, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCHITTEST, WM_POWERBROADCAST, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SETTINGCHANGE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

use caelestia_core::anim::{step_all, AnimCurve, TimedAnim, WorkspaceTrailAnim};
use caelestia_core::color::M3DarkPalette;
use caelestia_core::config::{AppearanceConfig, ShellConfig};
use caelestia_core::geometry::{FrameGeometrySpec, PanelProtrusion, RectF};
use caelestia_core::motionwm::MotionWmState;
use caelestia_core::state::{
    AudioState, BatteryState, BluetoothState, LockKeysState, MediaState, NetworkState,
    NotificationItem, OsdKind, PopoutKind, ShellEvent, SysGaugesState, TrayIconInfo, WeatherState,
    WindowIcon, WindowPreview,
};

use crate::event_bus::{EventBus, EventSender};
use crate::platform::appbar::{init_appbar_class, FrameAppBars};
use crate::platform::fullscreen::{detect_fullscreen_monitors, set_fullscreen_active, FullscreenWatcher};
use crate::platform::hotkeys;
use crate::platform::instance::{
    install_safety_hooks, log_fatal_error, set_shutdown_wake_handle, SingleInstanceGuard,
    SHUTDOWN_REQUESTED,
};
use crate::platform::monitors::{enumerate_monitors, MonitorDesc};
use crate::render::compositor::{is_device_lost_err, GraphicsEngine, MonitorVisualTree};
use crate::render::dashboard::{Dashboard, SETTINGS_TAB};
use crate::render::draw::{
    bluetooth_rows, notification_max_scroll, notification_panel_height, wifi_rows, SPECTRUM_BANDS,
    RenderCache, PlaybackMotion, audio_bar_key, draw_bar, draw_dashboard_panel, draw_notifications_panel, draw_osd_panel, draw_popout_panel,
    draw_session_panel, BarHitAction, HitRegion, PanelClickAction, PanelHitRegion, PopoutContent,
    RenderSnapshot,
};
use crate::render::fonts::FontEngine;
use caelestia_core::devices::{BluetoothDevice, DeviceUpdate, WifiList};
use caelestia_core::lyrics::{Lyrics, TrackKey};
use caelestia_core::settings::Setting;
use crate::services::audio::{sample_output_peak, spawn_audio_service, AudioController};
use crate::services::config_watch::{config_file_path, load_or_create_config, save_fields, spawn_config_watcher};
use crate::services::device_lists::{spawn_device_lists, DeviceListController};
use crate::services::lyrics::{spawn_lyrics_service, LyricsController};
use crate::services::spectrum::Spectrum;
use crate::services::motionwm::{spawn_motionwm_service, MotionWmController};
use crate::services::media::{spawn_media_service, MediaController};
use crate::services::notifications::{spawn_notification_service, NotificationController};
use crate::services::system::{
    brightness_level, BrightnessController, BrightnessNotifications, capture_window_preview,
    open_windows_settings, perform_session_action, prime_cpu_tracker, read_battery_state,
    read_lock_keys, sample_sys_gauges, sample_sys_gauges_with_network, set_detected_gpu_name, set_power_profile,
    spawn_brightness_service, spawn_network_and_bluetooth_services, spawn_weather_service,
    spawn_window_icons, set_keep_awake, RadioController, RadioSwitch,
};
use crate::services::tray::{dispatch_tray_click, explorer_tray_ready, spawn_tray_service, stop_tray_service};
use crate::services::wallpaper::resolve_palette;

// ============================================================================
// UI Input Messages (forwarded from WndProc into thread-local UI queue)
// ============================================================================

#[derive(Clone, Debug)]
enum UiMsg {
    BarMouseMove { mon_idx: usize, x: f32, y: f32 },
    BarMouseLeave { mon_idx: usize },
    BarClick { mon_idx: usize, x: f32, y: f32, right: bool, double_click: bool },
    BarWheel { mon_idx: usize, y: f32, delta: i16 },
    PanelWheel { mon_idx: usize, delta: i16 },
    TopTriggerEnter { mon_idx: usize },
    PanelMouseMove { mon_idx: usize, x: f32, y: f32, left_down: bool },
    PanelMouseLeave { mon_idx: usize },
    PanelClick { mon_idx: usize, x: f32, y: f32, right: bool, double_click: bool },
    DisplayChanged,
    FullscreenProbe,
    WorkAreaChanged,
    WallpaperChanged,
    BrightnessChanged { hwnd: HWND, level: u8 },
    PowerChanged,
    Hotkey(i32),
}

impl UiMsg {
    fn is_host_input(&self) -> bool {
        matches!(
            self,
            Self::BarMouseMove { .. }
                | Self::BarMouseLeave { .. }
                | Self::BarClick { .. }
                | Self::BarWheel { .. }
                | Self::PanelWheel { .. }
                | Self::TopTriggerEnter { .. }
                | Self::PanelMouseMove { .. }
                | Self::PanelMouseLeave { .. }
                | Self::PanelClick { .. }
                | Self::BrightnessChanged { .. }
        )
    }
}

struct QueuedUiMsg {
    generation: u64,
    msg: UiMsg,
}

thread_local! {
    static UI_QUEUE: RefCell<Vec<QueuedUiMsg>> = const { RefCell::new(Vec::new()) };
}

static UI_TOPOLOGY_GENERATION: AtomicU64 = AtomicU64::new(0);
struct MonitorHiddenMask(AtomicU64);

impl MonitorHiddenMask {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    fn set(&self, mon_idx: usize, hidden: bool) {
        if mon_idx >= 64 {
            return;
        }
        let bit = 1u64 << mon_idx;
        if hidden {
            self.0.fetch_or(bit, Ordering::Release);
        } else {
            self.0.fetch_and(!bit, Ordering::Release);
        }
    }

    fn is_hidden(&self, mon_idx: usize) -> bool {
        if mon_idx >= 64 {
            return false;
        }
        (self.0.load(Ordering::Acquire) & (1u64 << mon_idx)) != 0
    }

    fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}

static FULLSCREEN_HIDDEN_MASK: MonitorHiddenMask = MonitorHiddenMask::new();

fn set_monitor_input_hidden(mon_idx: usize, hidden: bool) {
    FULLSCREEN_HIDDEN_MASK.set(mon_idx, hidden);
}

fn is_monitor_input_hidden(mon_idx: usize) -> bool {
    FULLSCREEN_HIDDEN_MASK.is_hidden(mon_idx)
}

fn clear_monitor_input_hidden() {
    FULLSCREEN_HIDDEN_MASK.clear();
}

fn hide_input_hwnd(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let next = ex | WS_EX_TRANSPARENT.0;
        if next != ex {
            SetWindowLongW(hwnd, GWL_EXSTYLE, next as i32);
        }
        let _ = EnableWindow(hwnd, false);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_HIDEWINDOW | SWP_FRAMECHANGED,
        );
    }
}

fn revealed_input_ex_style(ex: u32, keep_click_through: bool) -> u32 {
    if keep_click_through {
        ex | WS_EX_TRANSPARENT.0
    } else {
        ex & !WS_EX_TRANSPARENT.0
    }
}

fn show_input_hwnd(hwnd: HWND, rect: Option<(i32, i32, i32, i32)>) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let next = revealed_input_ex_style(ex, cfg!(test));
        if next != ex {
            SetWindowLongW(hwnd, GWL_EXSTYLE, next as i32);
        }
        let _ = EnableWindow(hwnd, true);
        let (x, y, w, h, flags) = match rect {
            Some((x, y, w, h)) => (x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED),
            None => (
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
            ),
        };
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, flags);
    }
}

fn push_ui(msg: UiMsg) {
    let generation = UI_TOPOLOGY_GENERATION.load(Ordering::Acquire);
    UI_QUEUE.with(|q| q.borrow_mut().push(QueuedUiMsg { generation, msg }));
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum InputRole {
    Visual = 0,
    BarInput = 1,
    TopTrigger = 2,
    PanelInput = 3,
}

fn encode_userdata(mon_idx: usize, role: InputRole) -> isize {
    ((mon_idx as isize) << 8) | (role as isize)
}

fn decode_userdata(v: isize) -> (usize, u8) {
    ((v >> 8) as usize, (v & 0xFF) as u8)
}

fn track_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

unsafe extern "system" fn shell_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ud = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    let (mon_idx, role) = decode_userdata(ud);

    match msg {
        WM_QUERYENDSESSION => {
            // Accept shutdown and let the UI loop tear down all windows and
            // AppBars on their owning thread before Windows ends the session.
            return LRESULT(1);
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            if role == InputRole::Visual as u8 || is_monitor_input_hidden(mon_idx) {
                return LRESULT(HTTRANSPARENT as isize);
            }
        }
        WM_MOUSEACTIVATE => {
            if role == InputRole::Visual as u8 || is_monitor_input_hidden(mon_idx) {
                return LRESULT(MA_NOACTIVATEANDEAT as isize);
            }
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_SETCURSOR => {
            // Panel mouse movement sets the appropriate cursor after hit testing.
            // Never flash IDC_ARROW on the visual overlay or while input is hidden.
            if role == InputRole::Visual as u8
                || role == InputRole::PanelInput as u8
                || is_monitor_input_hidden(mon_idx)
            {
                return LRESULT(1);
            }
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cur));
                }
            }
            return LRESULT(1);
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            push_ui(UiMsg::DisplayChanged);
        }
        WM_SETTINGCHANGE => {
            if wparam.0 as u32 == SPI_SETDESKWALLPAPER.0 {
                push_ui(UiMsg::WallpaperChanged);
            } else if wparam.0 as u32 == SPI_SETWORKAREA.0 {
                push_ui(UiMsg::WorkAreaChanged);
            }
        }
        WM_POWERBROADCAST => {
            if wparam.0 == PBT_POWERSETTINGCHANGE as usize
                && let Some(level) = unsafe { brightness_level(lparam.0 as *const _) }
            {
                push_ui(UiMsg::BrightnessChanged { hwnd, level });
                return LRESULT(1);
            }
            push_ui(UiMsg::PowerChanged);
        }
        WM_HOTKEY => {
            push_ui(UiMsg::Hotkey(wparam.0 as i32));
        }
        WM_MOUSEMOVE => {
            if is_monitor_input_hidden(mon_idx) {
                return LRESULT(0);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let left_down = (wparam.0 & 0x0001) != 0; // MK_LBUTTON
            track_leave(hwnd);
            match role {
                1 => push_ui(UiMsg::BarMouseMove { mon_idx, x, y }),
                2 => push_ui(UiMsg::TopTriggerEnter { mon_idx }),
                3 => push_ui(UiMsg::PanelMouseMove { mon_idx, x, y, left_down }),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            if is_monitor_input_hidden(mon_idx) {
                return LRESULT(0);
            }
            match role {
                1 => push_ui(UiMsg::BarMouseLeave { mon_idx }),
                3 => push_ui(UiMsg::PanelMouseLeave { mon_idx }),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            if is_monitor_input_hidden(mon_idx) {
                return LRESULT(0);
            }
            if role == 3 {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                push_ui(UiMsg::PanelMouseMove { mon_idx, x, y, left_down: true });
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_LBUTTONDBLCLK => {
            if is_monitor_input_hidden(mon_idx) {
                return LRESULT(0);
            }
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let right = msg == WM_RBUTTONUP;
            let double_click = msg == WM_LBUTTONDBLCLK;
            match role {
                1 => push_ui(UiMsg::BarClick { mon_idx, x, y, right, double_click }),
                3 => push_ui(UiMsg::PanelClick { mon_idx, x, y, right, double_click }),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            if is_monitor_input_hidden(mon_idx) {
                return LRESULT(0);
            }
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let screen_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if role == 1 {
                push_ui(UiMsg::BarWheel { mon_idx, y: screen_y, delta });
            } else if role == 3 {
                push_ui(UiMsg::PanelWheel { mon_idx, delta });
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

// ============================================================================
// Per-Monitor Host State
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RightPanelMode {
    None,
    Osd(OsdKind),
    Session,
    Notifications,
    Toast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePanelSlot {
    None,
    Dashboard,
    Right,
    Popout,
}

#[derive(Clone, Copy, Debug, Default)]
struct FullscreenSources {
    shell: bool,
    motionwm: bool,
    shell_exit_at: Option<Instant>,
}

impl FullscreenSources {
    fn active(self, hide_on_fullscreen: bool) -> bool {
        hide_on_fullscreen && (self.shell || self.motionwm)
    }

    fn update_shell(&mut self, detected: bool, display_changed: bool, now: Instant) -> Option<Instant> {
        if detected {
            self.shell = true;
            self.shell_exit_at = None;
            None
        } else if !self.shell {
            self.shell_exit_at = None;
            None
        } else if display_changed {
            let dl = now + FULLSCREEN_EXIT_DEBOUNCE;
            self.shell_exit_at = Some(dl);
            Some(dl)
        } else if let Some(dl) = self.shell_exit_at {
            if now >= dl {
                self.shell = false;
                self.shell_exit_at = None;
                None
            } else {
                Some(dl)
            }
        } else {
            let dl = now + FULLSCREEN_EXIT_DEBOUNCE;
            self.shell_exit_at = Some(dl);
            Some(dl)
        }
    }
}

struct MonitorHost {
    mon_idx: usize,
    desc: MonitorDesc,
    visual_hwnd: HWND,
    bar_input_hwnd: HWND,
    top_trigger_hwnd: HWND,
    panel_input_hwnd: HWND,
    appbar: Option<FrameAppBars>,
    brightness_notifications: Option<BrightnessNotifications>,
    tree: MonitorVisualTree,
    // Layout & animation state
    bar_w_px: f32,
    border_t_px: f32,
    ws_trail: WorkspaceTrailAnim,
    ws_sample: Instant,
    dash_anim: TimedAnim,
    dashboard: Dashboard,
    popout_anim: TimedAnim,
    popout_content: TimedAnim,
    popout_y_anim: TimedAnim,
    popout_w_anim: TimedAnim,
    popout_h_anim: TimedAnim,
    right_anim: TimedAnim,
    cpu_anim: TimedAnim,
    ram_anim: TimedAnim,
    disk_anim: TimedAnim,
    viz_phase: f32,
    audio_peak: f32,
    render_cache: RenderCache,
    playback: PlaybackMotion,
    // Interactive panel states
    dash_open: bool,
    cal_month_offset: i32,
    dash_grace_until: Option<Instant>,
    popout_kind: PopoutKind,
    preview_aspect: Option<f32>,
    popout_center_y: f32,
    popout_opened_at: Instant,
    right_mode: RightPanelMode,
    active_toast: Option<NotificationItem>,
    /// Logical height of the notification center.
    notification_height: f32,
    /// Rows scrolled past in the notification center.
    first_notification: usize,
    /// Apps whose notifications are all shown.
    expanded_apps: Vec<String>,
    hover_fade: TimedAnim,
    /// Knob position of the on/off switch in the open panel.
    switch_anim: TimedAnim,
    hovered_bar_idx: Option<usize>,
    bar_feedback: Vec<TimedAnim>,
    hovered_tray_idx: Option<usize>,
    hovered_panel_idx: Option<usize>,
    pointer_in_bar: bool,
    pointer_in_panel: bool,
    hover_close_at: Option<Instant>,
    osd_close_at: Option<Instant>,
    toast_close_at: Option<Instant>,
    bar_hits: Vec<HitRegion>,
    panel_hits: Vec<PanelHitRegion>,
    panel_rect: Option<RectF>,
    panel_target_size: Option<(f32, f32)>,
    panel_input_target: Option<RectF>,
    fullscreen_sources: FullscreenSources,
    is_fullscreen: bool,
    pending_input_reveal: bool,
    visibility_dirty: bool,
    bar_dirty: bool,
    panel_dirty: bool,
    clip_dirty: bool,
}

impl MonitorHost {
    fn create(
        mon_idx: usize,
        desc: MonitorDesc,
        hinst: HINSTANCE,
        gfx: &GraphicsEngine,
        cfg: &ShellConfig,
        palette: &M3DarkPalette,
        initial_fullscreen: bool,
    ) -> Result<Self> {
        // A failed device recovery must not leave orphaned topmost windows on each retry.
        struct PendingWindows(Vec<HWND>);
        impl Drop for PendingWindows {
            fn drop(&mut self) {
                for hwnd in self.0.drain(..).rev() {
                    unsafe { let _ = DestroyWindow(hwnd); }
                }
            }
        }
        let mut pending = PendingWindows(Vec::with_capacity(4));
        let style = if initial_fullscreen { WS_POPUP } else { WS_POPUP | WS_VISIBLE };
        let s = desc.scale();
        let (bar_w_dp, border_t_dp, _compact, _) = cfg.resolved_monitor(&desc.device_name, desc.is_portrait());
        let bar_w_px = (bar_w_dp * s).round();
        let border_t_px = (border_t_dp * s).round();
        let w = desc.width();
        let h = desc.height();

        // CRITICAL: WS_EX_LAYERED + WS_EX_TRANSPARENT makes the full-screen visual overlay
        // 100% click-through to ALL desktop apps across processes while keeping HostBackdrop live!
        let visual_hwnd = unsafe {
            let hw = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_NOREDIRECTIONBITMAP
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                w!("CaelestiaShellWnd"),
                w!("CaelestiaVisual"),
                style,
                desc.rect.left,
                desc.rect.top,
                w,
                h,
                None,
                None,
                Some(hinst),
                None,
            )?;
            SetWindowLongPtrW(hw, GWLP_USERDATA, encode_userdata(mon_idx, InputRole::Visual));
            pending.0.push(hw);
            hw
        };

        set_monitor_input_hidden(mon_idx, true);

        // Invisible 1/255-alpha WS_EX_LAYERED input-catcher windows guarantee 100% reliable
        // Win32 mouse hit-testing across all edges on Windows 11 while remaining visually invisible.
        // Always start all input HWNDs locked down until the first frame commits.
        let input_ex = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
        let bar_input_hwnd = unsafe {
            let hw = CreateWindowExW(
                input_ex,
                w!("CaelestiaShellWnd"),
                w!("CaelestiaBarInput"),
                WS_POPUP,
                desc.rect.left,
                desc.rect.top,
                bar_w_px as i32,
                h,
                None,
                None,
                Some(hinst),
                None,
            )?;
            let _ = SetLayeredWindowAttributes(hw, COLORREF(0), 1, LWA_ALPHA);
            SetWindowLongPtrW(hw, GWLP_USERDATA, encode_userdata(mon_idx, InputRole::BarInput));
            hide_input_hwnd(hw);
            pending.0.push(hw);
            hw
        };

        let trig_w = ((w as f32 * 0.45).min(540.0 * s)) as i32;
        let trig_x = desc.rect.left + ((bar_w_px as i32 + w - border_t_px as i32) - trig_w) / 2;
        let top_trigger_hwnd = unsafe {
            let hw = CreateWindowExW(
                input_ex,
                w!("CaelestiaShellWnd"),
                w!("CaelestiaTopTrigger"),
                WS_POPUP,
                trig_x,
                desc.rect.top,
                trig_w.max(60),
                (border_t_px as i32).max(10),
                None,
                None,
                Some(hinst),
                None,
            )?;
            let _ = SetLayeredWindowAttributes(hw, COLORREF(0), 1, LWA_ALPHA);
            SetWindowLongPtrW(hw, GWLP_USERDATA, encode_userdata(mon_idx, InputRole::TopTrigger));
            hide_input_hwnd(hw);
            pending.0.push(hw);
            hw
        };

        let panel_input_hwnd = unsafe {
            let hw = CreateWindowExW(
                input_ex,
                w!("CaelestiaShellWnd"),
                w!("CaelestiaPanelInput"),
                WS_POPUP,
                desc.rect.left,
                desc.rect.top,
                1,
                1,
                None,
                None,
                Some(hinst),
                None,
            )?;
            let _ = SetLayeredWindowAttributes(hw, COLORREF(0), 1, LWA_ALPHA);
            SetWindowLongPtrW(hw, GWLP_USERDATA, encode_userdata(mon_idx, InputRole::PanelInput));
            hide_input_hwnd(hw);
            pending.0.push(hw);
            hw
        };

        let spec = FrameGeometrySpec {
            width: w as f32,
            height: h as f32,
            bar_w: bar_w_px,
            border_t: border_t_px,
            inner_r: cfg.appearance.border_rounding_dp * s,
            fillet_r: cfg.appearance.border_smoothing_dp * s,
            panel_r: cfg.appearance.panel_rounding_dp * s,
            top_dashboard: PanelProtrusion::default(),
            left_popout: PanelProtrusion::default(),
            right_panel: PanelProtrusion::default(),
            bottom_launcher: PanelProtrusion::default(),
        };

        let tint = palette.surface.with_alpha(cfg.appearance.surface_opacity);
        let tree = MonitorVisualTree::new(
            gfx,
            visual_hwnd,
            w,
            h,
            bar_w_px as i32,
            cfg.appearance.blur_sigma_dp * s,
            tint,
            &spec,
        )?;
        if initial_fullscreen {
            tree.set_visible(false)?;
        }
        pending.0.clear();

        Ok(Self {
            mon_idx,
            desc,
            visual_hwnd,
            bar_input_hwnd,
            top_trigger_hwnd,
            panel_input_hwnd,
            appbar: None,
            brightness_notifications: None,
            tree,
            bar_w_px,
            border_t_px,
            ws_trail: WorkspaceTrailAnim::new(),
            ws_sample: Instant::now(),
            dash_anim: TimedAnim::new(0.0, AnimCurve::ExpressiveDefaultSpatial),
            dashboard: Dashboard::new(
                w as f32, h as f32, s,
                (w as f32 - bar_w_px - border_t_px - 2. * spec.inner_r - 40. * s).max(200. * s),
            ),
            popout_anim: TimedAnim::new(0.0, AnimCurve::ExpressiveDefaultSpatial),
            popout_content: TimedAnim::new(1., AnimCurve::Standard),
            popout_y_anim: TimedAnim::new(h as f32 * 0.5, AnimCurve::ExpressiveDefaultSpatial),
            popout_w_anim: TimedAnim::new(300.0 * s, AnimCurve::ExpressiveDefaultSpatial),
            popout_h_anim: TimedAnim::new(140.0 * s, AnimCurve::ExpressiveDefaultSpatial),
            right_anim: TimedAnim::new(0.0, AnimCurve::ExpressiveDefaultSpatial),
            cpu_anim: TimedAnim::new(0.0, AnimCurve::StandardDecel),
            ram_anim: TimedAnim::new(0.0, AnimCurve::StandardDecel),
            disk_anim: TimedAnim::new(0.0, AnimCurve::StandardDecel),
            viz_phase: 0.0,
            audio_peak: 0.0,
            render_cache: RenderCache::default(),
            playback: PlaybackMotion::new(false),
            dash_open: false,
            cal_month_offset: 0,
            dash_grace_until: None,
            popout_kind: PopoutKind::None,
            preview_aspect: None,
            popout_center_y: h as f32 * 0.5,
            popout_opened_at: Instant::now(),
            right_mode: RightPanelMode::None,
            active_toast: None,
            notification_height: 0.,
            first_notification: 0,
            expanded_apps: Vec::new(),
            hover_fade: TimedAnim::new(0., AnimCurve::ExpressiveFastEffects),
            switch_anim: TimedAnim::new(0., AnimCurve::Standard),
            hovered_bar_idx: None,
            bar_feedback: Vec::new(),
            hovered_tray_idx: None,
            hovered_panel_idx: None,
            pointer_in_bar: false,
            pointer_in_panel: false,
            hover_close_at: None,
            osd_close_at: None,
            toast_close_at: None,
            bar_hits: Vec::with_capacity(24),
            panel_hits: Vec::with_capacity(24),
            panel_rect: None,
            panel_target_size: None,
            panel_input_target: None,
            fullscreen_sources: FullscreenSources { shell: initial_fullscreen, motionwm: false, shell_exit_at: None },
            is_fullscreen: initial_fullscreen,
            pending_input_reveal: !initial_fullscreen,
            visibility_dirty: !initial_fullscreen,
            bar_dirty: true,
            panel_dirty: false,
            clip_dirty: true,
        })
    }

    fn panels_closed(&self) -> bool {
        !self.dash_open && self.popout_kind == PopoutKind::None && self.right_mode == RightPanelMode::None
    }

    fn companion_wait_ms(&self) -> u32 {
        if self.dash_open && self.dash_anim.value >= 0.98 && !self.is_fullscreen
            && self.dashboard.tab() == 1 && !self.dashboard.active()
        {
            self.render_cache.companion_wait_ms()
        } else {
            u32::MAX
        }
    }

    fn is_motion_animating(&self) -> bool {
        if self.is_fullscreen {
            return false;
        }
        self.bar_feedback.iter().any(|a| a.active)
            || self.hover_fade.active
            || self.switch_anim.active
            || self.playback.active()
            || self.dash_anim.active
            || self.dashboard.active()
            || self.popout_anim.active
            || self.popout_content.active
            || self.popout_y_anim.active
            || self.popout_w_anim.active
            || self.popout_h_anim.active
            || self.right_anim.active
            || self.cpu_anim.active
            || self.ram_anim.active
            || self.disk_anim.active
    }

    fn is_live_media_only(&self, media_playing: bool) -> bool {
        !self.is_fullscreen
            && self.dash_open
            && self.dash_anim.value >= 0.98
            && !self.dashboard.active()
            && self.dashboard.tab() <= 1
            && media_playing
    }

    fn is_animating(&self, _media_playing: bool) -> bool {
        self.is_motion_animating()
    }

    fn hover_bar(&mut self, index: Option<usize>) {
        if self.hovered_bar_idx == index { return; }
        self.hovered_bar_idx = index;
        self.bar_feedback.resize(self.bar_hits.len(), TimedAnim::new(0., AnimCurve::ExpressiveFastEffects));
        for (i, animation) in self.bar_feedback.iter_mut().enumerate() {
            if Some(i) == index {
                animation.set_target(1., 0.14, AnimCurve::ExpressiveFastEffects);
            } else {
                animation.set_target(0., 0.19, AnimCurve::Standard);
            }
        }
    }

    fn popout_target_dims_px(&self, kind: PopoutKind, cfg: &ShellConfig, content: PopoutContent) -> (f32, f32) {
        let s = self.desc.scale();
        let h = self.desc.height() as f32;
        let inner_r = cfg.appearance.border_rounding_dp * s;
        let fillet_r = cfg.appearance.border_smoothing_dp * s;
        let content = PopoutContent { preview_aspect: self.preview_aspect, ..content };
        let (pw, ph) = render::draw::popout_size(kind, content);
        let max_h = h - self.border_t_px * 2.0 - inner_r * 2.0 - fillet_r * 2.0 - 16.0 * s;
        let max_w = self.desc.width() as f32 - self.bar_w_px - self.border_t_px - inner_r * 2.;
        let fitted = s.min(max_h / ph.max(1.)).min(max_w / pw.max(1.));
        (pw * fitted, ph * fitted)
    }

    fn right_panel_max_height_px(&self, cfg: &ShellConfig, top_anchor: bool) -> f32 {
        let s = self.desc.scale();
        let h = self.desc.height() as f32;
        let inner_r = cfg.appearance.border_rounding_dp * s;
        let fillet_r = cfg.appearance.border_smoothing_dp * s;
        let margin = if top_anchor { inner_r + fillet_r + 12.0 * s } else { inner_r + 20. * s };
        (h - self.border_t_px * 2.0 - 2.0 * margin).max(0.0)
    }

    /// Sizes the notification center for its contents and keeps the scroll in range.
    fn layout_notifications(&mut self, items: &[NotificationItem], cfg: &ShellConfig) {
        let available = self.right_panel_max_height_px(cfg, true) / self.desc.scale();
        let max = available.min(NOTIFICATION_MAX_HEIGHT);
        self.notification_height = notification_panel_height(items, &self.expanded_apps, max);
        let last = notification_max_scroll(items, &self.expanded_apps, self.notification_height);
        self.first_notification = self.first_notification.min(last);
        self.clip_dirty = true;
        self.panel_dirty = true;
    }

    fn clamped_popout_y(&self, center_y: f32, ph: f32, cfg: &ShellConfig) -> f32 {
        let s = self.desc.scale();
        let h = self.desc.height() as f32;
        let inner_r = cfg.appearance.border_rounding_dp * s;
        let fillet_r = cfg.appearance.border_smoothing_dp * s;
        let min_y = self.border_t_px + inner_r + fillet_r + 8.0 * s;
        let max_y = (h - self.border_t_px - inner_r - fillet_r - ph - 8.0 * s).max(min_y);
        (center_y - ph * 0.5).clamp(min_y, max_y)
    }

    /// Returns `(frame_spec, reveal_rect, final_target_rect, full_target_size, anim_opacity, slide_progress, slot, slide_from_right, slide_from_top)`.
    fn compute_frame_spec(&self, cfg: &ShellConfig, content: PopoutContent) -> (FrameGeometrySpec, Option<RectF>, Option<RectF>, Option<(f32, f32)>, f32, f32, ActivePanelSlot, bool, bool) {
        let s = self.desc.scale();
        let w = self.desc.width() as f32;
        let h = self.desc.height() as f32;
        let inner_r = cfg.appearance.border_rounding_dp * s;
        let fillet_r = cfg.appearance.border_smoothing_dp * s;
        let panel_r = cfg.appearance.panel_rounding_dp * s;

        let mut top_dash = PanelProtrusion::default();
        let mut left_pop = PanelProtrusion::default();
        let mut right_pan = PanelProtrusion::default();
        let mut active_panel_rect: Option<RectF> = None;
        let mut final_target_rect: Option<RectF> = None;
        let mut target_size: Option<(f32, f32)> = None;
        let mut anim_opacity = 1.0f32;
        let mut slide_progress = 1.0f32;
        let mut slot = ActivePanelSlot::None;
        let mut from_right = false;
        let mut from_top = false;

        // Keep the dashboard proportions stable on narrow and high-DPI screens.
        let dash_t = self.dash_anim.value.max(0.0);
        if dash_t > 0.005 {
            let (dash_w, target_h) = self.dashboard.size();
            let dash_h = target_h * dash_t;
            let cx = (self.bar_w_px + (w - self.border_t_px)) * 0.5;
            top_dash = PanelProtrusion {
                span_start: cx - dash_w * 0.5,
                span_end: cx + dash_w * 0.5,
                depth: dash_h,
            };
            active_panel_rect = Some(RectF::new(top_dash.span_start, self.border_t_px, dash_w, dash_h));
            final_target_rect = Some(RectF::new(top_dash.span_start, self.border_t_px, dash_w, target_h));
            target_size = Some((dash_w, target_h));
            anim_opacity = (dash_t * 1.4).clamp(0.0, 1.0);
            slide_progress = dash_t.clamp(0.0, 1.0);
            slot = ActivePanelSlot::Dashboard;
            from_top = true;
        }

        // Left-bar popout with liquid-glass Y/W/H morphing (`00:11–00:17`!)
        let pop_t = self.popout_anim.value.max(0.0);
        if pop_t > 0.005 && self.popout_kind != PopoutKind::None && active_panel_rect.is_none() {
            let (target_w, target_h) = self.popout_target_dims_px(self.popout_kind, cfg, content);
            let cur_w = self.popout_w_anim.value.max(40.0) * pop_t;
            let cur_h = self.popout_h_anim.value.max(40.0);
            let cur_y = self.popout_y_anim.value;
            let final_y = self.clamped_popout_y(self.popout_center_y, target_h, cfg);
            left_pop = PanelProtrusion { span_start: cur_y, span_end: cur_y + cur_h, depth: cur_w };
            active_panel_rect = Some(RectF::new(self.bar_w_px, cur_y, cur_w, cur_h));
            final_target_rect = Some(RectF::new(self.bar_w_px, final_y, target_w, target_h));
            target_size = Some((target_w, target_h));
            anim_opacity = (pop_t * 1.4).clamp(0.0, 1.0) * self.popout_content.value;
            slide_progress = pop_t.clamp(0.0, 1.0);
            slot = ActivePanelSlot::Popout;
        }

        // Right-edge panel (OSD / Session / Notifications / Toast)
        let right_t = self.right_anim.value.max(0.0);
        if right_t > 0.005 && self.right_mode != RightPanelMode::None && active_panel_rect.is_none() {
            let (rw_dp, rh_dp, top_anchor) = match self.right_mode {
                RightPanelMode::Osd(OsdKind::Volume | OsdKind::Microphone | OsdKind::Brightness) => (68.0, 210.0, false),
                RightPanelMode::Osd(_) => (212.0, 74.0, false),
                RightPanelMode::Session => (204.0, 372.0, false),
                RightPanelMode::Notifications => (380., self.notification_height, true),
                RightPanelMode::Toast => (360.0, 116.0, true),
                RightPanelMode::None => (0.0, 0.0, false),
            };
            let target_w = rw_dp * s;
            let rw = target_w * right_t;
            let rh = (rh_dp * s).min(self.right_panel_max_height_px(cfg, top_anchor));
            let ry = if top_anchor {
                self.border_t_px + inner_r + fillet_r + 12.0 * s
            } else {
                (h - rh) * 0.5
            };
            right_pan = PanelProtrusion { span_start: ry, span_end: ry + rh, depth: rw };
            active_panel_rect = Some(RectF::new(w - self.border_t_px - rw, ry, rw, rh));
            final_target_rect = Some(RectF::new(w - self.border_t_px - target_w, ry, target_w, rh));
            target_size = Some((target_w, rh));
            anim_opacity = (right_t * 1.4).clamp(0.0, 1.0);
            slide_progress = right_t.clamp(0.0, 1.0);
            slot = ActivePanelSlot::Right;
            from_right = true;
        }

        let spec = FrameGeometrySpec {
            width: w,
            height: h,
            bar_w: self.bar_w_px,
            border_t: self.border_t_px,
            inner_r,
            fillet_r,
            panel_r,
            top_dashboard: top_dash,
            left_popout: left_pop,
            right_panel: right_pan,
            bottom_launcher: PanelProtrusion::default(),
        };
        (spec, active_panel_rect, final_target_rect, target_size, anim_opacity, slide_progress, slot, from_right, from_top)
    }

    // Input stays at the final HWND location to avoid resizing a layered window
    // every frame. Map pointer coordinates back through the displayed brush.
    fn panel_point(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let target = self.panel_input_target?;
        let reveal = self.panel_rect?;
        let mut u = x + target.x.floor() - reveal.x;
        let mut v = y + target.y.floor() - reveal.y;
        if !RectF::new(0., 0., reveal.w, reveal.h).contains(u, v) {
            return None;
        }
        if self.dash_open {
            v += self.panel_target_size?.1 * (1. - self.dash_anim.value.clamp(0., 1.));
        } else if self.popout_anim.to > 0.5 && self.popout_content.value > 0.5 {
            u += target.w * (1. - self.popout_anim.value.clamp(0., 1.));
        } else if self.right_anim.to < 0.5 {
            return None;
        }
        Some((u, v))
    }

    fn sync_panel_input_hwnd(&self, rect: Option<RectF>) {
        if let Some(r) = rect
            && r.w > 20.0
            && r.h > 20.0
            && !self.is_fullscreen
            && !self.pending_input_reveal
        {
            show_input_hwnd(
                self.panel_input_hwnd,
                Some((
                    self.desc.rect.left + r.x.floor() as i32,
                    self.desc.rect.top + r.y.floor() as i32,
                    r.w.ceil() as i32,
                    r.h.ceil() as i32,
                )),
            );
            return;
        }
        hide_input_hwnd(self.panel_input_hwnd);
    }

    fn apply_fullscreen(&mut self, hide_on_fullscreen: bool) -> bool {
        let fs = self.fullscreen_sources.active(hide_on_fullscreen);
        if self.is_fullscreen == fs {
            if fs {
                set_monitor_input_hidden(self.mon_idx, true);
                unsafe {
                    for hwnd in [self.bar_input_hwnd, self.top_trigger_hwnd, self.panel_input_hwnd] {
                        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                        if IsWindowVisible(hwnd).as_bool()
                            || IsWindowEnabled(hwnd).as_bool()
                            || (ex & WS_EX_TRANSPARENT.0) == 0
                            || (ex & WS_EX_TOPMOST.0) != 0
                        {
                            hide_input_hwnd(hwnd);
                        }
                    }
                }
            }
            return false;
        }
        self.is_fullscreen = fs;
        self.visibility_dirty = true;
        self.clip_dirty = true;
        if fs {
            self.pending_input_reveal = false;
            set_monitor_input_hidden(self.mon_idx, true);
            hide_input_hwnd(self.bar_input_hwnd);
            hide_input_hwnd(self.top_trigger_hwnd);
            hide_input_hwnd(self.panel_input_hwnd);
            self.dash_open = false;
            self.dash_anim.snap(0.0);
            self.popout_anim.snap(0.0);
            self.popout_kind = PopoutKind::None;
            self.right_anim.snap(0.0);
            self.right_mode = RightPanelMode::None;
            self.active_toast = None;
            self.hover_close_at = None;
            self.osd_close_at = None;
            self.toast_close_at = None;
            self.dash_grace_until = None;
            self.pointer_in_bar = false;
            self.pointer_in_panel = false;
            self.hovered_bar_idx = None;
            self.hovered_panel_idx = None;
            self.hovered_tray_idx = None;
            self.hover_fade.snap(0.0);
            self.bar_feedback.clear();
            self.panel_hits.clear();
            self.panel_rect = None;
            self.panel_target_size = None;
            self.panel_input_target = None;
            let _ = self.tree.set_visible(false);
            unsafe {
                let _ = ShowWindow(self.visual_hwnd, SW_HIDE);
            }
        } else {
            // Keep input HWNDs locked down until render_hosts commits the visual frame.
            self.pending_input_reveal = true;
            self.bar_dirty = true;
            let _ = self.tree.set_visible(true);
            unsafe {
                let _ = ShowWindow(self.visual_hwnd, SW_SHOWNA);
                let _ = SetWindowPos(
                    self.visual_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        true
    }

    fn destroy(self) {
        drop(self.brightness_notifications);
        drop(self.appbar);
        drop(self.tree);
        unsafe {
            let _ = DestroyWindow(self.panel_input_hwnd);
            let _ = DestroyWindow(self.top_trigger_hwnd);
            let _ = DestroyWindow(self.bar_input_hwnd);
            let _ = DestroyWindow(self.visual_hwnd);
        }
    }
}

// ============================================================================
// Application Orchestrator (Single UI Thread)
// ============================================================================

const APPBAR_SETTLE: Duration = Duration::from_secs(1);
const FULLSCREEN_SETTLE: Duration = Duration::from_millis(200);
const FULLSCREEN_EXIT_DEBOUNCE: Duration = Duration::from_millis(200);
const FULLSCREEN_FALLBACK_RECHECK: Duration = Duration::from_secs(2);
const INPUT_REVEAL_RETRY_DELAY: Duration = Duration::from_millis(50);
const MEDIA_FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Long enough that reopening a panel straight away keeps the driver's buffers.
const GPU_TRIM_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq)]
struct MonitorTopologyKey {
    device_name: String,
    rect: RECT,
    dpi: u32,
    primary: bool,
}

impl From<&MonitorDesc> for MonitorTopologyKey {
    fn from(m: &MonitorDesc) -> Self {
        Self { device_name: m.device_name.clone(), rect: m.rect, dpi: m.dpi, primary: m.primary }
    }
}

fn topology_changed(current: &[MonitorTopologyKey], next: &[MonitorTopologyKey]) -> bool {
    current.len() != next.len() || current.iter().any(|key| !next.contains(key))
}

#[derive(Debug, PartialEq, Eq)]
enum MonitorWork {
    Wait,
    Rebuild,
    CheckAppbars,
}

fn monitor_work(fullscreen: bool, changed: bool, check_appbars: bool) -> MonitorWork {
    if fullscreen {
        MonitorWork::Wait
    } else if changed {
        MonitorWork::Rebuild
    } else if check_appbars {
        MonitorWork::CheckAppbars
    } else {
        MonitorWork::Wait
    }
}

/// How long after the last change on the Settings page before it is written.
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// Tallest notification center, in logical pixels.
const NOTIFICATION_MAX_HEIGHT: f32 = 640.;

/// Recording identity used to deduplicate lyrics requests and retries.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LyricsRequestKey {
    track: TrackKey,
    album: String,
    duration_secs: Option<u32>,
}

struct ShellApp {
    hinst: HINSTANCE,
    bus: EventBus,
    gfx: GraphicsEngine,
    fonts: FontEngine,
    config: ShellConfig,
    palette: M3DarkPalette,
    wall_luminance: f32,
    palette_generation: u64,
    motionwm: MotionWmState,
    audio: AudioState,
    media: MediaState,
    network: NetworkState,
    bluetooth: BluetoothState,
    battery: BatteryState,
    lock_keys: LockKeysState,
    weather: WeatherState,
    /// `None` without a Wi-Fi radio.
    wifi_radio: Option<bool>,
    /// Optimistic radio toggles awaiting confirmation so device lists refresh on success.
    pending_wifi_radio: Option<bool>,
    pending_bluetooth_radio: Option<bool>,
    keep_awake: bool,
    startup_enabled: bool,
    wifi_networks: WifiList,
    bluetooth_devices: Vec<BluetoothDevice>,
    /// Lyrics of the track they were requested for, `None` when it has none.
    lyrics: Option<(TrackKey, Option<Lyrics>)>,
    /// Visualizer levels, empty while nothing is captured.
    spectrum_bands: Vec<f32>,
    spectrum: Spectrum,
    /// The recording whose lyrics were last asked for.
    lyrics_requested: Option<LyricsRequestKey>,
    /// Set when the last lookup for `lyrics_requested` failed transiently, so
    /// re-entering the Media page or re-enabling lyrics can retry it.
    lyrics_failed: Option<LyricsRequestKey>,
    lyrics_ctl: LyricsController,
    devices_ctl: DeviceListController,
    /// Settings changed on the Settings page and not yet written to the file.
    unsaved: Vec<Setting>,
    save_at: Option<Instant>,
    save_retries: u8,
    saved_config_rev: u64,
    /// When to open the screen snipping tool, once our panel is out of the way.
    screenshot_at: Option<Instant>,
    gauges: SysGaugesState,
    notifications: Vec<NotificationItem>,
    tray_icons: Vec<TrayIconInfo>,
    window_icons: Vec<WindowIcon>,
    icon_request: std::sync::mpsc::Sender<(String, u64)>,
    active_preview: Option<WindowPreview>,
    brightness_pct: f32,
    // Controllers
    motionwm_ctl: MotionWmController,
    audio_ctl: AudioController,
    media_ctl: MediaController,
    notif_ctl: NotificationController,
    brightness_ctl: BrightnessController,
    radio_ctl: RadioController,
    // Per-monitor hosts
    hosts: Vec<MonitorHost>,
    _fullscreen_watcher: FullscreenWatcher,
    pending_monitor_rebuild: bool,
    pending_appbar_check: bool,
    fullscreen_recheck_at: Option<Instant>,
    input_reveal_retry_at: Option<Instant>,
    input_reveal_failures: u8,
    device_recovery_retry_at: Option<Instant>,
    register_appbars: bool,
    appbar_check: Option<Instant>,
    appbar_retry_delay: Duration,
    gauge_request: std::sync::mpsc::SyncSender<(bool, bool)>,
    last_gauge_sample: Instant,
    gpu_trim_at: Option<Instant>,
}

impl ShellApp {
    fn new(hinst: HINSTANCE, register_appbars: bool) -> Result<Self> {
        let bus = EventBus::new(256)?;
        let sender = bus.sender();
        init_appbar_class(hinst);

        let config = load_or_create_config();
        // Start immediately with exact video dark obsidian-violet palette (or sakura/pinned seed)
        // so UI thread enters message loop in < 5ms; if dynamic_wallpaper=true, decode off-thread.
        let (palette, wall_luminance) = if !config.appearance.dynamic_wallpaper {
            resolve_palette(&config.appearance)
        } else {
            (M3DarkPalette::caelestia_default(), 0.18)
        };
        let palette_generation = 1u64;
        if config.appearance.dynamic_wallpaper {
            spawn_wallpaper_palette_resolve(config.appearance.clone(), sender.clone(), palette_generation);
        }

        let gfx = GraphicsEngine::new()?;
        set_detected_gpu_name(gfx.adapter_name());
        let fonts = FontEngine::new()?;

        // Start the tray proxy only after the initial AppBar registrations.
        spawn_config_watcher(sender.clone());
        let motionwm_ctl = spawn_motionwm_service(config.motionwm.ws_url.clone(), sender.clone());
        let audio_ctl = spawn_audio_service(sender.clone());
        let media_ctl = spawn_media_service(config.media.preferred_players.clone(), sender.clone());
        let notif_ctl = spawn_notification_service(sender.clone());
        let brightness_ctl = spawn_brightness_service(sender.clone());
        let radio_ctl = spawn_network_and_bluetooth_services(sender.clone());
        spawn_weather_service(config.weather.clone(), sender.clone());
        let lyrics_tx = sender.clone();
        let lyrics_ctl = spawn_lyrics_service(config.media.lyrics, move |key, lyrics, failed| {
            lyrics_tx.send(ShellEvent::Lyrics { key, lyrics, failed });
        });
        let devices_tx = sender.clone();
        let devices_ctl = spawn_device_lists(move |update| devices_tx.send(ShellEvent::Devices(update)));

        // One sleeping worker for all monitors. Coalesce requests during fast re-entry.
        let (gauge_request, requests) = std::sync::mpsc::sync_channel(1);
        let gauge_tx = sender.clone();
        std::thread::Builder::new()
            .name("dashboard-gauges".into())
            .spawn(move || {
                while let Ok((prime, include_network)) = requests.recv() {
                    if prime {
                        prime_cpu_tracker(include_network);
                        std::thread::sleep(Duration::from_millis(240));
                    }
                    gauge_tx.send(ShellEvent::SysGaugesUpdated(sample_sys_gauges_with_network(include_network)));
                }
            })
            .map_err(|err| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, err.to_string()))?;

        let mut app = Self {
            gauge_request,
            hinst,
            bus,
            gfx,
            fonts,
            config,
            palette,
            wall_luminance,
            palette_generation,
            motionwm: MotionWmState::default(),
            audio: AudioState::default(),
            media: MediaState::default(),
            network: NetworkState::default(),
            bluetooth: BluetoothState::default(),
            battery: read_battery_state(),
            lock_keys: read_lock_keys(),
            weather: WeatherState::default(),
            wifi_radio: None,
            pending_wifi_radio: None,
            pending_bluetooth_radio: None,
            keep_awake: false,
            startup_enabled: false,
            wifi_networks: WifiList::default(),
            bluetooth_devices: Vec::new(),
            lyrics: None,
            spectrum_bands: Vec::new(),
            spectrum: Spectrum::new(),
            lyrics_requested: None,
            lyrics_failed: None,
            lyrics_ctl,
            devices_ctl,
            unsaved: Vec::new(),
            save_at: None,
            save_retries: 0,
            saved_config_rev: 0,
            screenshot_at: None,
            gauges: SysGaugesState::default(),
            notifications: Vec::new(),
            tray_icons: Vec::new(),
            window_icons: Vec::new(),
            icon_request: spawn_window_icons(sender.clone()),
            active_preview: None,
            brightness_pct: 0.75,
            motionwm_ctl,
            audio_ctl,
            media_ctl,
            notif_ctl,
            brightness_ctl,
            radio_ctl,
            hosts: Vec::new(),
            _fullscreen_watcher: FullscreenWatcher::new(),
            pending_monitor_rebuild: false,
            pending_appbar_check: false,
            fullscreen_recheck_at: None,
            input_reveal_retry_at: None,
            input_reveal_failures: 0,
            device_recovery_retry_at: None,
            register_appbars,
            appbar_check: None,
            appbar_retry_delay: APPBAR_SETTLE,
            last_gauge_sample: Instant::now(),
            gpu_trim_at: Some(Instant::now() + GPU_TRIM_DELAY),
        };
        app.rebuild_monitors()?;
        Ok(app)
    }

    fn enabled_monitors(&self) -> Vec<MonitorDesc> {
        enumerate_monitors().into_iter().filter(|m| {
            self.config.monitors.get(&m.device_name).is_none_or(|cfg| cfg.enabled)
        }).collect()
    }

    fn any_fullscreen(&self) -> bool {
        // Even with hiding disabled, work-area changes can disrupt an exclusive game.
        self.hosts.iter().any(|h| h.fullscreen_sources.shell || h.fullscreen_sources.motionwm)
    }

    fn probe_fullscreen(&mut self, monitors: &[MonitorDesc], display_changed: bool) -> bool {
        let now = Instant::now();
        let detected = detect_fullscreen_monitors(monitors);
        let mut entered_fullscreen = false;
        let mut earliest_exit: Option<Instant> = None;
        for h in &mut self.hosts {
            let current = monitors.iter().zip(&detected)
                .find(|(m, _)| m.device_name == h.desc.device_name);
            // A mode switch or transient overlay can temporarily invalidate the
            // foreground window and HMONITOR. Debounce exits before revealing inputs.
            if let Some(dl) = h.fullscreen_sources.update_shell(
                current.is_some_and(|(_, fs)| *fs),
                display_changed,
                now,
            ) {
                earliest_exit = Some(earliest_exit.map_or(dl, |cur| cur.min(dl)));
            }
            if let Some((m, _)) = current {
                h.desc.hmon = m.hmon;
            }
            if h.apply_fullscreen(self.config.interaction.hide_on_fullscreen) && h.is_fullscreen {
                entered_fullscreen = true;
            }
        }
        if let Some(dl) = earliest_exit {
            self.fullscreen_recheck_at = Some(self.fullscreen_recheck_at.map_or(dl, |cur| cur.min(dl)));
        }
        if entered_fullscreen && self.hosts.iter().all(MonitorHost::panels_closed) {
            self.gpu_trim_at.get_or_insert_with(|| Instant::now() + GPU_TRIM_DELAY);
        }
        // A newly attached display may not have a host until the deferred rebuild.
        let active = detected.contains(&true) || self.any_fullscreen();
        set_fullscreen_active(active);
        active
    }

    fn refresh_fullscreen(&mut self, display_changed: bool) {
        let monitors = self.enabled_monitors();
        let fullscreen = self.probe_fullscreen(&monitors, display_changed);
        if display_changed || self.pending_monitor_rebuild {
            let current: Vec<_> = self.hosts.iter().map(|h| MonitorTopologyKey::from(&h.desc)).collect();
            let next: Vec<_> = monitors.iter().map(MonitorTopologyKey::from).collect();
            self.pending_monitor_rebuild = topology_changed(&current, &next);
        }
        if self.device_recovery_retry_at.is_some() {
            return;
        }
        match monitor_work(fullscreen, self.pending_monitor_rebuild, self.pending_appbar_check) {
            MonitorWork::Wait => {}
            MonitorWork::Rebuild => {
                if let Err(err) = self.rebuild_monitors() {
                    self.retry_device_recovery(err);
                }
            }
            MonitorWork::CheckAppbars => {
                self.pending_appbar_check = false;
                self.schedule_appbar_check();
            }
        }
    }

    fn flush_after_fullscreen(&mut self) {
        if (self.pending_monitor_rebuild || self.pending_appbar_check) && !self.any_fullscreen() {
            self.refresh_fullscreen(false);
        }
    }

    fn destroy_hosts(&mut self) {
        // SHAppBarMessage must find Explorer's Shell_TrayWnd before our proxy.
        stop_tray_service();
        for h in self.hosts.drain(..) {
            hotkeys::unregister_all(h.visual_hwnd);
            h.destroy();
        }
        clear_monitor_input_hidden();
        set_fullscreen_active(false);
    }

    fn rebuild_monitors(&mut self) -> Result<()> {
        self.destroy_hosts();
        UI_TOPOLOGY_GENERATION.fetch_add(1, Ordering::AcqRel);
        self.create_hosts()
    }

    fn create_hosts(&mut self) -> Result<()> {
        self.pending_monitor_rebuild = false;
        self.pending_appbar_check = false;
        self.appbar_check = None;
        let mons = self.enabled_monitors();
        let detected = detect_fullscreen_monitors(&mons);
        for (idx, (desc, shell)) in mons.into_iter().zip(detected).enumerate() {
            let motionwm = self.motionwm.monitors.get(&desc.device_name).is_some_and(|m| m.has_fullscreen);
            let sources = FullscreenSources { shell, motionwm, shell_exit_at: None };
            let mut host = MonitorHost::create(
                idx,
                desc,
                self.hinst,
                &self.gfx,
                &self.config,
                &self.palette,
                sources.active(self.config.interaction.hide_on_fullscreen),
            )?;
            host.fullscreen_sources = sources;
            // Subscribe only on the first enabled host, where the shell shows the popup.
            if self.hosts.is_empty() {
                host.brightness_notifications = BrightnessNotifications::register(host.visual_hwnd);
            }
            if idx == 0 {
                hotkeys::register_all(host.visual_hwnd, &self.config.hotkeys);
            }
            self.hosts.push(host);
        }
        self.appbar_retry_delay = APPBAR_SETTLE;
        if self.register_appbars && !self.hosts.is_empty() {
            self.ensure_appbars();
            // Fullscreen defers work-area registration, but tray capture remains
            // useful while the bar is visible and must start independently.
            if self.any_fullscreen() {
                spawn_tray_service(self.bus.sender());
            }
        } else {
            spawn_tray_service(self.bus.sender());
        }
        set_fullscreen_active(self.any_fullscreen());
        if self.any_fullscreen() {
            self.fullscreen_recheck_at = Some(Instant::now() + FULLSCREEN_SETTLE);
        }
        self.render_dirty(0.0)?;
        Ok(())
    }

    fn schedule_appbar_check(&mut self) {
        if self.register_appbars && !self.pending_appbar_check {
            self.appbar_check.get_or_insert_with(|| Instant::now() + APPBAR_SETTLE);
        }
    }

    fn ensure_appbars(&mut self) {
        self.appbar_check = None;
        // A successful registration can be lost while Explorer finishes signing
        // in. Read the current work areas, not the snapshot from host creation.
        let monitors = self.enabled_monitors();
        if self.any_fullscreen() || self.probe_fullscreen(&monitors, false) {
            self.pending_appbar_check = true;
            return;
        }
        self.pending_appbar_check = false;
        let mut missing = self.hosts.iter_mut().filter(|h| {
            let Some(bars) = &h.appbar else { return true };
            monitors.iter().find(|m| m.hmon == h.desc.hmon)
                .is_some_and(|m| !bars.is_reserved(m.rect, m.work))
        }).peekable();
        if missing.peek().is_none() {
            self.appbar_retry_delay = APPBAR_SETTLE;
            return;
        }

        // The logon task can run before Explorer has a taskbar. Do not let
        // our proxy become the only Shell_TrayWnd in that interval.
        if explorer_tray_ready() && stop_tray_service() {
            for h in missing {
                // Explorer may have discarded the registration itself. Remove
                // any surviving edges before issuing a fresh ABM_NEW for each.
                h.appbar = None;
                let gap = (self.config.motionwm.outer_gap_compensation_dp * h.desc.scale()).round() as i32;
                let left = (h.bar_w_px as i32 - gap).max(1);
                let border = (h.border_t_px as i32 - gap).max(1);
                match FrameAppBars::register(self.hinst, &h.desc, left, border) {
                    Ok(bars) => h.appbar = Some(bars),
                    Err(err) => eprintln!("AppBar registration failed on {}: {err}", h.desc.device_name),
                }
            }
            spawn_tray_service(self.bus.sender());
        }
        // Verify even after success. Back off only while an edge is missing.
        self.appbar_check = Some(Instant::now() + self.appbar_retry_delay);
        self.appbar_retry_delay = (self.appbar_retry_delay * 2).min(Duration::from_secs(30));
    }

    fn recover_graphics_device(&mut self) -> Result<()> {
        let gfx = GraphicsEngine::new()?;
        self.destroy_hosts();
        self.gfx = gfx;
        set_detected_gpu_name(self.gfx.adapter_name());
        self.create_hosts()
    }

    fn retry_device_recovery(&mut self, err: windows::core::Error) {
        eprintln!("Graphics recovery failed, retrying in 500ms: {err}");
        self.device_recovery_retry_at = Some(Instant::now() + Duration::from_millis(500));
    }

    fn close_all_panels(&mut self, mon_idx: usize) {
        if let Some(h) = self.hosts.get_mut(mon_idx) {
            // The dashboard is already painted. Its closing slide only moves
            // the clip and surface brush. Preserve pending real invalidations.
            h.panel_dirty |= !h.dash_open;
            h.dash_open = false;
            h.dash_anim.set_target(0.0, 0.22, AnimCurve::Standard);
            h.popout_anim.set_target(0.0, 0.20, AnimCurve::Standard);
            h.right_anim.set_target(0.0, 0.20, AnimCurve::Standard);
            h.hover_close_at = None;
            h.clip_dirty = true;
        }
    }

    fn open_dashboard(&mut self, mon_idx: usize) {
        if self.hosts.get(mon_idx).is_none_or(|h| h.is_fullscreen || h.dash_open) {
            return;
        }
        if !self.hosts.iter().any(|h| h.dash_open) {
            let include_network = self.hosts.get(mon_idx).is_some_and(|h| h.dashboard.tab() == 2);
            let _ = self.gauge_request.try_send((true, include_network));
            self.last_gauge_sample = Instant::now();
        }
        static PROFILE_PREWARM: std::sync::Once = std::sync::Once::new();
        PROFILE_PREWARM.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("profile-decode".into())
                .spawn(|| {
                    let com_ok = unsafe {
                        CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED)
                    }
                    .is_ok();
                    let _ = render::draw::profile_pixels();
                    if com_ok {
                        unsafe { windows::Win32::System::Com::CoUninitialize() };
                    }
                });
        });
        let init_ram_pct = if self.gauges.ram_total_gb > 0.1 {
            (self.gauges.ram_used_gb / self.gauges.ram_total_gb * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let init_cpu = self.gauges.cpu_pct;
        let init_disk = self.gauges.disk_used_pct;
        if let Some(h) = self.hosts.get_mut(mon_idx) {
            h.cpu_anim.set_target(init_cpu, 0.25, AnimCurve::StandardDecel);
            h.ram_anim.set_target(init_ram_pct, 0.25, AnimCurve::StandardDecel);
            h.disk_anim.set_target(init_disk, 0.25, AnimCurve::StandardDecel);
            h.popout_anim.snap(0.0);
            h.popout_kind = PopoutKind::None;
            h.right_anim.snap(0.0);
            h.right_mode = RightPanelMode::None;
            h.osd_close_at = None;
            h.toast_close_at = None;
            h.dash_open = true;
            h.playback = PlaybackMotion::new(self.media.playing);
            h.render_cache.prewarm_media();
            h.hovered_panel_idx = None;
            h.dash_grace_until = Some(Instant::now() + Duration::from_millis(1200));
            h.dash_anim.set_target(1.0, AnimCurve::ExpressiveDefaultSpatial.default_duration_s(), AnimCurve::ExpressiveDefaultSpatial);
            h.hover_close_at = None;
            h.clip_dirty = true;
            h.panel_dirty = true;
        }
        if self.hosts.get(mon_idx).is_some_and(|h| h.dashboard.tab() == 1) {
            self.retry_failed_lyrics();
        }
        self.sync_lyrics();
    }

    fn open_popout(&mut self, mon_idx: usize, kind: PopoutKind, center_y: f32) {
        if kind == PopoutKind::None || self.hosts.get(mon_idx).is_none_or(|h| h.is_fullscreen) {
            return;
        }
        let content = self.popout_content();
        let switch = self.switch_target(kind, RightPanelMode::None);
        let cfg = &self.config;
        if let Some(h) = self.hosts.get_mut(mon_idx) {
            if h.right_anim.to > 0.5 && matches!(h.right_mode, RightPanelMode::Session | RightPanelMode::Notifications) {
                return;
            }
            if h.popout_kind == kind && h.popout_anim.to > 0.5 {
                h.hover_close_at = None;
                return;
            }
            let was_open = h.popout_anim.value > 0.005 && h.popout_kind != PopoutKind::None;
            if kind == PopoutKind::ActiveWindow {
                h.preview_aspect = self.motionwm.focused_window.as_ref().map(|window| {
                    let mut bounds = RECT::default();
                    let hwnd = HWND(window.handle as *mut _);
                    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut bounds) }.is_ok()
                        && bounds.right > bounds.left && bounds.bottom > bounds.top {
                        (bounds.right - bounds.left) as f32 / (bounds.bottom - bounds.top) as f32
                    } else { 16. / 9. }
                });
            }
            let (tw, th) = h.popout_target_dims_px(kind, cfg, content);
            let ty = h.clamped_popout_y(center_y, th, cfg);
            h.switch_anim.snap(switch);
            h.dash_open = false;
            h.dash_anim.snap(0.0);
            h.right_anim.snap(0.0);
            h.right_mode = RightPanelMode::None;
            h.osd_close_at = None;
            h.toast_close_at = None;
            // Let the incoming labels emerge as the shell reaches the new anchor.
            if was_open && kind != h.popout_kind {
                h.popout_content.snap(0.);
                h.popout_content.set_target(1., 0.21, AnimCurve::Standard);
            } else {
                h.popout_content.snap(1.);
            }
            h.popout_kind = kind;
            h.popout_center_y = center_y;
            h.popout_opened_at = Instant::now();
            h.hovered_tray_idx = None;
            h.hovered_panel_idx = None;
            if was_open {
                // Liquid-glass morph directly from the previous popout's Y/W/H (`00:11–00:17`!)
                h.popout_y_anim.set_target(ty, 0.30, AnimCurve::ExpressiveDefaultSpatial);
                h.popout_w_anim.set_target(tw, 0.30, AnimCurve::ExpressiveDefaultSpatial);
                h.popout_h_anim.set_target(th, 0.30, AnimCurve::ExpressiveDefaultSpatial);
            } else {
                h.popout_y_anim.snap(ty);
                h.popout_w_anim.snap(tw);
                h.popout_h_anim.snap(th);
            }
            h.popout_anim.set_target(1.0, 0.36, AnimCurve::ExpressiveDefaultSpatial);
            h.hover_close_at = None;
            h.clip_dirty = true;
            h.panel_dirty = true;
        }
        if kind == PopoutKind::ActiveWindow {
            if let Some(hwnd) = self.motionwm.focused_window.as_ref().map(|w| w.handle) {
                let tx = self.bus.sender();
                std::thread::Builder::new()
                    .name("win-preview".into())
                    .spawn(move || {
                        if let Some(prev) = capture_window_preview(hwnd, 1000, 740) {
                            tx.send(ShellEvent::WindowPreviewReady(prev));
                        }
                    })
                    .ok();
            }
        }
        match kind {
            // The mode may have been changed in Windows Settings since the last read.
            PopoutKind::Battery => self.handle_shell_event(ShellEvent::BatteryUpdated(read_battery_state())),
            PopoutKind::Network if self.wifi_radio.is_some() => self.devices_ctl.refresh_wifi(),
            PopoutKind::Bluetooth => self.devices_ctl.refresh_bluetooth(),
            _ => {}
        }
    }

    /// What decides the height of a popout right now.
    fn popout_content(&self) -> PopoutContent {
        PopoutContent {
            tray_icons: self.tray_icons.len(),
            preview_aspect: None,
            audio_outputs: self.audio.outputs.len(),
            wifi_switch: self.wifi_radio.is_some(),
            wifi_rows: wifi_rows(&self.wifi_networks, self.wifi_radio),
            bluetooth_rows: bluetooth_rows(&self.bluetooth_devices, self.bluetooth.powered),
        }
    }

    /// Where the knob of a panel's switch belongs: 0 is off, 1 is on.
    fn switch_target(&self, popout: PopoutKind, right: RightPanelMode) -> f32 {
        let on = match (right, popout) {
            (RightPanelMode::Session, _) => self.keep_awake,
            (_, PopoutKind::Network) => self.wifi_radio == Some(true),
            (_, PopoutKind::Bluetooth) => self.bluetooth.powered,
            _ => false,
        };
        f32::from(u8::from(on))
    }

    /// Slides visible switches to the state they now represent.
    fn move_switches(&mut self) {
        let targets: Vec<f32> = self.hosts.iter()
            .map(|h| self.switch_target(h.popout_kind, h.right_mode))
            .collect();
        for (h, target) in self.hosts.iter_mut().zip(targets) {
            if h.right_mode == RightPanelMode::Session
                || matches!(h.popout_kind, PopoutKind::Network | PopoutKind::Bluetooth)
            {
                h.switch_anim.set_target(target, 0.18, AnimCurve::Standard);
                h.panel_dirty = true;
            }
            // Its quick toggles show the same states.
            h.panel_dirty |= h.right_mode == RightPanelMode::Notifications;
        }
    }

    fn popout_open(&self, kind: PopoutKind) -> bool {
        self.hosts.iter().any(|h| h.popout_kind == kind && h.popout_anim.to > 0.5)
    }

    /// Applies a new config in place. Only layout changes rebuild the windows,
    /// which closes the panels and makes the window manager tile again.
    fn apply_config(&mut self, next: ShellConfig) {
        if next == self.config {
            return;
        }
        let old = std::mem::replace(&mut self.config, next);
        if old.media.preferred_players != self.config.media.preferred_players {
            self.media_ctl.set_preferred_players(self.config.media.preferred_players.clone());
        }
        let (before, after) = (&old.appearance, &self.config.appearance);
        if before.theme != after.theme
            || before.dynamic_wallpaper != after.dynamic_wallpaper
            || before.pinned_seed != after.pinned_seed
        {
            self.palette_generation = self.palette_generation.wrapping_add(1);
            if after.dynamic_wallpaper {
                spawn_wallpaper_palette_resolve(after.clone(), self.bus.sender(), self.palette_generation);
            } else {
                (self.palette, self.wall_luminance) = resolve_palette(after);
            }
        }
        if old.needs_rebuild(&self.config) {
            self.sync_lyrics();
            if let Err(err) = self.rebuild_monitors() {
                self.retry_device_recovery(err);
            }
            return;
        }
        let tint = self.palette.surface.with_alpha(self.config.appearance.surface_opacity);
        let blur = self.config.appearance.blur_sigma_dp;
        let hide = self.config.interaction.hide_on_fullscreen;
        let mut entered_fullscreen = false;
        for h in &mut self.hosts {
            let _ = h.tree.set_tint(tint);
            if blur != old.appearance.blur_sigma_dp {
                if let Err(err) = h.tree.set_blur(&self.gfx, blur * h.desc.scale()) {
                    eprintln!("Could not change the blur: {err}");
                }
                h.clip_dirty = true;
            }
            if h.apply_fullscreen(hide) && h.is_fullscreen {
                entered_fullscreen = true;
            }
            h.bar_dirty = true;
            h.panel_dirty = true;
        }
        if entered_fullscreen && self.hosts.iter().all(MonitorHost::panels_closed) {
            self.gpu_trim_at.get_or_insert_with(|| Instant::now() + GPU_TRIM_DELAY);
        }
        if old.hotkeys != self.config.hotkeys {
            if let Some(h) = self.hosts.first() {
                hotkeys::unregister_all(h.visual_hwnd);
                hotkeys::register_all(h.visual_hwnd, &self.config.hotkeys);
            }
        }
        if !hide {
            self.flush_after_fullscreen();
        }
        self.sync_lyrics();
    }

    /// Applies a change from the Settings page at once and saves it shortly after.
    fn change_setting(&mut self, setting: Setting) {
        let mut changes = vec![setting];
        // Picking a fixed palette means no longer following the wallpaper.
        if matches!(setting, Setting::Theme(_)) && self.config.appearance.dynamic_wallpaper {
            changes.push(Setting::WallpaperColors(false));
        }
        let mut next = self.config.clone();
        for change in &changes {
            change.apply(&mut next);
        }
        if next == self.config {
            return;
        }
        self.unsaved.extend(changes);
        self.save_retries = 0;
        self.save_at = Some(Instant::now() + SAVE_DELAY);
        self.apply_config(next);
    }

    fn save_settings(&mut self) {
        self.save_at = None;
        if self.unsaved.is_empty() {
            return;
        }
        let mut scratch = self.config.clone();
        let mut fields = Vec::new();
        for setting in &self.unsaved {
            let field = setting.apply(&mut scratch);
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        if fields.is_empty() {
            self.unsaved.clear();
            self.save_retries = 0;
            return;
        }
        match save_fields(&self.config, &fields) {
            Ok(rev) => {
                self.unsaved.clear();
                self.save_retries = 0;
                self.saved_config_rev = rev;
            }
            Err(err) => {
                eprintln!("Could not save the settings: {err}");
                // Keep pending edits for later retries, external fixes, or shutdown.
                if self.save_retries < 3 {
                    let delay_ms = 1000u64 << self.save_retries;
                    self.save_retries += 1;
                    self.save_at = Some(Instant::now() + Duration::from_millis(delay_ms));
                }
            }
        }
    }

    /// Clears a previously failed lyrics request so re-entering Media can retry it.
    fn retry_failed_lyrics(&mut self) {
        if self.lyrics_failed.is_some() && self.lyrics_requested == self.lyrics_failed {
            self.lyrics_requested = None;
            self.lyrics_failed = None;
        }
    }

    /// Asks for the current track's lyrics, but only once the Media page shows.
    fn sync_lyrics(&mut self) {
        self.lyrics_ctl.set_enabled(self.config.media.lyrics);
        if !self.config.media.lyrics {
            self.lyrics_requested = None;
            self.lyrics_failed = None;
            self.lyrics = None;
            return;
        }
        if !self.media.active
            || self.media.title.is_empty()
            || !self.hosts.iter().any(|h| h.dash_open && h.dashboard.tab() == 1)
        {
            return;
        }
        let duration = self.media.timeline.as_ref().map_or(0., |timeline| timeline.duration);
        let key = TrackKey { title: self.media.title.clone(), artist: self.media.artist.clone() };
        let req_key = LyricsRequestKey {
            track: key.clone(),
            album: self.media.album.clone(),
            duration_secs: services::lyrics::normalize_duration_secs(duration),
        };
        if self.lyrics_requested.as_ref() == Some(&req_key) {
            return;
        }
        self.lyrics_requested = Some(req_key);
        self.lyrics_failed = None;
        self.lyrics_ctl.request(key, self.media.album.clone(), duration);
    }

    /// Picks up the latest visualizer levels for this frame.
    fn read_spectrum(&mut self) {
        let mut bands = [0.; SPECTRUM_BANDS];
        self.spectrum_bands.clear();
        if self.spectrum.read(&mut bands) {
            self.spectrum_bands.extend_from_slice(&bands);
        }
    }

    /// Audio is only captured while the Media page shows something playing.
    fn sync_spectrum(&self) {
        let shown = self.hosts.iter().any(|h| h.dash_open && !h.is_fullscreen && h.dashboard.tab() == 1);
        self.spectrum.set_active(shown && self.media.playing);
    }

    fn apply_device_update(&mut self, update: DeviceUpdate) {
        match update {
            DeviceUpdate::Wifi(list) => {
                if self.wifi_networks != list {
                    self.wifi_networks = list;
                    self.refit_popout(PopoutKind::Network);
                }
            }
            DeviceUpdate::Bluetooth(devices) => {
                if self.bluetooth_devices != devices {
                    self.bluetooth_devices = devices;
                    self.refit_popout(PopoutKind::Bluetooth);
                }
            }
            DeviceUpdate::ConnectFailed(message) => self.show_toast(NotificationItem {
                id: u32::MAX,
                app_name: "Caelestia".into(),
                title: "Couldn't connect".into(),
                body: message,
                time_label: "now".into(),
                icon: None,
            }),
        }
    }

    /// Shows a short message of our own where notification toasts appear.
    fn show_toast(&mut self, item: NotificationItem) {
        // On the monitor whose popup asked, closing that popup to make room.
        let index = self.hosts.iter().position(|h| h.popout_anim.to > 0.5).unwrap_or(0);
        let Some(h) = self.hosts.get_mut(index) else { return };
        if h.is_fullscreen || matches!(h.right_mode, RightPanelMode::Notifications | RightPanelMode::Session) {
            return;
        }
        h.popout_anim.set_target(0., 0.20, AnimCurve::Standard);
        h.hover_close_at = None;
        h.active_toast = Some(item);
        self.open_right_panel(index, RightPanelMode::Toast);
    }

    /// Resizes an open popout whose content grew or shrank.
    fn refit_popout(&mut self, kind: PopoutKind) {
        let content = self.popout_content();
        for h in &mut self.hosts {
            if h.popout_kind != kind {
                continue;
            }
            let (_, height) = h.popout_target_dims_px(kind, &self.config, content);
            let top = h.clamped_popout_y(h.popout_center_y, height, &self.config);
            h.popout_y_anim.set_target(top, 0.25, AnimCurve::Standard);
            h.popout_h_anim.set_target(height, 0.25, AnimCurve::Standard);
            h.panel_dirty = true;
            h.clip_dirty = true;
        }
    }

    fn apply_keep_awake(&mut self, on: bool) {
        if !set_keep_awake(on) {
            return;
        }
        self.keep_awake = on;
        for h in &mut self.hosts {
            h.bar_dirty = true;
        }
        self.move_switches();
    }

    /// Jumps within the current track, showing the new position at once.
    fn seek_media(&mut self, fraction: f32) {
        let Some(timeline) = &mut self.media.timeline else { return };
        timeline.position = f64::from(fraction) * timeline.duration;
        timeline.sampled_at = Instant::now();
        self.media_ctl.seek(fraction);
        for h in &mut self.hosts {
            h.panel_dirty |= h.dash_open;
        }
    }

    fn open_right_panel(&mut self, mon_idx: usize, mode: RightPanelMode) {
        let switch = self.switch_target(PopoutKind::None, mode);
        if let Some(h) = self.hosts.get_mut(mon_idx) {
            if h.is_fullscreen {
                return;
            }
            // OS feedback must never replace the surface the user is interacting with.
            if matches!(mode, RightPanelMode::Osd(_) | RightPanelMode::Toast)
                && (h.dash_open || h.popout_anim.to > 0.5 ||
                    (matches!(h.right_mode, RightPanelMode::Session | RightPanelMode::Notifications)
                        && h.right_anim.to > 0.5)) {
                return;
            }
            h.dash_open = false;
            h.dash_anim.snap(0.0);
            h.popout_anim.snap(0.0);
            h.popout_kind = PopoutKind::None;
            h.right_mode = mode;
            h.switch_anim.snap(switch);
            h.expanded_apps.clear();
            h.first_notification = 0;
            if mode == RightPanelMode::Notifications {
                h.layout_notifications(&self.notifications, &self.config);
            }
            h.hovered_panel_idx = None;
            h.hover_close_at = None;
            h.right_anim.set_target(1.0, 0.38, AnimCurve::ExpressiveDefaultSpatial);
            h.osd_close_at = match mode {
                RightPanelMode::Osd(_) => Some(Instant::now() + Duration::from_millis(1600)),
                _ => None,
            };
            h.toast_close_at = match mode {
                RightPanelMode::Toast => Some(Instant::now() + Duration::from_millis(4500)),
                _ => None,
            };
            h.clip_dirty = true;
            h.panel_dirty = true;
        }
    }

    fn handle_shell_event(&mut self, ev: ShellEvent) {
        match ev {
            ShellEvent::Lyrics { key, lyrics, failed } => {
                if self.lyrics_requested.as_ref().is_some_and(|r| r.track == key) {
                    if failed {
                        self.lyrics_failed = self.lyrics_requested.clone();
                        self.lyrics = Some((key, None));
                    } else {
                        self.lyrics_failed = None;
                        self.lyrics = Some((key, lyrics));
                    }
                    for h in &mut self.hosts {
                        h.panel_dirty |= h.dash_open && h.dashboard.tab() == 1;
                    }
                }
            }
            ShellEvent::Devices(update) => self.apply_device_update(update),
            ShellEvent::PaletteUpdated { generation, palette, wall_luminance } => {
                if generation != self.palette_generation {
                    return;
                }
                self.palette = palette;
                self.wall_luminance = wall_luminance;
                let tint = self.palette.surface.with_alpha(self.config.appearance.surface_opacity);
                for h in &mut self.hosts {
                    let _ = h.tree.set_tint(tint);
                    h.bar_dirty = true;
                    h.panel_dirty = true;
                }
            }
            ShellEvent::ConfigReloaded { config: new_cfg, save_revision } => {
                if save_revision < self.saved_config_rev {
                    return;
                }
                let mut next = *new_cfg;
                // Changes not yet written would otherwise be undone here.
                for setting in &self.unsaved {
                    setting.apply(&mut next);
                }
                if !self.unsaved.is_empty() {
                    self.save_retries = 0;
                    self.save_at = Some(Instant::now() + SAVE_DELAY);
                }
                self.apply_config(next);
            }
            ShellEvent::MotionWmUpdated(st) => {
                let was_fullscreen = self.any_fullscreen();
                let focus_changed = self.motionwm.focused_window != st.focused_window;
                if let Some(window) = &st.focused_window {
                    let same_window = self.motionwm.focused_window.as_ref()
                        .is_some_and(|old| old.handle == window.handle && old.id == window.id);
                    if !same_window && window.handle != 0 && !self.window_icons.iter().any(|i| i.matches(window)) {
                        let _ = self.icon_request.send((window.id.clone(), window.handle));
                    }
                }
                let mut entered_fullscreen = false;
                for h in &mut self.hosts {
                    let monitor = st.monitors.get(&h.desc.device_name);
                    h.fullscreen_sources.motionwm = monitor.is_some_and(|mg| mg.has_fullscreen);
                    if h.apply_fullscreen(self.config.interaction.hide_on_fullscreen) && h.is_fullscreen {
                        entered_fullscreen = true;
                    }
                    h.bar_dirty |= focus_changed
                        || self.motionwm.connected != st.connected
                        || self.motionwm.monitors.get(&h.desc.device_name) != monitor;
                    h.panel_dirty |= focus_changed && h.popout_kind == PopoutKind::ActiveWindow;
                }
                if entered_fullscreen && self.hosts.iter().all(MonitorHost::panels_closed) {
                    self.gpu_trim_at.get_or_insert_with(|| Instant::now() + GPU_TRIM_DELAY);
                }
                self.motionwm = st;
                set_fullscreen_active(self.any_fullscreen());
                if was_fullscreen {
                    self.flush_after_fullscreen();
                }
            }
            ShellEvent::AudioUpdated { state, show_osd } => {
                // Scrolling the volume sends a stream of updates, and the bar
                // only changes when its glyph does.
                let bar_changed = audio_bar_key(&self.audio) != audio_bar_key(&state);
                let changed = self.audio != state;
                let resized = self.audio.outputs.len() != state.outputs.len();
                self.audio = state;
                for h in &mut self.hosts {
                    h.bar_dirty |= bar_changed;
                    if changed
                        && (h.popout_kind == PopoutKind::Audio
                            || h.right_mode == RightPanelMode::Notifications
                            || (h.dash_open && h.dashboard.tab() == 1))
                    {
                        h.panel_dirty = true;
                    }
                }
                if resized {
                    self.refit_popout(PopoutKind::Audio);
                }
                if let Some(osd) = show_osd {
                    self.open_right_panel(0, RightPanelMode::Osd(osd));
                }
            }
            ShellEvent::BrightnessUpdated { percent, show_osd } => {
                self.brightness_pct = percent;
                if show_osd {
                    self.open_right_panel(0, RightPanelMode::Osd(OsdKind::Brightness));
                }
            }
            ShellEvent::LockKeysUpdated { state, show_osd } => {
                let changed = self.lock_keys != state;
                self.lock_keys = state;
                for h in &mut self.hosts {
                    h.bar_dirty |= changed;
                }
                if let Some(osd) = show_osd {
                    self.open_right_panel(0, RightPanelMode::Osd(osd));
                }
            }
            ShellEvent::TimelineUpdated(timeline) => {
                self.media.timeline = timeline;
                for h in &mut self.hosts {
                    if h.dash_open && h.dashboard.tab() <= 1 {
                        h.panel_dirty = true;
                    }
                }
            }
            ShellEvent::MediaUpdated(m) => {
                if (&self.media.app_id, &self.media.title, &self.media.artist)
                    != (&m.app_id, &m.title, &m.artist)
                {
                    for h in &mut self.hosts {
                        h.dashboard.lyrics_scroll = 0;
                    }
                }
                let art_changed = match (&self.media.art_bgra, &m.art_bgra) {
                    (Some(old), Some(new)) => !std::sync::Arc::ptr_eq(old, new),
                    (None, None) => false,
                    _ => true,
                };
                self.media = m;
                for h in &mut self.hosts {
                    if art_changed {
                        h.render_cache.clear_album();
                    }
                    if h.dash_open {
                        h.playback.set_playing(self.media.playing);
                        h.panel_dirty = true;
                    }
                }
                self.sync_lyrics();
            }
            // Wi-Fi reports every scan and power events arrive in bursts. Most
            // repeat the current state, so they should not repaint anything.
            ShellEvent::NetworkUpdated(n) => {
                if self.network == n {
                    return;
                }
                let moved = self.network.connected != n.connected || self.network.ssid != n.ssid;
                self.network = n;
                for h in &mut self.hosts {
                    h.bar_dirty = true;
                    if h.popout_kind == PopoutKind::Network {
                        h.panel_dirty = true;
                    }
                }
                // Signal changes alone must not rescan, which would report more changes.
                if moved && self.popout_open(PopoutKind::Network) {
                    self.devices_ctl.refresh_wifi();
                }
            }
            ShellEvent::BluetoothUpdated(b) => {
                let confirmed = self.pending_bluetooth_radio == Some(b.powered);
                if self.bluetooth == b && !confirmed {
                    return;
                }
                self.pending_bluetooth_radio = None;
                self.bluetooth = b;
                for h in &mut self.hosts {
                    h.bar_dirty = true;
                }
                self.move_switches();
                self.refit_popout(PopoutKind::Bluetooth);
                if self.popout_open(PopoutKind::Bluetooth) {
                    self.devices_ctl.refresh_bluetooth();
                }
            }
            ShellEvent::WifiRadioUpdated(on) => {
                let confirmed = self.pending_wifi_radio.is_some() && self.pending_wifi_radio == on;
                if self.wifi_radio == on && !confirmed {
                    return;
                }
                self.pending_wifi_radio = None;
                self.wifi_radio = on;
                self.refit_popout(PopoutKind::Network);
                self.move_switches();
                if on.is_some() && self.popout_open(PopoutKind::Network) {
                    self.devices_ctl.refresh_wifi();
                }
            }
            ShellEvent::BatteryUpdated(b) => {
                if self.battery == b {
                    return;
                }
                self.battery = b;
                for h in &mut self.hosts {
                    h.bar_dirty = true;
                    if h.popout_kind == PopoutKind::Battery {
                        h.panel_dirty = true;
                    }
                }
            }
            ShellEvent::WeatherUpdated(w) => {
                self.weather = w;
                for h in &mut self.hosts {
                    if h.dash_open {
                        h.panel_dirty = true;
                    }
                }
            }
            ShellEvent::SysGaugesUpdated(g) => {
                self.gauges = g;
                let ram_pct = if self.gauges.ram_total_gb > 0.1 {
                    (self.gauges.ram_used_gb / self.gauges.ram_total_gb * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                for h in &mut self.hosts {
                    if !h.dash_open || !matches!(h.dashboard.tab(), 0 | 2) { continue; }
                    h.cpu_anim.set_target(self.gauges.cpu_pct, 0.36, AnimCurve::StandardDecel);
                    h.ram_anim.set_target(ram_pct, 0.36, AnimCurve::StandardDecel);
                    h.disk_anim.set_target(self.gauges.disk_used_pct, 0.36, AnimCurve::StandardDecel);
                    if h.dash_open {
                        h.panel_dirty = true;
                    }
                }
            }
            ShellEvent::NotificationsUpdated { items, newest_toast } => {
                self.notifications = items;
                for h in &mut self.hosts {
                    if h.right_mode == RightPanelMode::Notifications {
                        h.layout_notifications(&self.notifications, &self.config);
                    }
                }
                if let Some(toast) = newest_toast {
                    if let Some(h) = self.hosts.first_mut() {
                        if !h.is_fullscreen && h.right_mode != RightPanelMode::Notifications && h.right_mode != RightPanelMode::Session {
                            h.active_toast = Some(toast);
                            self.open_right_panel(0, RightPanelMode::Toast);
                        }
                    }
                }
            }
            ShellEvent::TrayUpdated(icons) => {
                let bar_changed = render::draw::tray_bar_changed(&self.tray_icons, &icons);
                let count_changed = self.tray_icons.len() != icons.len();
                self.tray_icons = icons;
                for h in &mut self.hosts {
                    h.bar_dirty |= bar_changed;
                    if h.popout_kind == PopoutKind::TrayOverflow {
                        h.panel_dirty = true;
                    }
                }
                if count_changed {
                    self.refit_popout(PopoutKind::TrayOverflow);
                }
            }
            ShellEvent::WindowIconReady(icon) => {
                // Ignore late results after a focus switch. Windows can recycle HWNDs.
                let Some(window) = self.motionwm.focused_window.as_ref().filter(|w| icon.matches(w)) else {
                    return;
                };
                self.window_icons.retain(|i| !i.matches(window));
                self.window_icons.insert(0, icon);
                self.window_icons.truncate(8); // At most 2 MiB of 256px icons.
                for h in &mut self.hosts {
                    h.bar_dirty = true;
                    h.panel_dirty |= h.popout_kind == PopoutKind::ActiveWindow;
                }
            }
            ShellEvent::WindowPreviewReady(prev) => {
                self.active_preview = Some(prev);
                for h in &mut self.hosts {
                    if h.popout_kind == PopoutKind::ActiveWindow {
                        h.panel_dirty = true;
                    }
                }
            }
            ShellEvent::FullscreenChanged { monitor_device, is_fullscreen } => {
                let mut entered_fullscreen = false;
                if let Some(h) = self.hosts.iter_mut().find(|h| h.desc.device_name == monitor_device) {
                    h.fullscreen_sources.shell = is_fullscreen;
                    h.fullscreen_sources.shell_exit_at = None;
                    if h.apply_fullscreen(self.config.interaction.hide_on_fullscreen) && h.is_fullscreen {
                        entered_fullscreen = true;
                    }
                }
                if entered_fullscreen && self.hosts.iter().all(MonitorHost::panels_closed) {
                    self.gpu_trim_at.get_or_insert_with(|| Instant::now() + GPU_TRIM_DELAY);
                }
                set_fullscreen_active(self.any_fullscreen());
                if !is_fullscreen {
                    self.flush_after_fullscreen();
                }
            }
            ShellEvent::HotkeyTriggered(action) => self.trigger_action(&action),
            ShellEvent::ClockTick => {
                for h in &mut self.hosts {
                    h.bar_dirty = true;
                    h.panel_dirty |= h.dash_open && h.dashboard.tab() == 0;
                }
            }
            ShellEvent::ExplorerRestarted => self.schedule_appbar_check(),
        }
    }

    fn trigger_action(&mut self, action: &str) {
        match action {
            "dashboard" => {
                let open = self.hosts.first().map(|h| h.dash_open).unwrap_or(false);
                if open {
                    self.close_all_panels(0);
                } else {
                    self.open_dashboard(0);
                }
            }
            "session" => {
                let open = self.hosts.first().map(|h| h.right_mode == RightPanelMode::Session && h.right_anim.to > 0.5).unwrap_or(false);
                if open {
                    self.close_all_panels(0);
                } else {
                    self.open_right_panel(0, RightPanelMode::Session);
                }
            }
            "notifications" => {
                let open = self.hosts.first().map(|h| h.right_mode == RightPanelMode::Notifications && h.right_anim.to > 0.5).unwrap_or(false);
                if open {
                    self.close_all_panels(0);
                } else {
                    self.notif_ctl.refresh();
                    self.open_right_panel(0, RightPanelMode::Notifications);
                }
            }
            "launcher" => {
                if !self.config.launcher.external_command.is_empty() {
                    let _ = std::process::Command::new(&self.config.launcher.external_command).spawn();
                }
            }
            _ => {}
        }
    }

    fn handle_ui_msg(&mut self, msg: UiMsg) {
        match msg {
            UiMsg::DisplayChanged | UiMsg::FullscreenProbe => {
                self.refresh_fullscreen(matches!(msg, UiMsg::DisplayChanged));
                let settle = Instant::now() + FULLSCREEN_SETTLE;
                self.fullscreen_recheck_at = Some(self.fullscreen_recheck_at.map_or(settle, |cur| cur.min(settle)));
            }
            UiMsg::WorkAreaChanged => self.schedule_appbar_check(),
            UiMsg::WallpaperChanged => {
                if self.config.appearance.dynamic_wallpaper {
                    self.palette_generation = self.palette_generation.wrapping_add(1);
                    spawn_wallpaper_palette_resolve(
                        self.config.appearance.clone(),
                        self.bus.sender(),
                        self.palette_generation,
                    );
                }
            }
            UiMsg::BrightnessChanged { hwnd, level } => {
                let event = self.hosts.first_mut()
                    .filter(|host| host.visual_hwnd == hwnd)
                    .and_then(|host| host.brightness_notifications.as_mut())
                    .and_then(|notifications| notifications.update(level));
                if let Some(event) = event {
                    self.handle_shell_event(event);
                }
            }
            UiMsg::PowerChanged => {
                self.handle_shell_event(ShellEvent::BatteryUpdated(read_battery_state()));
            }
            UiMsg::Hotkey(id) => {
                if let Some(name) = hotkeys::hotkey_action_name(id) {
                    self.trigger_action(name);
                }
            }
            // Input queued before SW_HIDE can arrive after a fullscreen probe.
            UiMsg::TopTriggerEnter { mon_idx }
            | UiMsg::BarMouseMove { mon_idx, .. }
            | UiMsg::BarMouseLeave { mon_idx }
            | UiMsg::BarClick { mon_idx, .. }
            | UiMsg::BarWheel { mon_idx, .. }
            | UiMsg::PanelMouseMove { mon_idx, .. }
            | UiMsg::PanelMouseLeave { mon_idx }
            | UiMsg::PanelClick { mon_idx, .. }
            | UiMsg::PanelWheel { mon_idx, .. }
                if self.hosts.get(mon_idx).is_none_or(|h| h.is_fullscreen) => return,
            UiMsg::TopTriggerEnter { mon_idx } => {
                if self.config.interaction.hover_dashboard {
                    self.open_dashboard(mon_idx);
                    if let Some(h) = self.hosts.get_mut(mon_idx) { h.dash_grace_until = None; }
                }
            }
            UiMsg::BarMouseMove { mon_idx, x, y } => {
                let mut trigger_popout: Option<(PopoutKind, f32)> = None;
                let close_delay = Duration::from_millis(self.config.interaction.hover_close_delay_ms);
                if let Some(h) = self.hosts.get_mut(mon_idx) {
                    h.pointer_in_bar = true;
                    let mut found_idx = None;
                    for (i, hr) in h.bar_hits.iter().enumerate() {
                        if hr.rect.contains(x, y) {
                            found_idx = Some(i);
                            if self.config.interaction.hover_popouts {
                                match hr.action {
                                    BarHitAction::ActiveWindow => trigger_popout = Some((PopoutKind::ActiveWindow, hr.center_y)),
                                    BarHitAction::Status(k) if k != PopoutKind::None => trigger_popout = Some((k, hr.center_y)),
                                    BarHitAction::TrayOverflow => trigger_popout = Some((PopoutKind::TrayOverflow, hr.center_y)),
                                    _ => {}
                                }
                            }
                            break;
                        }
                    }
                    if trigger_popout.is_some() {
                        h.hover_close_at = None;
                    } else if h.popout_anim.to > 0.5 && !h.pointer_in_panel {
                        // Moving to a non-popout bar region outside the popout's vertical span schedules clean close
                        let in_pop_y = h.panel_rect.map(|pr| y >= pr.y - 8.0 && y <= pr.bottom() + 8.0).unwrap_or(false);
                        if !in_pop_y && h.hover_close_at.is_none() {
                            h.hover_close_at = Some(Instant::now() + close_delay);
                        }
                    }
                    h.hover_bar(found_idx);
                }
                if let Some((kind, cy)) = trigger_popout {
                    self.open_popout(mon_idx, kind, cy);
                }
            }
            UiMsg::BarMouseLeave { mon_idx } => {
                let delay = Duration::from_millis(self.config.interaction.hover_close_delay_ms);
                if let Some(h) = self.hosts.get_mut(mon_idx) {
                    h.pointer_in_bar = false;
                    h.hover_bar(None);
                    if !h.pointer_in_panel && (h.popout_anim.to > 0.5 || h.dash_open) {
                        h.hover_close_at = Some(Instant::now() + delay);
                    }
                }
            }
            UiMsg::PanelMouseMove { mon_idx, x, y, left_down } => {
                let mut drag_vol: Option<(bool, f32)> = None;
                let mut drag_setting: Option<Setting> = None;
                if let Some(h) = self.hosts.get_mut(mon_idx) {
                    h.pointer_in_panel = true;
                    h.dash_grace_until = None;
                    h.hover_close_at = None;
                    let Some((x, y)) = h.panel_point(x, y) else {
                        unsafe { if let Ok(icon) = LoadCursorW(None, IDC_ARROW) { SetCursor(Some(icon)); } }
                        return;
                    };
                    let new_hov_idx = h.panel_hits.iter().position(|hr| hr.contains(x, y));
                    if h.dash_open {
                        let on_play = new_hov_idx.is_some_and(|i| matches!(h.panel_hits[i].action, PanelClickAction::MediaPlayPause));
                        h.playback.pointer(on_play, left_down);
                    }
                    let cursor = if new_hov_idx.is_some() {
                        windows::Win32::UI::WindowsAndMessaging::IDC_HAND
                    } else { IDC_ARROW };
                    unsafe { if let Ok(icon) = LoadCursorW(None, cursor) { SetCursor(Some(icon)); } }
                    if h.hovered_panel_idx != new_hov_idx {
                        if !h.dash_open && new_hov_idx.is_some() {
                            h.hover_fade.snap(0.);
                            h.hover_fade.set_target(1., 0.15, AnimCurve::ExpressiveFastEffects);
                        }
                        h.hovered_panel_idx = new_hov_idx;
                        h.panel_dirty = true;
                    }
                    if h.popout_kind == PopoutKind::TrayOverflow {
                        let new_hov = new_hov_idx.and_then(|idx| {
                            if let PanelClickAction::TrayClick(ti) = h.panel_hits[idx].action {
                                Some(ti)
                            } else {
                                None
                            }
                        });
                        if h.hovered_tray_idx != new_hov {
                            h.hovered_tray_idx = new_hov;
                            h.panel_dirty = true;
                        }
                    }
                    if left_down {
                        for hr in &h.panel_hits {
                            if hr.contains(x, y) {
                                let frac = ((x - hr.rect.x) / hr.rect.w.max(1.0)).clamp(0.0, 1.0);
                                match hr.action {
                                    PanelClickAction::AudioSetVolume => drag_vol = Some((false, frac)),
                                    PanelClickAction::MicSetVolume => drag_vol = Some((true, frac)),
                                    PanelClickAction::SettingSlider(slider) => drag_setting = Some(slider.at(frac)),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                if let Some((is_mic, frac)) = drag_vol {
                    if is_mic {
                        self.audio_ctl.set_mic_volume(frac);
                    } else {
                        self.audio_ctl.set_volume(frac);
                    }
                }
                if let Some(setting) = drag_setting {
                    self.change_setting(setting);
                }
            }
            UiMsg::PanelMouseLeave { mon_idx } => {
                let delay = Duration::from_millis(self.config.interaction.hover_close_delay_ms.max(320));
                if let Some(h) = self.hosts.get_mut(mon_idx) {
                    h.pointer_in_panel = false;
                    h.playback.pointer(false, false);
                    if h.hovered_tray_idx.take().is_some() | h.hovered_panel_idx.take().is_some() {
                        h.panel_dirty = true;
                    }
                    if !h.pointer_in_bar && (h.popout_anim.to > 0.5 || h.dash_open) {
                        h.hover_close_at = Some(Instant::now() + delay);
                    }
                }
            }
            UiMsg::BarClick { mon_idx, x, y, right, double_click } => {
                let hit = self
                    .hosts
                    .get(mon_idx)
                    .and_then(|h| h.bar_hits.iter().find(|hr| hr.rect.contains(x, y)).cloned());
                let mon_rect = self.hosts.get(mon_idx).map(|h| h.desc.rect).unwrap_or_default();
                let (cur_pop_kind, cur_pop_open, pop_age_ms) = self
                    .hosts
                    .get(mon_idx)
                    .map(|h| (h.popout_kind, h.popout_anim.to > 0.5, h.popout_opened_at.elapsed().as_millis()))
                    .unwrap_or((PopoutKind::None, false, 0));
                if let Some(hr) = hit {
                    match hr.action {
                        BarHitAction::Logo => self.trigger_action("dashboard"),
                        BarHitAction::Workspace(ws) => self.motionwm_ctl.focus_workspace(&ws),
                        BarHitAction::ActiveWindow => {
                            if cur_pop_open && cur_pop_kind == PopoutKind::ActiveWindow {
                                if pop_age_ms > 450 {
                                    self.close_all_panels(mon_idx);
                                }
                            } else {
                                self.open_popout(mon_idx, PopoutKind::ActiveWindow, hr.center_y);
                            }
                        }
                        BarHitAction::TrayIcon(idx) => {
                            if let Some(ic) = self.tray_icons.get(idx) {
                                let pt = POINT { x: mon_rect.left + x as i32, y: mon_rect.top + y as i32 };
                                dispatch_tray_click(ic, pt, right, double_click);
                            }
                        }
                        BarHitAction::TrayOverflow => {
                            if cur_pop_open && cur_pop_kind == PopoutKind::TrayOverflow {
                                if pop_age_ms > 450 {
                                    self.close_all_panels(mon_idx);
                                }
                            } else {
                                self.open_popout(mon_idx, PopoutKind::TrayOverflow, hr.center_y);
                            }
                        }
                        BarHitAction::Clock => {
                            if right {
                                self.trigger_action("notifications");
                            } else {
                                self.trigger_action("dashboard");
                            }
                        }
                        BarHitAction::Status(k) => {
                            if right && k == PopoutKind::Audio {
                                self.audio_ctl.toggle_mute();
                            } else if k != PopoutKind::None {
                                if cur_pop_open && cur_pop_kind == k {
                                    if pop_age_ms > 450 {
                                        self.close_all_panels(mon_idx);
                                    }
                                } else {
                                    self.open_popout(mon_idx, k, hr.center_y);
                                }
                            }
                        }
                        BarHitAction::KeepAwake => self.apply_keep_awake(false),
                        BarHitAction::Power => self.trigger_action("session"),
                    }
                } else {
                    // Clicking empty space on the bar cleanly dismisses any open panel
                    self.close_all_panels(mon_idx);
                }
            }
            UiMsg::PanelWheel { mon_idx, delta } => {
                let Some(h) = self.hosts.get_mut(mon_idx) else { return };
                if delta == 0 {
                    return;
                }
                // Wheel up moves toward the start of a list.
                let step = -(delta.signum() as isize);
                if h.right_mode == RightPanelMode::Notifications {
                    let last = notification_max_scroll(&self.notifications, &h.expanded_apps, h.notification_height);
                    h.first_notification = h.first_notification.saturating_add_signed(step).min(last);
                    h.hovered_panel_idx = None;
                    h.panel_dirty = true;
                } else if h.dash_open && h.dashboard.tab() == 1 && h.dashboard.lyrics_open {
                    let lines = self.lyrics.as_ref()
                        .and_then(|(_, lyrics)| lyrics.as_ref())
                        .map_or(0, |lyrics| lyrics.lines.len());
                    let scroll = h.dashboard.lyrics_scroll.saturating_add_signed(step);
                    h.dashboard.lyrics_scroll = scroll.min(lines.saturating_sub(1));
                    h.panel_dirty = true;
                }
            }
            UiMsg::BarWheel { mon_idx, y, delta } => {
                let Some(h) = self.hosts.get(mon_idx) else { return };
                let local_y = y - h.desc.rect.top as f32;
                let mon_h = h.desc.height() as f32;
                let hmon = h.desc.hmon;
                let on_ws = h.bar_hits.iter().any(|hr| {
                    matches!(hr.action, BarHitAction::Workspace(_))
                        && local_y >= hr.rect.y - 12.0
                        && local_y <= hr.rect.bottom() + 12.0
                });
                if on_ws {
                    if delta > 0 {
                        self.motionwm_ctl.focus_prev_workspace();
                    } else {
                        self.motionwm_ctl.focus_next_workspace();
                    }
                } else if local_y < mon_h * 0.5 {
                    self.audio_ctl.delta_volume(if delta > 0 { 0.05 } else { -0.05 });
                } else {
                    self.brightness_ctl.adjust(hmon, if delta > 0 { 5 } else { -5 });
                }
            }
            UiMsg::PanelClick { mon_idx, x, y, right, double_click } => {
                let Some(h) = self.hosts.get_mut(mon_idx) else { return };
                if h.dash_open {
                    let on_play = h.panel_point(x, y).is_some_and(|(u,v)| h.panel_hits.iter().any(|hit| {
                        matches!(hit.action,PanelClickAction::MediaPlayPause) && hit.rect.contains(u,v)
                    }));
                    h.playback.pointer(on_play, false);
                }
                let mon_rect = h.desc.rect;
                let Some(panel_origin) = h.panel_input_target else { return };
                let screen_pt = POINT {
                    x: mon_rect.left + panel_origin.x.floor() as i32 + x as i32,
                    y: mon_rect.top + panel_origin.y.floor() as i32 + y as i32,
                };
                let Some((x, y)) = h.panel_point(x, y) else { return };
                let hit = h.panel_hits.iter().position(|hr| hr.contains(x, y))
                    .map(|i| (i, h.panel_hits[i].clone()));
                if let Some((hit_index, hr)) = hit {
                    match hr.action {
                        PanelClickAction::AudioToggleMute => self.audio_ctl.toggle_mute(),
                        PanelClickAction::AudioSetVolume => {
                            let frac = ((x - hr.rect.x) / hr.rect.w.max(1.0)).clamp(0.0, 1.0);
                            self.audio_ctl.set_volume(frac);
                        }
                        PanelClickAction::MicToggleMute => self.audio_ctl.toggle_mic_mute(),
                        PanelClickAction::MicSetVolume => {
                            let frac = ((x - hr.rect.x) / hr.rect.w.max(1.0)).clamp(0.0, 1.0);
                            self.audio_ctl.set_mic_volume(frac);
                        }
                        PanelClickAction::MediaPrev => self.media_ctl.prev(),
                        PanelClickAction::MediaPlayPause => self.media_ctl.play_pause(),
                        PanelClickAction::MediaNext => self.media_ctl.next(),
                        PanelClickAction::MediaSelectSession { app_id, occurrence } => {
                            self.media_ctl.select_session(app_id, occurrence);
                        }
                        PanelClickAction::MediaCycleSession(delta) => {
                            self.media_ctl.cycle_session(delta);
                        }
                        PanelClickAction::SessionAction(act) => {
                            self.close_all_panels(mon_idx);
                            perform_session_action(act);
                        }
                        PanelClickAction::NotifDismiss(id) => {
                            if h.right_mode == RightPanelMode::Toast {
                                self.close_all_panels(mon_idx);
                            }
                            self.notif_ctl.dismiss(id);
                        }
                        PanelClickAction::NotifClearAll => self.notif_ctl.clear_all(),
                        PanelClickAction::TrayClick(idx) => {
                            if let Some(ic) = self.tray_icons.get(idx) {
                                dispatch_tray_click(ic, screen_pt, right, double_click);
                            }
                        }
                        PanelClickAction::DashTab(tab) => {
                            let mut entered_media = false;
                            let mut entered_perf = false;
                            let mut entered_settings = false;
                            if let Some(hm) = self.hosts.get_mut(mon_idx) {
                                hm.hovered_panel_idx = None;
                                // The avatar closes Settings again.
                                let closing = tab == SETTINGS_TAB && hm.dashboard.tab() == SETTINGS_TAB;
                                let target = if closing { hm.dashboard.previous_tab() } else { tab };
                                entered_media = target == 1 && hm.dashboard.tab() != 1;
                                entered_perf = target == 2 && hm.dashboard.tab() != 2;
                                entered_settings = target == SETTINGS_TAB && hm.dashboard.tab() != SETTINGS_TAB;
                                hm.dashboard.select(target);
                                hm.panel_dirty = true;
                            }
                            if entered_perf {
                                let _ = self.gauge_request.try_send((true, true));
                                self.last_gauge_sample = Instant::now();
                            }
                            if entered_settings {
                                self.startup_enabled = services::startup::is_enabled();
                            }
                            if entered_media {
                                self.retry_failed_lyrics();
                            }
                            self.sync_lyrics();
                        }
                        PanelClickAction::CalendarPrev => {
                            if let Some(hm) = self.hosts.get_mut(mon_idx) {
                                hm.cal_month_offset -= 1;
                                hm.panel_dirty = true;
                            }
                        }
                        PanelClickAction::CalendarNext => {
                            if let Some(hm) = self.hosts.get_mut(mon_idx) {
                                hm.cal_month_offset += 1;
                                hm.panel_dirty = true;
                            }
                        }
                        PanelClickAction::CalendarToday => {
                            if let Some(hm) = self.hosts.get_mut(mon_idx) {
                                hm.cal_month_offset = 0;
                                hm.panel_dirty = true;
                            }
                        }
                        PanelClickAction::OpenSettings(uri) => {
                            self.close_all_panels(mon_idx);
                            open_windows_settings(uri);
                        }
                        PanelClickAction::PowerProfile(mode) => {
                            set_power_profile(mode, self.battery.plugged_in);
                            self.handle_shell_event(ShellEvent::BatteryUpdated(read_battery_state()));
                        }
                        PanelClickAction::MediaSeek | PanelClickAction::MediaSeekArc { .. } => {
                            if let Some(fraction) = hr.seek_fraction(x, y) {
                                self.seek_media(fraction);
                            }
                        }
                        PanelClickAction::AudioOutput(id) => self.audio_ctl.set_output(id),
                        PanelClickAction::WifiSwitch => {
                            // Show the choice now; the radio reports back when done.
                            let on = self.wifi_radio != Some(true);
                            self.wifi_radio = Some(on);
                            self.pending_wifi_radio = Some(on);
                            self.radio_ctl.set(RadioSwitch::WiFi, on);
                            self.move_switches();
                            self.refit_popout(PopoutKind::Network);
                        }
                        PanelClickAction::BluetoothSwitch => {
                            let on = !self.bluetooth.powered;
                            self.bluetooth.powered = on;
                            self.pending_bluetooth_radio = Some(on);
                            self.radio_ctl.set(RadioSwitch::Bluetooth, on);
                            for h in &mut self.hosts {
                                h.bar_dirty = true;
                            }
                            self.move_switches();
                            self.refit_popout(PopoutKind::Bluetooth);
                        }
                        PanelClickAction::KeepAwake => {
                            let on = !self.keep_awake;
                            self.apply_keep_awake(on);
                        }
                        PanelClickAction::Setting(setting) => {
                            if let Some(h) = self.hosts.get_mut(mon_idx) {
                                // Slides the knob of the switch that was clicked.
                                h.switch_anim.snap(0.);
                                h.switch_anim.set_target(1., 0.18, AnimCurve::Standard);
                                h.dashboard.switch_flip = Some((hit_index, 0.));
                                h.panel_dirty = true;
                            }
                            self.change_setting(setting);
                        }
                        PanelClickAction::SettingSlider(slider) => {
                            let frac = ((x - hr.rect.x) / hr.rect.w.max(1.0)).clamp(0.0, 1.0);
                            self.change_setting(slider.at(frac));
                        }
                        PanelClickAction::ToggleStartup => {
                            let target = !self.startup_enabled;
                            if let Ok(enabled) = services::startup::set_enabled(target) {
                                self.startup_enabled = enabled;
                                if let Some(h) = self.hosts.get_mut(mon_idx) {
                                    h.switch_anim.snap(0.);
                                    h.switch_anim.set_target(1., 0.18, AnimCurve::Standard);
                                    h.dashboard.switch_flip = Some((hit_index, 0.));
                                }
                                for h in &mut self.hosts {
                                    h.panel_dirty = true;
                                }
                            }
                        }
                        PanelClickAction::EditConfig => {
                            self.close_all_panels(mon_idx);
                            // The editor should show the latest choices.
                            self.save_settings();
                            let _ = std::process::Command::new("notepad.exe").arg(config_file_path()).spawn();
                        }
                        PanelClickAction::SettingsPage => {
                            self.startup_enabled = services::startup::is_enabled();
                            if let Some(h) = self.hosts.get_mut(mon_idx).filter(|h| h.dash_open) {
                                // From the avatar on the overview: slide there.
                                h.hovered_panel_idx = None;
                                h.dashboard.select(SETTINGS_TAB);
                                h.panel_dirty = true;
                            } else if self.hosts.get(mon_idx).is_some_and(|h| !h.is_fullscreen) {
                                self.close_all_panels(mon_idx);
                                if let Some(h) = self.hosts.get_mut(mon_idx) {
                                    // Select Settings before opening so Media-only side effects do not run.
                                    h.dashboard.jump(SETTINGS_TAB);
                                }
                                self.open_dashboard(mon_idx);
                                if let Some(h) = self.hosts.get_mut(mon_idx) {
                                    // Time to move the pointer from the side to the dashboard.
                                    h.dash_grace_until = Some(Instant::now() + Duration::from_millis(2500));
                                    h.panel_dirty = true;
                                }
                            }
                        }
                        PanelClickAction::Screenshot => {
                            self.close_all_panels(mon_idx);
                            // Let the panel slide away so it is not in the picture.
                            self.screenshot_at = Some(Instant::now() + Duration::from_millis(320));
                        }
                        PanelClickAction::NotifExpand(app) => {
                            if let Some(h) = self.hosts.get_mut(mon_idx) {
                                match h.expanded_apps.iter().position(|open| *open == app) {
                                    Some(i) => {
                                        h.expanded_apps.remove(i);
                                    }
                                    None => h.expanded_apps.push(app),
                                }
                                h.layout_notifications(&self.notifications, &self.config);
                            }
                        }
                        PanelClickAction::NotifDismissGroup(app) => {
                            for item in self.notifications.iter().filter(|item| item.app_name == app) {
                                self.notif_ctl.dismiss(item.id);
                            }
                        }
                        PanelClickAction::WifiConnect(ssid) => self.devices_ctl.connect_wifi(ssid),
                        PanelClickAction::BluetoothDevice(id) => self.devices_ctl.toggle_bluetooth(id),
                        PanelClickAction::LyricsToggle => {
                            if let Some(h) = self.hosts.get_mut(mon_idx) {
                                h.dashboard.lyrics_open = !h.dashboard.lyrics_open;
                                h.dashboard.lyrics_scroll = 0;
                                h.hovered_panel_idx = None;
                                h.panel_dirty = true;
                            }
                        }
                        PanelClickAction::LyricSeek(time) => {
                            let duration = self.media.timeline.as_ref().map_or(0., |t| t.duration);
                            if duration > 0. {
                                self.seek_media((f64::from(time) / duration).clamp(0., 1.) as f32);
                            }
                        }
                    }
                }
            }
        }
    }

    fn check_timers(&mut self, now: Instant) {
        if self.fullscreen_recheck_at.is_some_and(|deadline| now >= deadline) {
            self.fullscreen_recheck_at = None;
            self.refresh_fullscreen(false);
            if self.any_fullscreen() {
                let fallback = now + FULLSCREEN_FALLBACK_RECHECK;
                self.fullscreen_recheck_at = Some(self.fullscreen_recheck_at.map_or(fallback, |cur| cur.min(fallback)));
            }
        }
        if self.input_reveal_retry_at.is_some_and(|dl| now >= dl) {
            self.input_reveal_retry_at = None;
        }
        if self.appbar_check.is_some_and(|deadline| now >= deadline) {
            self.ensure_appbars();
        }
        // Give the driver and compositor their temporary buffers back once every panel is closed.
        if self.gpu_trim_at.is_some_and(|deadline| now >= deadline) {
            self.gpu_trim_at = None;
            if self.hosts.iter().all(MonitorHost::panels_closed) {
                let mut released = false;
                for h in &mut self.hosts {
                    if h.tree.release_panel_surface().unwrap_or(false) {
                        released = true;
                    }
                    h.render_cache.trim_idle();
                    h.panel_rect = None;
                    h.panel_target_size = None;
                    h.panel_input_target = None;
                    h.sync_panel_input_hwnd(None);
                    h.panel_hits.clear();
                }
                self.fonts.trim_idle();
                if released {
                    let _ = self.gfx.commit();
                }
                self.gfx.trim_gpu();
            }
        }
        if self.save_at.is_some_and(|deadline| now >= deadline) {
            self.save_settings();
        }
        if self.screenshot_at.is_some_and(|deadline| now >= deadline) {
            self.screenshot_at = None;
            open_windows_settings("ms-screenclip:");
        }
        let mut need_gauge_refresh = false;
        let mut need_network = false;
        let close_delay = Duration::from_millis(self.config.interaction.hover_close_delay_ms);
        let cursor_pt = std::cell::LazyCell::new(|| unsafe {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() { Some(pt) } else { None }
        });
        for i in 0..self.hosts.len() {
            let mut close_hover = false;
            let mut close_right = false;
            if let Some(h) = self.hosts.get_mut(i) {
                // Ground-truth cursor-outside check ONLY while a hover popout or dashboard is open
                // (zero polling when closed!). Catches fast mouse exits even if Windows drops WM_MOUSELEAVE.
                let hover_panel_open = (h.popout_anim.to > 0.5 && h.popout_kind != PopoutKind::None) || h.dash_open;
                if hover_panel_open {
                    if let Some(pt) = *cursor_pt {
                        let lx = (pt.x - h.desc.rect.left) as f32;
                        let ly = (pt.y - h.desc.rect.top) as f32;
                        let pad = 12.0 * h.desc.scale();
                        let in_panel = h.panel_input_target.map(|r| {
                            lx >= r.x - pad && lx <= r.right() + pad && ly >= r.y - pad && ly <= r.bottom() + pad
                        }).unwrap_or(false);
                        let in_trigger = if h.dash_open {
                            // Top trigger strip along the dashboard's horizontal span (plus 1.2s grace
                            // when opened via clock/logo click so user can move cursor up to dashboard)
                            let grace = h.dash_grace_until.is_some_and(|until| now < until);
                            grace
                                || h.panel_input_target.map(|r| {
                                    lx >= r.x - pad && lx <= r.right() + pad && ly >= 0.0 && ly <= h.border_t_px + pad
                                }).unwrap_or(false)
                        } else {
                            // Left bar within the open popout's vertical span OR hovering its own bar module
                            let on_matching_bar_mod = h.pointer_in_bar
                                && h.hovered_bar_idx
                                    .and_then(|idx| h.bar_hits.get(idx))
                                    .map(|hr| match hr.action {
                                        BarHitAction::ActiveWindow => h.popout_kind == PopoutKind::ActiveWindow,
                                        BarHitAction::TrayOverflow => h.popout_kind == PopoutKind::TrayOverflow,
                                        BarHitAction::Status(k) => k == h.popout_kind,
                                        _ => false,
                                    })
                                    .unwrap_or(false);
                            on_matching_bar_mod
                                || (lx >= 0.0
                                    && lx <= h.bar_w_px + pad
                                    && h.panel_input_target
                                        .map(|r| ly >= r.y - pad && ly <= r.bottom() + pad)
                                        .unwrap_or(false))
                        };
                        if in_panel || in_trigger {
                            h.hover_close_at = None;
                        } else {
                            h.pointer_in_panel = false;
                            if h.hover_close_at.is_none() {
                                h.hover_close_at = Some(now + close_delay);
                            }
                        }
                    }
                }
                if let Some(dl) = h.hover_close_at {
                    if !hover_panel_open {
                        h.hover_close_at = None;
                    } else if now >= dl {
                        close_hover = true;
                        h.hover_close_at = None;
                    }
                }
                if let Some(dl) = h.osd_close_at {
                    if now >= dl {
                        close_right = true;
                        h.osd_close_at = None;
                    }
                }
                if let Some(dl) = h.toast_close_at {
                    if now >= dl {
                        close_right = true;
                        h.toast_close_at = None;
                    }
                }
                if h.dash_open && !h.is_fullscreen && matches!(h.dashboard.tab(), 0 | 2) && now.duration_since(self.last_gauge_sample) >= Duration::from_secs(1) {
                    need_gauge_refresh = true;
                    need_network |= h.dashboard.tab() == 2;
                }
            }
            if close_hover {
                self.close_all_panels(i);
            } else if close_right {
                if let Some(h) = self.hosts.get_mut(i) {
                    h.right_anim.set_target(0.0, 0.22, AnimCurve::Standard);
                    h.clip_dirty = true;
                }
            }
        }
        if need_gauge_refresh {
            self.last_gauge_sample = now;
            let _ = self.gauge_request.try_send((false, need_network));
        }
    }

    fn render_dirty(&mut self, dt: f32) -> Result<bool> {
        self.read_spectrum();
        let snap = RenderSnapshot {
            palette: &self.palette,
            wall_luminance: self.wall_luminance,
            config: &self.config,
            motionwm: &self.motionwm,
            audio: &self.audio,
            media: &self.media,
            network: &self.network,
            bluetooth: &self.bluetooth,
            battery: &self.battery,
            lock_keys: &self.lock_keys,
            weather: &self.weather,
            gauges: &self.gauges,
            notifications: &self.notifications,
            tray_icons: &self.tray_icons,
            active_icon: self.motionwm.focused_window.as_ref()
                .and_then(|w| self.window_icons.iter().find(|i| i.matches(w)))
                .map(|i| &i.bgra),
            active_preview: self.active_preview.as_ref(),
            brightness_pct: self.brightness_pct,
            wifi_radio: self.wifi_radio,
            keep_awake: self.keep_awake,
            startup_enabled: self.startup_enabled,
            wifi: &self.wifi_networks,
            bluetooth_devices: &self.bluetooth_devices,
            // Never the lyrics of the track before this one.
            lyrics: self.lyrics.as_ref()
                .filter(|(key, _)| {
                    self.config.media.lyrics
                        && self.media.active
                        && key.title == self.media.title
                        && key.artist == self.media.artist
                })
                .and_then(|(_, lyrics)| lyrics.as_ref()),
            spectrum: &self.spectrum_bands,
        };

        let any_animating = Self::render_hosts(&mut self.hosts, &self.gfx, &self.fonts, &snap, dt)?;
        // After rendering, which is what notices a dashboard has closed.
        self.sync_spectrum();
        if self.active_preview.is_some() && !self.hosts.iter().any(|h| h.popout_kind == PopoutKind::ActiveWindow) {
            self.active_preview = None;
        }
        Ok(any_animating)
    }

    fn render_hosts(
        hosts: &mut [MonitorHost], gfx: &GraphicsEngine, fonts: &FontEngine,
        snap: &RenderSnapshot<'_>, dt: f32,
    ) -> Result<bool> {
        let mut any_animating = false;
        let mut needs_commit = false;
        for h in hosts.iter_mut() {
            needs_commit |= h.visibility_dirty || h.pending_input_reveal;
            if h.is_fullscreen {
                continue;
            }
            let mut bar_motion = h.bar_dirty;
            let mut tray_motion = false;
            let mut opacity_changed = false;
            let mut update_left = 0;
            if dt > 0.0 {
                for channel in &mut h.bar_feedback {
                    bar_motion |= channel.step(dt);
                }
                if h.dash_anim.step(dt) {
                    h.clip_dirty = true;
                }
                let playback_changed = h.playback.step(dt) && h.dash_open;
                h.panel_dirty |= h.dashboard.step(dt);
                h.panel_dirty |= h.switch_anim.step(dt);
                if let Some((index, _)) = h.dashboard.switch_flip {
                    h.dashboard.switch_flip = (h.dash_open && h.switch_anim.active)
                        .then_some((index, h.switch_anim.value));
                }
                if h.hover_fade.step(dt) {
                    tray_motion = h.popout_kind == PopoutKind::TrayOverflow;
                    h.panel_dirty |= !tray_motion;
                }
                if step_all([
                    &mut h.popout_anim, &mut h.popout_y_anim,
                    &mut h.popout_w_anim, &mut h.popout_h_anim,
                ], dt) {
                    h.clip_dirty = true;
                }
                opacity_changed = h.popout_content.step(dt);
                if h.right_anim.step(dt) {
                    h.clip_dirty = true;
                }
                // Reveal an already-painted panel. Start its live content as
                // it reaches the screen, keeping the fast part of the entrance
                // and tab slides free of repeated surface uploads.
                let moving_page = h.dash_open && (h.dash_anim.value < 0.98 || h.dashboard.active());
                let gauges_changed = !moving_page
                    && step_all([&mut h.cpu_anim, &mut h.ram_anim, &mut h.disk_anim], dt)
                    && h.dash_open && matches!(h.dashboard.tab(), 0 | 2);
                let playing = h.dash_open && !moving_page && h.dashboard.tab() <= 1 && snap.media.playing;
                if playing {
                    h.viz_phase += dt;
                    if h.dashboard.tab() == 1 && snap.spectrum.is_empty() {
                        let peak = sample_output_peak();
                        let tau = if peak > h.audio_peak { 0.032 } else { 0.16 };
                        h.audio_peak += (peak - h.audio_peak) * (1.0 - (-dt / tau).exp());
                    }
                }
                if gauges_changed || playback_changed || playing {
                    if !h.panel_dirty {
                        update_left = h.dashboard.overview_update_left(gauges_changed);
                    }
                    h.panel_dirty = true;
                } else if h.companion_wait_ms() == 0 {
                    h.panel_dirty = true;
                }
            }

            if !h.dash_anim.active && h.dash_anim.value < 0.01 {
                h.dash_open = false;
            }
            if !h.popout_anim.active && h.popout_anim.value < 0.01 {
                h.popout_kind = PopoutKind::None;
                h.hovered_tray_idx = None;
            }
            if !h.right_anim.active && h.right_anim.value < 0.01 {
                h.right_mode = RightPanelMode::None;
                h.osd_close_at = None;
                h.toast_close_at = None;
                h.active_toast = None;
            }

            needs_commit |= bar_motion || h.clip_dirty || h.panel_dirty || opacity_changed || tray_motion;
            if h.bar_dirty {
                let (_, _, compact, mods) =
                    snap.config.resolved_monitor(&h.desc.device_name, h.desc.is_portrait());
                h.tree.ensure_bar_size(h.bar_w_px as i32, h.desc.height())?;
                let dev_name = &h.desc.device_name;
                let bar_w = h.bar_w_px;
                let mon_h = h.desc.height() as f32;
                let scale = h.desc.scale();
                // DWM owns the workspace animation and can run it while the
                // UI thread sleeps. Sample its previous trajectory only when
                // we need a new layout or a mid-flight retarget.
                let now = Instant::now();
                h.ws_trail.step(now.duration_since(h.ws_sample).as_secs_f32());
                h.ws_sample = now;
                let prev_hits = h.bar_hits.len();
                let ws_trail = &mut h.ws_trail;
                let bar_hits = &mut h.bar_hits;
                let cache = &h.render_cache;
                h.tree.draw_bar_with(fonts, |dc, off, layers| {
                    draw_bar(
                        dc, off, fonts, cache, snap, dev_name, bar_w, mon_h, scale, compact, mods,
                        ws_trail, Some(layers), bar_hits,
                    )
                })?;
                if h.bar_hits.len() != prev_hits {
                    h.hovered_bar_idx = None;
                    h.bar_feedback.clear();
                }
                h.bar_dirty = false;
            }

            if bar_motion {
                h.tree.move_bar(gfx, &h.ws_trail, &h.bar_feedback)?;
            }

            if h.clip_dirty || h.panel_dirty || opacity_changed || tray_motion {
                let content = PopoutContent {
                    tray_icons: snap.tray_icons.len(),
                    preview_aspect: h.preview_aspect,
                    audio_outputs: snap.audio.outputs.len(),
                    wifi_switch: snap.wifi_radio.is_some(),
                    wifi_rows: wifi_rows(snap.wifi, snap.wifi_radio),
                    bluetooth_rows: bluetooth_rows(snap.bluetooth_devices, snap.bluetooth.powered),
                };
                let (spec, panel_rect, final_target_rect, target_sz, anim_opacity, slide_prog, slot, from_right, from_top) =
                    h.compute_frame_spec(snap.config, content);
                if h.clip_dirty {
                    h.tree.update_clip(gfx, &spec)?;
                    h.clip_dirty = false;
                }
                let target_changed = h.panel_target_size != target_sz;
                if h.panel_rect != panel_rect || target_changed || opacity_changed {
                    h.panel_rect = panel_rect;
                    h.panel_target_size = target_sz;
                    h.tree.set_panel_bounds(panel_rect, target_sz, anim_opacity, slide_prog, from_right, from_top)?;
                    if target_changed {
                        update_left = 0;
                        h.panel_dirty = true;
                    }
                }
                // Position the Win32 input catcher ONCE at final target rect (never 60x/s SetWindowPos!)
                if h.panel_input_target != final_target_rect {
                    h.panel_input_target = final_target_rect;
                    h.sync_panel_input_hwnd(final_target_rect);
                }
                if h.panel_dirty {
                    if let Some((tw, th)) = target_sz {
                        if tw > 16.0 && th > 16.0 && slot != ActivePanelSlot::None {
                            let scale = h.desc.scale();
                            let right_mode = h.right_mode;
                            let pop_kind = h.popout_kind;
                            let hov_tray = h.hovered_tray_idx;
                            let hov_panel = h.hovered_panel_idx;
                            let hover = if slot == ActivePanelSlot::Popout && pop_kind == PopoutKind::TrayOverflow {
                                render::draw::Hover::default()
                            } else {
                                render::draw::Hover {index: hov_panel, strength: h.hover_fade.value}
                            };
                            let cal_off = h.cal_month_offset;
                            let viz = h.viz_phase;
                            let peak = h.audio_peak;
                            let s_cpu = h.cpu_anim.value;
                            let s_ram = h.ram_anim.value;
                            let s_disk = h.disk_anim.value;
                            let toast_ref = h.active_toast.as_ref();
                            let switch = h.switch_anim.value;
                            let panel_hits = &mut h.panel_hits;
                            panel_hits.clear();
                            if slot == ActivePanelSlot::Dashboard && h.dashboard.active() {
                                h.tree.slide_dashboard(gfx, &h.dashboard, snap.palette.primary, panel_hits, |dc, off, page, hits| {
                                    draw_dashboard_panel(dc, off, 0, fonts, snap, page, &h.render_cache, &h.playback,
                                        cal_off, viz, peak, s_cpu, s_ram, s_disk, None, hits)
                                })?;
                            } else {
                                h.tree.draw_panel_from((tw, th), update_left, |dc, off, left| match slot {
                                    ActivePanelSlot::Dashboard => draw_dashboard_panel(
                                        dc, off, left, fonts, snap, &h.dashboard, &h.render_cache, &h.playback,
                                        cal_off, viz, peak, s_cpu, s_ram, s_disk, hov_panel, panel_hits,
                                    ),
                                    ActivePanelSlot::Right => match right_mode {
                                        RightPanelMode::Osd(k) => draw_osd_panel(dc, off, fonts, snap, k, tw, th, scale),
                                        RightPanelMode::Session => draw_session_panel(dc, off, fonts, snap, tw, th, scale, switch, hover, panel_hits),
                                        RightPanelMode::Notifications => draw_notifications_panel(dc, off, fonts, snap, None, &h.expanded_apps, h.first_notification, tw, th, scale, hover, panel_hits),
                                        RightPanelMode::Toast => draw_notifications_panel(dc, off, fonts, snap, toast_ref, &[], 0, tw, th, scale, hover, panel_hits),
                                        RightPanelMode::None => Ok(()),
                                    },
                                    ActivePanelSlot::Popout => draw_popout_panel(
                                        dc, off, fonts, &h.render_cache, snap, pop_kind, tw, th,
                                        tw / render::draw::popout_size(pop_kind, content).0,
                                        hov_tray, switch, hover, panel_hits,
                                    ),
                                    ActivePanelSlot::None => Ok(()),
                                })?;
                            }
                            h.panel_dirty = false;
                        }
                    } else {
                        h.panel_hits.clear();
                        h.panel_dirty = false;
                    }
                }
                let tray_tile = if slot == ActivePanelSlot::Popout && h.popout_kind == PopoutKind::TrayOverflow {
                    h.hovered_panel_idx.and_then(|i| h.panel_hits.get(i)).map(|hit| hit.rect)
                } else {
                    None
                };
                h.tree.highlight_tray(gfx, tray_tile, snap.palette.primary, h.hover_fade.value)?;
            }

            if h.is_animating(snap.media.playing) {
                any_animating = true;
            }
        }
        if needs_commit {
            gfx.commit()?;
            for h in hosts {
                h.visibility_dirty = false;
                if h.pending_input_reveal && !h.is_fullscreen {
                    h.pending_input_reveal = false;
                    set_monitor_input_hidden(h.mon_idx, false);
                    show_input_hwnd(h.bar_input_hwnd, None);
                    show_input_hwnd(h.top_trigger_hwnd, None);
                    if h.panel_input_target.is_some() {
                        h.sync_panel_input_hwnd(h.panel_input_target);
                    }
                }
            }
        }
        Ok(any_animating)
    }

    fn next_wait_ms(&self, now: Instant) -> u32 {
        let mut wait = ms_until_next_clock_tick(self.config.bar.clock_show_seconds);
        let deadlines = [
            self.appbar_check, self.fullscreen_recheck_at, self.device_recovery_retry_at,
            self.input_reveal_retry_at, self.gpu_trim_at, self.save_at, self.screenshot_at,
        ];
        for deadline in deadlines.into_iter().flatten()
        {
            wait = wait.min((deadline.saturating_duration_since(now).as_millis() as u32).max(1));
        }
        if self.device_recovery_retry_at.is_some() {
            return wait;
        }
        for h in &self.hosts {
            if h.is_animating(self.media.playing) {
                return 0;
            }
            for dl in [h.hover_close_at, h.osd_close_at, h.toast_close_at].into_iter().flatten() {
                let rem = dl.saturating_duration_since(now).as_millis() as u32;
                wait = wait.min(rem.max(1));
            }
            if h.dash_open {
                wait = wait.min(120).min(h.companion_wait_ms());
                if h.is_live_media_only(self.media.playing) {
                    wait = wait.min(MEDIA_FRAME_INTERVAL.as_millis() as u32);
                }
            } else if h.popout_anim.to > 0.5 && h.popout_kind != PopoutKind::None {
                wait = wait.min(120);
            }
        }
        wait
    }

    fn drain_all_queues(&mut self, events: &mut Vec<ShellEvent>) {
        // Pump Win32 messages
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Drain UI WndProc messages
        let ui_msgs: Vec<QueuedUiMsg> = UI_QUEUE.with(|q| q.borrow_mut().drain(..).collect());
        // One probe covers the whole batch, including every HWND's display broadcast.
        if ui_msgs.iter().any(|m| matches!(m.msg, UiMsg::DisplayChanged)) {
            self.handle_ui_msg(UiMsg::DisplayChanged);
        } else if ui_msgs.iter().any(|m| matches!(m.msg, UiMsg::FullscreenProbe)) {
            self.handle_ui_msg(UiMsg::FullscreenProbe);
        }
        let generation = UI_TOPOLOGY_GENERATION.load(Ordering::Acquire);
        for queued in ui_msgs {
            if matches!(queued.msg, UiMsg::DisplayChanged | UiMsg::FullscreenProbe) {
                continue;
            }
            if queued.generation < generation && queued.msg.is_host_input() {
                continue;
            }
            self.handle_ui_msg(queued.msg);
        }
        // Drain background service events
        events.clear();
        self.bus.drain(events);
        for ev in events.drain(..) {
            self.handle_shell_event(ev);
        }
    }

    fn run_forever(mut self) -> Result<()> {
        let mut events = Vec::with_capacity(64);
        let mut last_tick = Instant::now();
        let mut was_animating = false;
        let mut last_minute = current_clock_key(self.config.bar.clock_show_seconds);

        while !SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
            self.drain_all_queues(&mut events);
            let now = Instant::now();
            self.check_timers(now);

            let ck = current_clock_key(self.config.bar.clock_show_seconds);
            if ck != last_minute {
                last_minute = ck;
                self.handle_shell_event(ShellEvent::ClockTick);
            }

            let raw_dt = now.duration_since(last_tick).as_secs_f32();
            last_tick = now;
            // When waking from idle into a brand-new animation, step one exact display refresh
            // interval (supports 60Hz, 120Hz, 144Hz, 240Hz automatically!) for zero frame-0 lag.
            let dt = if !was_animating && self.hosts.iter().any(|h| h.is_animating(self.media.playing)) {
                get_refresh_interval_s()
            } else {
                raw_dt.clamp(0.001, 0.05)
            };

            let mut animating = false;
            if self.device_recovery_retry_at.is_none() {
                match self.render_dirty(dt) {
                    Ok(a) => {
                        self.input_reveal_retry_at = None;
                        self.input_reveal_failures = 0;
                        animating = a;
                    }
                    Err(e) if is_device_lost_err(&e) || self.gfx.is_device_lost() => {
                        self.input_reveal_retry_at = None;
                        self.input_reveal_failures = 0;
                        self.device_recovery_retry_at = Some(now);
                    }
                    Err(err) => {
                        if self.hosts.iter().any(|h| h.pending_input_reveal && !h.is_fullscreen) {
                            self.input_reveal_failures = self.input_reveal_failures.saturating_add(1);
                            if self.input_reveal_failures >= 3 {
                                self.input_reveal_failures = 0;
                                self.input_reveal_retry_at = None;
                                self.retry_device_recovery(err);
                            } else {
                                self.input_reveal_retry_at = Some(now + INPUT_REVEAL_RETRY_DELAY);
                            }
                        }
                        animating = self.hosts.iter().any(|h| h.is_animating(self.media.playing));
                    }
                }
            }
            if self.device_recovery_retry_at.is_some_and(|deadline| now >= deadline) {
                self.device_recovery_retry_at = None;
                if let Err(err) = self.recover_graphics_device() {
                    self.retry_device_recovery(err);
                }
            }

            // Dispatch any messages that arrived while submitting the batch.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                continue;
            }

            if animating {
                // First paint may allocate the dashboard surface and upload art.
                // Start the elapsed-time clock once that frame is submitted so
                // the next frame doesn't jump ahead by the setup time.
                if !was_animating {
                    last_tick = Instant::now();
                }
                // Locked to monitor VSync ONLY while an animation or spring is active!
                wait_for_frame();
                was_animating = true;
                self.gpu_trim_at = None;
            } else {
                if was_animating {
                    self.gpu_trim_at = self.hosts.iter().all(MonitorHost::panels_closed).then(|| Instant::now() + GPU_TRIM_DELAY);
                }
                was_animating = false;
                // The commit pump above can dispatch new pointer messages. They
                // are already in our queue, so a kernel wait would miss them.
                if UI_QUEUE.with(|q| !q.borrow().is_empty()) {
                    continue;
                }
                // Deep zero-CPU kernel sleep until next OS event, timer, or minute boundary!
                let wait_ms = self.next_wait_ms(Instant::now());
                let handles = [self.bus.wake_handle()];
                unsafe {
                    let _ = MsgWaitForMultipleObjectsEx(
                        Some(&handles),
                        wait_ms,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                }
                if !self.hosts.iter().any(|h| h.is_live_media_only(self.media.playing)) {
                    last_tick = Instant::now();
                }
            }
        }

        // A change made moments before quitting.
        self.save_settings();
        self.destroy_hosts();
        Ok(())
    }

    // ========================================================================
    // Objective Acceptance Gate Verification Runner (`--verify <out_dir>`)
    // Runs on the real stripped LTO release binary with live services!
    // ========================================================================

    fn run_verification_suite(mut self, out_dir: PathBuf, idle_secs: u64, cycles: u32) -> Result<()> {
        std::fs::create_dir_all(&out_dir).ok();
        let mut events = Vec::with_capacity(64);
        let mut report = String::new();
        let mut log = |line: String| {
            report.push_str(&line);
            report.push('\n');
        };

        log("=== CAELESTIA-WIN OBJECTIVE VERIFICATION SUITE ===".into());

        // Let services settle for 2.5s (MotionWM WS, Tray proxy, SMTC, WinRT Notifs, Core Audio, Weather)
        let settle_end = Instant::now() + Duration::from_millis(2500);
        let mut last_render_err: Option<String> = None;
        while Instant::now() < settle_end {
            self.drain_all_queues(&mut events);
            self.check_timers(Instant::now());
            if let Err(e) = self.render_dirty(1.0 / 60.0) {
                last_render_err = Some(format!("{:?}", e));
            }
            let _ = unsafe { DwmFlush() };
        }
        let (cd_cnt, map_cnt) = crate::services::tray::tray_debug_counts();
        log(format!(
            "SERVICES: motionwm_connected={} monitors={} tray_icons={} (copydata={} map={}) notifs={} media_active={} weather_loaded={} render_err={:?}",
            self.motionwm.connected,
            self.hosts.len(),
            self.tray_icons.len(),
            cd_cnt,
            map_cnt,
            self.notifications.len(),
            self.media.active,
            self.weather.loaded,
            last_render_err
        ));
        for m in enumerate_monitors() {
            log(format!(
                "ACTIVE_WORKAREA: dev={} mon=({},{},{},{}) work=({},{},{},{})",
                m.device_name, m.rect.left, m.rect.top, m.rect.right, m.rect.bottom,
                m.work.left, m.work.top, m.work.right, m.work.bottom
            ));
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let vis = unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h.visual_hwnd).as_bool() };
            let mut wr = RECT::default();
            let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(h.visual_hwnd, &mut wr) };
            let mut cloaked: u32 = 0;
            let _ = unsafe {
                windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                    h.visual_hwnd,
                    windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut _,
                    4,
                )
            };
            let cx = (h.desc.rect.left + h.desc.rect.right) / 2;
            let cy = (h.desc.rect.top + h.desc.rect.bottom) / 2;
            let hit_hwnd = unsafe { WindowFromPoint(POINT { x: cx, y: cy }) };
            let click_through_ok = hit_hwnd != h.visual_hwnd
                && hit_hwnd != h.bar_input_hwnd
                && hit_hwnd != h.panel_input_hwnd;
            log(format!(
                "HOST[{}]: dev={} hwnd={:?} visible={} cloaked={} click_through={} (center_hit={:?}) rect=({},{},{},{}) is_fs={} root_vis={:?} surface=#{:06X}",
                i,
                h.desc.device_name,
                h.visual_hwnd,
                vis,
                cloaked,
                click_through_ok,
                hit_hwnd,
                wr.left, wr.top, wr.right, wr.bottom,
                h.is_fullscreen,
                h.tree.root.IsVisible().ok(),
                self.palette.surface.to_argb() & 0xFFFFFF
            ));
        }

        // 1. Settle all animations completely, then measure BASELINE & IDLE resources FIRST!
        for _ in 0..45 {
            self.drain_all_queues(&mut events);
            let _ = self.render_dirty(1.0 / 30.0);
        }
        let _ = unsafe { DwmFlush() };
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
            if nwm == 0 {
                anim_wakes += 1;
            }
            let rem = idle_end.saturating_duration_since(Instant::now()).as_millis() as u32;
            let wait_ms = rem.min(nwm).max(1);
            let handles = [self.bus.wake_handle()];
            let res = unsafe {
                MsgWaitForMultipleObjectsEx(Some(&handles), wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            match res.0 {
                0 => ev_wakes += 1,
                1 => msg_wakes += 1,
                _ => to_wakes += 1,
            }
        }
        let idle_wall_ms = idle_start.elapsed().as_secs_f64() * 1000.0;
        let (cpu_after, io_after) = sample_cpu_and_io();
        let (idle_ram, idle_gdi, idle_user) = sample_proc_resources();
        let idle_cpu_pct = ((cpu_after - cpu_before) / idle_wall_ms.max(1.0)) * 100.0;
        let disk_writes = io_after.WriteTransferCount.saturating_sub(io_before.WriteTransferCount);
        log(format!(
            "IDLE_RESOURCES ({}s, wakes={} [ev={} msg={} to={} anim={}]): cpu={:.4}% private_ram={:.2}MB disk_write_bytes={} gdi={} user={}",
            idle_secs, idle_wakes, ev_wakes, msg_wakes, to_wakes, anim_wakes, idle_cpu_pct, idle_ram, disk_writes, idle_gdi, idle_user
        ));

        // 2. Endurance Leak Proof: N automated popout/dashboard/session open-close cycles!
        // Warm up the high-water panel surface (Dashboard width x Session height) once before ram_before.
        self.open_dashboard(0);
        let _ = self.render_dirty(0.5);
        self.open_right_panel(0, RightPanelMode::Session);
        let _ = self.render_dirty(0.5);
        self.close_all_panels(0);
        let _ = self.render_dirty(0.5);
        self.drain_all_queues(&mut events);
        let _ = unsafe { DwmFlush() };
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
            if c % 5 == 0 {
                let _ = unsafe { DwmFlush() };
            }
        }
        for _ in 0..20 {
            self.drain_all_queues(&mut events);
            let _ = self.render_dirty(0.05);
            let _ = unsafe { DwmFlush() };
        }
        self.gfx.trim_gpu();
        let (ram_after, gdi_after, user_after) = sample_proc_resources();
        log(format!(
            "ENDURANCE ({} cycles): ram_before={:.2}MB ram_after={:.2}MB (delta={:+.2}MB) | gdi={}->{} user={}->{}",
            cycles,
            ram_before,
            ram_after,
            ram_after - ram_before,
            gdi_before,
            gdi_after,
            user_before,
            user_after
        ));

        // 3. Frame Pacing & Visual Parity Screenshots on BOTH DISPLAY1 (175%) and DISPLAY2 (125%)
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);
        capture_monitors(&self.hosts, &out_dir, "idle");

        // Workspace trail animation pacing proof
        if let Some(h) = self.hosts.first_mut() {
            h.ws_trail.set_bounds(0.0, 42.0, true);
            h.ws_trail.set_bounds(126.0, 168.0, true);
            h.bar_dirty = true;
        }
        let (ws_work_p99, ws_vsync_p50, ws_dropped, refresh_ms) = self.animate_and_measure_frames(35, &mut events);

        self.open_dashboard(0);
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(0);
            h.dashboard.step(1.);
            h.clip_dirty = true;
            h.panel_dirty = true;
        }
        let (dash_work_p99, dash_vsync_p50, dash_dropped, _) = self.animate_and_measure_frames(45, &mut events);
        capture_monitors(&self.hosts, &out_dir, "dashboard");
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(1);
            h.panel_dirty = true;
        }
        let _ = self.animate_and_measure_frames(25, &mut events);
        capture_monitors(&self.hosts, &out_dir, "dash_media");
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(2);
            h.panel_dirty = true;
        }
        // Sample 2 live network points so the Network Sparkline renders live in verify!
        let _ = self.animate_and_measure_frames(18, &mut events);
        let g2 = sample_sys_gauges();
        self.handle_shell_event(ShellEvent::SysGaugesUpdated(g2));
        let _ = self.animate_and_measure_frames(15, &mut events);
        capture_monitors(&self.hosts, &out_dir, "dash_perf");
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(3);
            h.panel_dirty = true;
        }
        let _ = self.animate_and_measure_frames(22, &mut events);
        capture_monitors(&self.hosts, &out_dir, "dash_weather");
        if let Some(h) = self.hosts.first_mut() {
            h.dashboard.select(0);
            h.dashboard.step(1.);
            h.clip_dirty = true;
        }
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_popout(0, PopoutKind::Audio, 950.0);
        let (pop_work_p99, pop_vsync_p50, pop_dropped, _) = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_audio");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        // Verify ActiveWindow mid-slide AND full-open (zero text squishing!)
        self.open_popout(0, PopoutKind::ActiveWindow, 620.0);
        let _ = self.animate_and_measure_frames(5, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_active_mid");
        let _ = self.animate_and_measure_frames(25, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_active_full");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        // Verify TrayOverflow shows ALL captured tray icons + hover tooltip highlight
        self.open_popout(0, PopoutKind::TrayOverflow, 1250.0);
        if let Some(h) = self.hosts.first_mut() {
            h.hovered_tray_idx = Some(0);
            h.panel_dirty = true;
        }
        let _ = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "popout_tray");
        let tray_hit_count = self.hosts.first().map(|h| h.panel_hits.len()).unwrap_or(0);
        log(format!("TRAY_OVERFLOW_VERIFY: captured_icons={} rendered_hit_tiles={}", self.tray_icons.len(), tray_hit_count));
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_right_panel(0, RightPanelMode::Session);
        let _ = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "session");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        self.open_right_panel(0, RightPanelMode::Notifications);
        let _ = self.animate_and_measure_frames(30, &mut events);
        capture_monitors(&self.hosts, &out_dir, "notifications");
        self.close_all_panels(0);
        let _ = self.animate_and_measure_frames(20, &mut events);

        log(format!(
            "FRAME_PACING (refresh={:.2}ms): ws_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={}) | dash_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={}) | pop_work_p99={:.2}ms (vsync_p50={:.2}ms, dropped={})",
            refresh_ms, ws_work_p99, ws_vsync_p50, ws_dropped, dash_work_p99, dash_vsync_p50, dash_dropped, pop_work_p99, pop_vsync_p50, pop_dropped
        ));

        // 4. Fullscreen toggle check
        let monitor_device = self.hosts.first().map(|h| h.desc.device_name.clone()).unwrap_or_default();
        self.handle_shell_event(ShellEvent::FullscreenChanged {
            monitor_device: monitor_device.clone(),
            is_fullscreen: true,
        });
        let expected_hidden = self.config.interaction.hide_on_fullscreen;
        let fs_hidden = self.hosts.first().is_some_and(|h| h.is_fullscreen == expected_hidden);
        let visual_hidden = self.hosts.first().is_some_and(|h| unsafe {
            !IsWindowVisible(h.visual_hwnd).as_bool() == expected_hidden
        });
        self.handle_shell_event(ShellEvent::FullscreenChanged { monitor_device, is_fullscreen: false });
        let fs_restored = self.hosts.first().is_some_and(|h| !h.is_fullscreen);
        let visual_restored = self.hosts.first().is_some_and(|h| unsafe {
            IsWindowVisible(h.visual_hwnd).as_bool()
        });
        log(format!("FULLSCREEN_TOGGLE: expected_hidden={expected_hidden} hidden={fs_hidden} restored={fs_restored} visual_hidden={visual_hidden} visual_restored={visual_restored}"));

        // Write verification report to out_dir (outside git repo)
        let report_path = out_dir.join("verify_report.txt");
        let _ = std::fs::write(&report_path, &report);

        self.destroy_hosts();
        if !(fs_hidden && fs_restored && visual_hidden && visual_restored) {
            return Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL,
                "Fullscreen toggle did not match the configured visibility and restore the visual window"));
        }
        Ok(())
    }

    fn animate_and_measure_frames(&mut self, frames: usize, events: &mut Vec<ShellEvent>) -> (f64, f64, u64, f64) {
        let dwm_before = get_dwm_timing();
        let mut work_ms = Vec::with_capacity(frames);
        let mut vsync_ms = Vec::with_capacity(frames);
        for _ in 0..frames {
            let t0 = Instant::now();
            // Pump Win32 + OS events without letting stray mouse hover/clicks hijack automated verify shots
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            UI_QUEUE.with(|q| q.borrow_mut().clear());
            events.clear();
            self.bus.drain(events);
            for ev in events.drain(..) {
                self.handle_shell_event(ev);
            }
            let _ = self.render_dirty(1.0 / 60.0);
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            work_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            let _ = unsafe { DwmFlush() };
            vsync_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let dwm_after = get_dwm_timing();
        work_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        vsync_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let work_p99 = work_ms[(work_ms.len() * 99) / 100];
        let vsync_p50 = vsync_ms[vsync_ms.len() / 2];
        let (dropped, refresh_ms) = match (dwm_before, dwm_after) {
            (Some(b), Some(a)) => {
                let d = a.cFramesDropped.saturating_sub(b.cFramesDropped);
                let r = if a.rateRefresh.uiNumerator > 0 {
                    1000.0 * a.rateRefresh.uiDenominator as f64 / a.rateRefresh.uiNumerator as f64
                } else {
                    16.67
                };
                (d, r)
            }
            _ => (0, 16.67),
        };
        (work_p99, vsync_p50, dropped, refresh_ms)
    }
}

// ============================================================================
// Helpers: Clock, DWM Timing, Process Resources, Screenshots
// ============================================================================

fn current_clock_key(show_seconds: bool) -> u32 {
    let st = unsafe { GetLocalTime() };
    if show_seconds {
        (st.wHour as u32) * 3600 + (st.wMinute as u32) * 60 + st.wSecond as u32
    } else {
        (st.wHour as u32) * 60 + st.wMinute as u32
    }
}

fn ms_until_next_clock_tick(show_seconds: bool) -> u32 {
    let st = unsafe { GetLocalTime() };
    if show_seconds {
        (1000u32.saturating_sub(st.wMilliseconds as u32)).max(16)
    } else {
        let secs_rem = 60u32.saturating_sub(st.wSecond as u32);
        let ms = secs_rem * 1000;
        ms.saturating_sub(st.wMilliseconds as u32).max(50)
    }
}

fn spawn_wallpaper_palette_resolve(app_cfg: AppearanceConfig, pal_tx: EventSender, generation: u64) {
    std::thread::Builder::new()
        .name("wallpaper-palette".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            let (pal, lum) = resolve_palette(&app_cfg);
            pal_tx.send_blocking(ShellEvent::PaletteUpdated { generation, palette: pal, wall_luminance: lum });
        })
        .ok();
}

// Windows 11 provides a compositor clock independent of a particular swap chain.
fn wait_for_frame() {
    use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
    unsafe {
        if DCompositionWaitForCompositorClock(None, 50) == u32::MAX {
            std::thread::sleep(Duration::from_millis(16));
        }
    }
}

fn get_refresh_interval_s() -> f32 {
    if let Some(info) = get_dwm_timing() {
        if info.rateRefresh.uiNumerator > 0 {
            let s = info.rateRefresh.uiDenominator as f32 / info.rateRefresh.uiNumerator as f32;
            if s >= 0.002 && s <= 0.034 {
                return s;
            }
        }
    }
    1.0 / 60.0
}

fn get_dwm_timing() -> Option<DWM_TIMING_INFO> {
    unsafe {
        let mut info: DWM_TIMING_INFO = zeroed();
        info.cbSize = size_of::<DWM_TIMING_INFO>() as u32;
        if DwmGetCompositionTimingInfo(HWND::default(), &mut info).is_ok() {
            Some(info)
        } else {
            None
        }
    }
}

fn sample_proc_resources() -> (f64, u32, u32) {
    unsafe {
        let proc = GetCurrentProcess();
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let ram_mb = if GetProcessMemoryInfo(
            proc,
            &mut pmc as *mut _ as *mut _,
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
        .is_ok()
        {
            pmc.PrivateUsage as f64 / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let gdi = GetGuiResources(proc, GR_GDIOBJECTS);
        let user = GetGuiResources(proc, GR_USEROBJECTS);
        (ram_mb, gdi, user)
    }
}

fn sample_cpu_and_io() -> (f64, IO_COUNTERS) {
    unsafe {
        let proc = GetCurrentProcess();
        let (mut c, mut e, mut k, mut u) = (zeroed(), zeroed(), zeroed(), zeroed());
        let cpu_ms = if GetProcessTimes(proc, &mut c, &mut e, &mut k, &mut u).is_ok() {
            let kt = ((k.dwHighDateTime as u64) << 32) | (k.dwLowDateTime as u64);
            let ut = ((u.dwHighDateTime as u64) << 32) | (u.dwLowDateTime as u64);
            (kt + ut) as f64 / 10_000.0
        } else {
            0.0
        };
        let mut io: IO_COUNTERS = zeroed();
        let _ = GetProcessIoCounters(proc, &mut io);
        (cpu_ms, io)
    }
}

fn capture_monitors(hosts: &[MonitorHost], out_dir: &PathBuf, tag: &str) {
    for h in hosts {
        let dev = h.desc.device_name.replace("\\\\.\\", "");
        let path = out_dir.join(format!("caelestia_{}_{}.png", tag, dev));
        let _ = capture_rect_png(h.desc.rect, &path);
    }
}

fn capture_rect_png(rc: RECT, path: &PathBuf) -> Result<()> {
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 0 || h <= 0 {
        return Ok(());
    }
    let Some(buf_len) = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_OUTOFMEMORY,
            "capture rectangle size overflow",
        ));
    };
    unsafe {
        let hdc_screen = GetDC(None);
        if hdc_screen.is_invalid() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "GetDC failed",
            ));
        }
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        if hdc_mem.is_invalid() {
            ReleaseDC(None, hdc_screen);
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "CreateCompatibleDC failed",
            ));
        }
        let hbm = CreateCompatibleBitmap(hdc_screen, w, h);
        if hbm.is_invalid() {
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "CreateCompatibleBitmap failed",
            ));
        }
        let old = SelectObject(hdc_mem, hbm.into());
        if old.is_invalid() {
            let _ = DeleteObject(hbm.into());
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(None, hdc_screen);
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "SelectObject failed",
            ));
        }
        let _ = BitBlt(hdc_mem, 0, 0, w, h, Some(hdc_screen), rc.left, rc.top, SRCCOPY);
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;
        let mut pixels = vec![0u8; buf_len];
        // GetDIBits requires the bitmap not be selected into a device context.
        SelectObject(hdc_mem, old);
        GetDIBits(hdc_mem, hbm, 0, h as u32, Some(pixels.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(None, hdc_screen);
        write_png(path, w as u32, h as u32, &pixels);
    }
    Ok(())
}

fn write_png(path: &PathBuf, w: u32, h: u32, bgra: &[u8]) {
    let mut scan = Vec::with_capacity(((w * 3 + 1) * h) as usize);
    for row in 0..h {
        scan.push(0u8);
        let rs = (row * w * 4) as usize;
        for col in 0..w {
            let i = rs + (col * 4) as usize;
            scan.push(bgra[i + 2]);
            scan.push(bgra[i + 1]);
            scan.push(bgra[i]);
        }
    }
    let mut zlib = Vec::with_capacity(scan.len() + 64);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut pos = 0usize;
    while pos < scan.len() {
        let len = (scan.len() - pos).min(65535);
        zlib.push(if pos + len == scan.len() { 0x01 } else { 0x00 });
        let l16 = len as u16;
        zlib.extend_from_slice(&l16.to_le_bytes());
        zlib.extend_from_slice(&(!l16).to_le_bytes());
        zlib.extend_from_slice(&scan[pos..pos + len]);
        pos += len;
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &scan {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = Vec::with_capacity(zlib.len() + 128);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    let _ = std::fs::write(path, &out);
}

fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in tag.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

// ============================================================================
// Entry Point
// ============================================================================

fn main() -> Result<()> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--media-worker")) {
        services::media::run_worker();
        return Ok(());
    }
    let cli_args: Vec<String> = env::args().collect();
    if let Some(result) = services::startup::handle_cli(&cli_args) {
        if let Err(err) = result {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), format!("Error: {err}\n").as_bytes());
            std::process::exit(1);
        }
        return Ok(());
    }
    install_safety_hooks();
    if let Err(err) = run_main() {
        log_fatal_error("main", &err);
        return Err(err);
    }
    Ok(())
}

fn run_main() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let verify_dir = args
        .iter()
        .position(|a| a == "--verify")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let idle_secs = args
        .iter()
        .position(|a| a == "--idle-secs")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(20);
    let cycles = args
        .iter()
        .position(|a| a == "--cycles")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(500);
    let no_appbar = args.iter().any(|a| a == "--no-appbar");

    let _guard = match SingleInstanceGuard::acquire()? {
        Some(g) => g,
        None => return Ok(()),
    };

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }

    let _dq: DispatcherQueueController = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })?
    };

    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None)?.into() };
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(shell_wnd_proc),
        hInstance: hinst,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: w!("CaelestiaShellWnd"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };

    let app = ShellApp::new(hinst, !no_appbar)?;
    set_shutdown_wake_handle(app.bus.wake_handle_ref());

    if let Some(dir) = verify_dir {
        app.run_verification_suite(dir, idle_secs, cycles)
    } else {
        app.run_forever()
    }
}

#[cfg(test)]
mod fullscreen_tests {
    use super::*;

    #[test]
    fn either_source_keeps_the_host_hidden_until_both_clear() {
        let mut sources = FullscreenSources::default();
        assert!(!sources.active(true));
        sources.shell = true;
        assert!(sources.active(true));
        sources.motionwm = true;
        sources.shell = false;
        assert!(sources.active(true));
        sources.shell = true;
        sources.motionwm = false;
        assert!(sources.active(true));
        assert!(!sources.active(false));
        sources.shell = false;
        assert!(!sources.active(true));
    }

    #[test]
    fn native_mode_switch_ignores_work_area_and_handle_changes() {
        let mut desc = MonitorDesc {
            device_name: "primary".into(), hmon: 1, primary: true, dpi: 144,
            rect: RECT { left: 0, top: 0, right: 2880, bottom: 1800 },
            work: RECT::default(),
        };
        let original = [MonitorTopologyKey::from(&desc)];
        desc.work = desc.rect;
        desc.hmon = 2;
        assert!(!topology_changed(&original, &[MonitorTopologyKey::from(&desc)]));
    }

    #[test]
    fn resolution_dpi_primary_device_or_monitor_count_changes_require_rebuild() {
        let key = MonitorTopologyKey {
            device_name: "primary".into(), primary: true, dpi: 144,
            rect: RECT { left: 0, top: 0, right: 2880, bottom: 1800 },
        };
        let current = std::slice::from_ref(&key);
        for next in [
            MonitorTopologyKey { rect: RECT { right: 1920, ..key.rect }, ..key.clone() },
            MonitorTopologyKey { dpi: 96, ..key.clone() },
            MonitorTopologyKey { primary: false, ..key.clone() },
            MonitorTopologyKey { device_name: "secondary".into(), ..key.clone() },
        ] {
            assert!(topology_changed(current, &[next]));
        }
        assert!(topology_changed(current, &[]));
        assert!(topology_changed(&[], current));
    }

    #[test]
    fn deferred_work_rechecks_topology_before_repairing_appbars() {
        assert_eq!(monitor_work(true, true, true), MonitorWork::Wait);
        assert_eq!(monitor_work(true, false, true), MonitorWork::Wait);
        assert_eq!(monitor_work(false, true, true), MonitorWork::Rebuild);
        assert_eq!(monitor_work(false, false, true), MonitorWork::CheckAppbars);
        assert_eq!(monitor_work(false, false, false), MonitorWork::Wait);
    }

    #[test]
    fn shell_exit_debounce_absorbs_transient_flaps_and_mode_switches() {
        let t0 = Instant::now();
        let mut sources = FullscreenSources::default();

        // Instant enter.
        assert_eq!(sources.update_shell(true, false, t0), None);
        assert!(sources.shell);
        assert_eq!(sources.shell_exit_at, None);

        // Transient false arms debounce and keeps fullscreen active.
        let dl1 = sources.update_shell(false, false, t0 + Duration::from_millis(10));
        assert_eq!(dl1, Some(t0 + Duration::from_millis(10) + FULLSCREEN_EXIT_DEBOUNCE));
        assert!(sources.shell);
        assert!(sources.active(true));

        // Bounce back to true cancels pending exit.
        assert_eq!(sources.update_shell(true, false, t0 + Duration::from_millis(100)), None);
        assert!(sources.shell);
        assert_eq!(sources.shell_exit_at, None);

        // Display change refreshes debounce deadline while staying fullscreen.
        let t1 = t0 + Duration::from_millis(200);
        let dl2 = sources.update_shell(false, true, t1);
        assert_eq!(dl2, Some(t1 + FULLSCREEN_EXIT_DEBOUNCE));
        assert!(sources.shell);

        let t2 = t1 + Duration::from_millis(100);
        let dl3 = sources.update_shell(false, true, t2);
        assert_eq!(dl3, Some(t2 + FULLSCREEN_EXIT_DEBOUNCE));
        assert!(sources.shell);

        // Sustained false before deadline still holds fullscreen.
        let t_before = t2 + FULLSCREEN_EXIT_DEBOUNCE - Duration::from_millis(1);
        assert_eq!(sources.update_shell(false, false, t_before), dl3);
        assert!(sources.shell);

        // Disabling hide_on_fullscreen exits immediately even while debouncing.
        assert!(!sources.active(false));

        // Sustained false at/after deadline confirms exit.
        let t_at = t2 + FULLSCREEN_EXIT_DEBOUNCE;
        assert_eq!(sources.update_shell(false, false, t_at), None);
        assert!(!sources.shell);
        assert_eq!(sources.shell_exit_at, None);
        assert!(!sources.active(true));
    }

    #[test]
    fn repeated_non_display_change_probes_do_not_starve_shell_exit_debounce() {
        let t0 = Instant::now();
        let mut sources = FullscreenSources::default();
        assert_eq!(sources.update_shell(true, false, t0), None);
        let initial_dl = sources.update_shell(false, false, t0 + Duration::from_millis(10));
        assert_eq!(initial_dl, Some(t0 + Duration::from_millis(10) + FULLSCREEN_EXIT_DEBOUNCE));

        for offset in [40, 80, 120, 160, 209] {
            let dl = sources.update_shell(false, false, t0 + Duration::from_millis(offset));
            assert_eq!(dl, initial_dl);
            assert!(sources.shell);
        }

        assert_eq!(
            sources.update_shell(false, false, t0 + Duration::from_millis(10) + FULLSCREEN_EXIT_DEBOUNCE),
            None
        );
        assert!(!sources.shell);
        assert_eq!(sources.shell_exit_at, None);
    }

    #[test]
    fn disabling_hide_on_fullscreen_exits_immediately_while_debounce_armed() {
        let t0 = Instant::now();
        let mut sources = FullscreenSources::default();
        assert_eq!(sources.update_shell(true, false, t0), None);
        let dl = sources.update_shell(false, false, t0 + Duration::from_millis(10));
        assert!(dl.is_some());
        assert!(sources.shell_exit_at.is_some());
        assert!(sources.active(true));
        assert!(!sources.active(false));
    }

    #[test]
    fn monitor_input_hidden_mask_tracks_bits_and_ignores_out_of_range() {
        let mask = MonitorHiddenMask::new();
        assert!(!mask.is_hidden(0));
        assert!(!mask.is_hidden(63));
        assert!(!mask.is_hidden(64));
        assert!(!mask.is_hidden(usize::MAX));

        mask.set(0, true);
        mask.set(63, true);
        mask.set(64, true);
        mask.set(usize::MAX, true);
        assert!(mask.is_hidden(0));
        assert!(!mask.is_hidden(1));
        assert!(mask.is_hidden(63));
        assert!(!mask.is_hidden(64));
        assert!(!mask.is_hidden(usize::MAX));

        mask.set(0, false);
        assert!(!mask.is_hidden(0));
        assert!(mask.is_hidden(63));

        mask.clear();
        assert!(!mask.is_hidden(63));
    }

    #[test]
    fn win32_input_hwnd_lockdown_blocks_hittest_activation_and_cursor() {
        use windows::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursor, SendMessageW, HTCLIENT, IDC_WAIT,
        };

        const TEST_MON_IDX: usize = 62;

        struct InputHwndGuard(HWND);
        impl Drop for InputHwndGuard {
            fn drop(&mut self) {
                set_monitor_input_hidden(TEST_MON_IDX, false);
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }

        let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).expect("GetModuleHandleW").into() };
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(shell_wnd_proc),
            hInstance: hinst,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: w!("CaelestiaShellWnd"),
            ..Default::default()
        };
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            let err = unsafe { GetLastError() };
            assert_eq!(
                err, ERROR_CLASS_ALREADY_EXISTS,
                "RegisterClassW(CaelestiaShellWnd) failed: {err:?}"
            );
        }

        let hw = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                w!("CaelestiaShellWnd"),
                w!("CaelestiaBarInputTest"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                48,
                100,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("CreateWindowExW(bar_input_hwnd)")
        };
        let _guard = InputHwndGuard(hw);

        unsafe {
            SetLayeredWindowAttributes(hw, COLORREF(0), 1, LWA_ALPHA)
                .expect("SetLayeredWindowAttributes");
            SetWindowLongPtrW(hw, GWLP_USERDATA, encode_userdata(TEST_MON_IDX, InputRole::BarInput));
        }

        let sentinel = unsafe { LoadCursorW(None, IDC_WAIT).expect("LoadCursorW(IDC_WAIT)") };
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW).expect("LoadCursorW(IDC_ARROW)") };
        assert_ne!(sentinel, arrow);

        // Locked-down (fullscreen hidden) state.
        set_monitor_input_hidden(TEST_MON_IDX, true);
        hide_input_hwnd(hw);
        unsafe {
            assert!(!IsWindowVisible(hw).as_bool(), "hidden input HWND must not be visible");
            assert!(!IsWindowEnabled(hw).as_bool(), "hidden input HWND must not be enabled");

            let ex = GetWindowLongW(hw, GWL_EXSTYLE) as u32;
            assert_ne!(ex & WS_EX_TRANSPARENT.0, 0, "hidden input HWND must keep WS_EX_TRANSPARENT");
            assert_eq!(ex & WS_EX_TOPMOST.0, 0, "hidden input HWND must drop WS_EX_TOPMOST");

            assert_eq!(
                SendMessageW(hw, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))),
                LRESULT(HTTRANSPARENT as isize),
                "hidden input HWND WM_NCHITTEST must return HTTRANSPARENT"
            );
            assert_eq!(
                SendMessageW(hw, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))),
                LRESULT(MA_NOACTIVATEANDEAT as isize),
                "hidden input HWND WM_MOUSEACTIVATE must return MA_NOACTIVATEANDEAT"
            );

            SetCursor(Some(sentinel));
            assert_eq!(
                SendMessageW(hw, WM_SETCURSOR, Some(WPARAM(hw.0 as usize)), Some(LPARAM(1))),
                LRESULT(1),
                "hidden input HWND WM_SETCURSOR must return 1"
            );
            let cur_hidden = GetCursor();
            assert_eq!(cur_hidden, sentinel, "hidden input HWND must preserve sentinel cursor");
            assert_ne!(cur_hidden, arrow, "hidden input HWND must not flash IDC_ARROW");

            assert_ne!(
                WindowFromPoint(POINT { x: 24, y: 50 }),
                hw,
                "hidden input HWND must not be returned by WindowFromPoint"
            );
        }

        // Revealed (normal) state.
        set_monitor_input_hidden(TEST_MON_IDX, false);
        show_input_hwnd(hw, None);
        unsafe {
            assert!(IsWindowVisible(hw).as_bool(), "revealed input HWND must be visible");
            assert!(IsWindowEnabled(hw).as_bool(), "revealed input HWND must be enabled");

            let ex = GetWindowLongW(hw, GWL_EXSTYLE) as u32;
            assert_ne!(ex & WS_EX_TOPMOST.0, 0, "revealed input HWND must restore WS_EX_TOPMOST");
            assert_ne!(
                ex & WS_EX_TRANSPARENT.0,
                0,
                "revealed input HWND must remain WS_EX_TRANSPARENT under #[cfg(test)]"
            );

            assert_eq!(
                SendMessageW(hw, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))),
                LRESULT(HTCLIENT as isize),
                "revealed input HWND WM_NCHITTEST must return HTCLIENT"
            );
            assert_eq!(
                SendMessageW(hw, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))),
                LRESULT(MA_NOACTIVATE as isize),
                "revealed input HWND WM_MOUSEACTIVATE must return MA_NOACTIVATE"
            );

            SetCursor(Some(sentinel));
            assert_eq!(
                SendMessageW(hw, WM_SETCURSOR, Some(WPARAM(hw.0 as usize)), Some(LPARAM(1))),
                LRESULT(1),
                "revealed input HWND WM_SETCURSOR must return 1"
            );
            assert_eq!(GetCursor(), arrow, "revealed input HWND must set IDC_ARROW cursor");
        }
    }

    #[test]
    fn revealed_input_ex_style_clears_transparent_in_prod_and_keeps_it_in_tests() {
        let base = WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_LAYERED.0;
        let locked = base | WS_EX_TRANSPARENT.0;
        assert_eq!(revealed_input_ex_style(locked, false), base);
        assert_eq!(revealed_input_ex_style(locked, true), locked);
    }
}

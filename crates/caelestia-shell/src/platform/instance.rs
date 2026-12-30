use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, SetEvent, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};
use windows::core::{Result, w};

use crate::event_bus::WakeHandle;

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const DETACHED_PROCESS: u32 = 0x0000_0008;

const ONE_SHOT_CONTROL_FLAGS: &[&str] = &[
    "--toggle",
    "--hide",
    "--off",
    "--show",
    "--on",
    "--restart",
    "--exit",
    "--quit",
    "--refresh-tray",
];

pub static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_WAKE_HANDLE: AtomicIsize = AtomicIsize::new(0);
static SHUTDOWN_WAKE_OWNER: Mutex<Option<Arc<WakeHandle>>> = Mutex::new(None);
static CRASH_LOG_LOCK: Mutex<()> = Mutex::new(());
const CRASH_LOG_MAX_BYTES: u64 = 256 * 1024;

fn crash_log_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("caelestia-win").join("crash.log")
}

fn local_timestamp() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

fn append_crash_log(entry: &str) {
    let _guard = CRASH_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = crash_log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let existing = std::fs::metadata(&path).map_or(0, |m| m.len());
    if existing.saturating_add(entry.len() as u64) > CRASH_LOG_MAX_BYTES {
        let _ = std::fs::write(&path, entry);
    } else if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(entry.as_bytes());
    }
}

/// Appends a fatal error entry to `%APPDATA%\caelestia-win\crash.log`.
pub fn log_fatal_error(context: &str, err: &dyn std::fmt::Display) {
    let entry = format!(
        "[{}] pid={} context={} error={}\n",
        local_timestamp(),
        std::process::id(),
        context,
        err
    );
    append_crash_log(&entry);
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Option<Self>> {
        let h = unsafe { CreateMutexW(None, false, w!("Local\\CaelestiaWinShellSingleInstance"))? };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(h);
            }
            return Ok(None);
        }
        Ok(Some(Self { handle: h }))
    }

    pub fn acquire_for_startup(wait_pid: Option<u32>) -> Result<Option<Self>> {
        let Some(pid) = wait_pid else {
            return Self::acquire();
        };
        wait_for_pid_exit(pid, Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match Self::acquire()? {
                Some(guard) => return Ok(Some(guard)),
                None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                None => return Ok(None),
            }
        }
    }
}

pub fn parse_wait_pid(args: &[String]) -> Option<u32> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--wait-pid" {
            return iter.next().and_then(|v| v.parse::<u32>().ok());
        }
        if let Some(raw) = arg.strip_prefix("--wait-pid=") {
            return raw.parse::<u32>().ok();
        }
    }
    None
}

pub fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(handle, timeout_ms);
            let _ = CloseHandle(handle);
        }
    }
}

pub fn filter_restart_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--wait-pid" {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("--wait-pid=") {
            continue;
        }
        if ONE_SHOT_CONTROL_FLAGS.iter().any(|flag| arg == flag) {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

pub fn spawn_restart_self(args: &[String]) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut child_args = filter_restart_args(args);
    child_args.push("--wait-pid".to_string());
    child_args.push(std::process::id().to_string());
    Command::new(exe)
        .args(child_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    Ok(())
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> windows::core::BOOL {
    // The console control callback can run on a system-created thread.  AppBars
    // and their windows must be removed by the thread that owns the windows, so
    // only signal the UI loop here and let its normal teardown do the cleanup.
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let wake = SHUTDOWN_WAKE_HANDLE.load(Ordering::Acquire);
    if wake != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(wake as *mut _));
        }
    }
    true.into()
}

/// Retains the wake event handle so `ctrl_handler` can signal it without racing handle closure.
pub(crate) fn set_shutdown_wake_handle(wake_handle: Arc<WakeHandle>) {
    let raw = wake_handle.raw();
    *SHUTDOWN_WAKE_OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake_handle);
    SHUTDOWN_WAKE_HANDLE.store(raw, Ordering::Release);
}

/// Installs a panic hook and a Win32 console/shutdown control handler.
pub fn install_safety_hooks() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let backtrace = std::backtrace::Backtrace::force_capture();
        let entry = format!(
            "[{}] pid={} panic thread={} location={} message={}\n{}\n",
            local_timestamp(),
            std::process::id(),
            thread_name,
            location,
            payload,
            backtrace
        );
        append_crash_log(&entry);
        prev(info);
    }));
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_wait_pid_handles_separate_and_inline_forms() {
        assert_eq!(parse_wait_pid(&s(&["caelestia.exe"])), None);
        assert_eq!(parse_wait_pid(&s(&["caelestia.exe", "--wait-pid", "4242"])), Some(4242));
        assert_eq!(parse_wait_pid(&s(&["caelestia.exe", "--no-appbar", "--wait-pid=99"])), Some(99));
        assert_eq!(parse_wait_pid(&s(&["caelestia.exe", "--wait-pid"])), None);
        assert_eq!(parse_wait_pid(&s(&["caelestia.exe", "--wait-pid", "abc"])), None);
    }

    #[test]
    fn filter_restart_args_strips_wait_pid_and_one_shot_flags() {
        let args = s(&[
            "caelestia.exe",
            "--no-appbar",
            "--wait-pid",
            "1234",
            "--restart",
            "--toggle",
            "--hide",
            "--off",
            "--show",
            "--on",
            "--exit",
            "--quit",
            "--refresh-tray",
            "--wait-pid=5678",
            "--custom-flag",
        ]);
        assert_eq!(filter_restart_args(&args), s(&["--no-appbar", "--custom-flag"]));
    }
}

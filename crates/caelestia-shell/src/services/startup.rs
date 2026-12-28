//! Per-user Windows sign-in startup registration via HKCU\...\Run.
//!
//! Uses the standard per-user Run key rather than a bundled PowerShell script so
//! startup works at normal priority (including on battery), appears natively in
//! Task Manager -> Startup apps, and avoids unsigned persistence scripts in the
//! release ZIP.

use std::ffi::OsStr;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, INVALID_HANDLE_VALUE, WIN32_ERROR};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_BINARY,
    RRF_RT_REG_SZ,
};

const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APPROVED_SUBKEY: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const VALUE_NAME: PCWSTR = w!("CaelestiaWin");
const LEGACY_SHORTCUT_NAME: &str = "CaelestiaWinShell.lnk";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupStatus {
    /// Registered in HKCU Run and not disabled in Task Manager.
    Enabled(String),
    /// Registered in HKCU Run, but turned off in Windows Startup apps / Task Manager.
    DisabledByWindows(String),
    /// Not registered in HKCU Run.
    Disabled,
}

impl StartupStatus {
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }
}

pub fn is_enabled() -> bool {
    status().is_enabled()
}

pub fn status() -> StartupStatus {
    let Some(raw) = read_run_value() else {
        return StartupStatus::Disabled;
    };
    let target = unquote_command(&raw);
    if read_startup_approved().is_some_and(|bytes| is_startup_disabled_by_windows(&bytes)) {
        StartupStatus::DisabledByWindows(target)
    } else {
        StartupStatus::Enabled(target)
    }
}

pub fn enable_current_exe() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not locate current executable: {e}"))?;
    enable(&exe)
}

pub fn enable(exe: &Path) -> Result<String, String> {
    let resolved = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let clean = strip_verbatim_prefix(&resolved);
    let command = quote_command(&clean);

    write_run_value(&command)?;
    // Clear any prior Task Manager override so re-enabling in Caelestia takes effect.
    let _ = delete_registry_value(APPROVED_SUBKEY, VALUE_NAME);
    remove_legacy_shortcut();
    Ok(clean)
}

pub fn disable() -> Result<(), String> {
    delete_registry_value(RUN_SUBKEY, VALUE_NAME)?;
    let _ = delete_registry_value(APPROVED_SUBKEY, VALUE_NAME);
    remove_legacy_shortcut();
    Ok(())
}

pub fn set_enabled(on: bool) -> Result<bool, String> {
    if on {
        enable_current_exe()?;
        Ok(true)
    } else {
        disable()?;
        Ok(false)
    }
}

/// Handles `--install-startup`, `--uninstall-startup`, and `--startup-status` CLI flags.
/// Returns `None` if no startup flag was passed.
pub fn handle_cli(args: &[String]) -> Option<Result<(), String>> {
    let install = args.iter().any(|a| a == "--install-startup");
    let uninstall = args.iter().any(|a| a == "--uninstall-startup");
    let check = args.iter().any(|a| a == "--startup-status");
    if !install && !uninstall && !check {
        return None;
    }

    // Release builds use the Windows GUI subsystem; attach to the parent console
    // only when stdout isn't already redirected to a pipe or file.
    unsafe {
        let has_stdout = GetStdHandle(STD_OUTPUT_HANDLE)
            .ok()
            .is_some_and(|h| !h.is_invalid() && h != INVALID_HANDLE_VALUE && !h.0.is_null());
        if !has_stdout {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    if (install as u8) + (uninstall as u8) + (check as u8) > 1 {
        return Some(Err(
            "Pass only one of --install-startup, --uninstall-startup, or --startup-status.".into(),
        ));
    }

    if install {
        return Some(enable_current_exe().map(|path| {
            write_stdout(&format!("Enabled automatic startup at sign-in for {path}"));
        }));
    }

    if uninstall {
        return Some(disable().map(|()| {
            write_stdout("Caelestia startup is disabled for this account.");
        }));
    }

    match status() {
        StartupStatus::Enabled(target) => {
            write_stdout(&format!("Caelestia startup is enabled: {target}"));
        }
        StartupStatus::DisabledByWindows(target) => {
            write_stdout(&format!(
                "Caelestia startup is registered ({target}), but disabled in Windows Startup apps."
            ));
            write_stdout(
                "Run --install-startup or re-enable Caelestia Win in Task Manager -> Startup apps.",
            );
        }
        StartupStatus::Disabled => {
            write_stdout("Caelestia startup is not installed.");
        }
    }
    Some(Ok(()))
}

fn write_stdout(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn strip_verbatim_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

fn quote_command(path: &str) -> String {
    format!("\"{}\"", path.trim_matches('"'))
}

fn unquote_command(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    trimmed.to_string()
}

/// Windows StartupApproved\Run stores a 12-byte REG_BINARY where an odd first byte
/// (bit 0 set, e.g. 0x03 or 0x07) means the user disabled the entry in Task Manager.
fn is_startup_disabled_by_windows(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|&b| (b & 1) == 1)
}

fn read_run_value() -> Option<String> {
    let mut bytes_needed: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes_needed),
        )
    };
    if status != ERROR_SUCCESS || bytes_needed < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes_needed as usize).div_ceil(2)];
    let mut size = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn read_startup_approved() -> Option<Vec<u8>> {
    let mut bytes_needed: u32 = 0;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_SUBKEY,
            VALUE_NAME,
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut bytes_needed),
        )
    };
    if status != ERROR_SUCCESS || bytes_needed == 0 || bytes_needed > 64 {
        return None;
    }
    let mut buf = vec![0u8; bytes_needed as usize];
    let mut size = bytes_needed;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_SUBKEY,
            VALUE_NAME,
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(size as usize);
    Some(buf)
}

fn write_run_value(value: &str) -> Result<(), String> {
    let mut key = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("could not open startup registry key (error {})", status.0));
    }

    let wide: Vec<u16> = OsStr::new(value).encode_wide().chain(std::iter::once(0)).collect();
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(wide.as_ptr().cast(), wide.len() * 2) };
    let write_status = unsafe { RegSetValueExW(key, VALUE_NAME, None, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(key);
    }

    if write_status != ERROR_SUCCESS {
        return Err(format!("could not write startup registry value (error {})", write_status.0));
    }
    Ok(())
}

fn delete_registry_value(subkey: PCWSTR, value_name: PCWSTR) -> Result<(), String> {
    let mut key = HKEY::default();
    let open_status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey, None, KEY_SET_VALUE, &mut key) };
    if open_status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if open_status != ERROR_SUCCESS {
        return Err(format!("could not open startup registry key (error {})", open_status.0));
    }

    let del_status: WIN32_ERROR = unsafe { RegDeleteValueW(key, value_name) };
    unsafe {
        let _ = RegCloseKey(key);
    }

    if del_status == ERROR_SUCCESS || del_status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("could not remove startup registry value (error {})", del_status.0))
    }
}

fn remove_legacy_shortcut() {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return;
    };
    let link = PathBuf::from(appdata)
        .join(r"Microsoft\Windows\Start Menu\Programs\Startup")
        .join(LEGACY_SHORTCUT_NAME);
    let _ = std::fs::remove_file(link);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_verbatim_and_unc_prefixes() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Tools\caelestia-win\caelestia-shell.exe")),
            r"C:\Tools\caelestia-win\caelestia-shell.exe"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\caelestia-shell.exe")),
            r"\\server\share\caelestia-shell.exe"
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"D:\Apps\caelestia-shell.exe")),
            r"D:\Apps\caelestia-shell.exe"
        );
    }

    #[test]
    fn quotes_and_unquotes_run_commands() {
        let quoted = quote_command(r"C:\Program Files\Caelestia Win\caelestia-shell.exe");
        assert_eq!(quoted, "\"C:\\Program Files\\Caelestia Win\\caelestia-shell.exe\"");
        assert_eq!(
            unquote_command(&quoted),
            r"C:\Program Files\Caelestia Win\caelestia-shell.exe"
        );
        assert_eq!(
            unquote_command("\"C:\\Tools\\caelestia-shell.exe\" --no-appbar"),
            r"C:\Tools\caelestia-shell.exe"
        );
    }

    #[test]
    fn decodes_windows_startup_approved_flags() {
        assert!(!is_startup_disabled_by_windows(&[]));
        assert!(!is_startup_disabled_by_windows(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!is_startup_disabled_by_windows(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(is_startup_disabled_by_windows(&[0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(is_startup_disabled_by_windows(&[0x07, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    }
}

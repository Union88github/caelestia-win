//! Hot-reloaded config loader & zero-polling `ReadDirectoryChangesW` watcher.
//! Reads `%APPDATA%\caelestia-win\config.toml` (or `.json`); creates default
//! config once on first run and performs zero steady-state disk writes.

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use windows::core::HSTRING;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::event_bus::EventSender;
use caelestia_core::config::ShellConfig;
use caelestia_core::settings::{self, Field};
use caelestia_core::state::ShellEvent;

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("caelestia-win")
}

pub fn config_file_path() -> PathBuf {
    let dir = config_dir();
    let json = dir.join("config.json");
    if json.exists() {
        json
    } else {
        dir.join("config.toml")
    }
}

pub fn load_or_create_config() -> ShellConfig {
    let dir = config_dir();
    let path = config_file_path();
    if let Ok(content) = fs::read_to_string(&path) {
        if let Ok(cfg) = ShellConfig::parse_str(&content) {
            return cfg;
        }
    }
    let cfg = ShellConfig::default();
    if !path.exists() {
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(&path, cfg.to_pretty_toml());
    }
    cfg
}

/// Writes `fields` from `cfg` into the config file, keeping the rest of it.
/// The new text moves into place with a rename, so the file is never half written.
pub fn save_fields(cfg: &ShellConfig, fields: &[Field]) -> Result<(), String> {
    save_fields_to(&config_file_path(), cfg, fields)
}

fn save_fields_to(path: &Path, cfg: &ShellConfig, fields: &[Field]) -> Result<(), String> {
    // Follow a linked (dotfiles) config rather than replacing the link.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => cfg.to_pretty_toml(),
        Err(err) => return Err(err.to_string()),
    };
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text.as_str()),
    };
    let json = path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    let body = settings::write_fields(body, json, cfg, fields)?;
    let staging = path.with_extension("tmp");
    fs::write(&staging, format!("{bom}{body}")).map_err(|err| err.to_string())?;
    fs::rename(&staging, &path).map_err(|err| {
        let _ = fs::remove_file(&staging);
        err.to_string()
    })
}

pub fn spawn_config_watcher(sender: EventSender) {
    let dir = config_dir();
    let _ = fs::create_dir_all(&dir);
    thread::Builder::new()
        .name("config-watch".into())
        .spawn(move || {
            let dir_h = HSTRING::from(dir.as_os_str());
            let Ok(handle) = (unsafe {
                CreateFileW(
                    &dir_h,
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }) else {
                return;
            };
            let mut buf = [0u8; 4096];
            loop {
                let mut returned = 0u32;
                let ok = unsafe {
                    ReadDirectoryChangesW(
                        handle,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len() as u32,
                        false,
                        // Editors and `save_fields` may replace the file with a rename.
                        FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_FILE_NAME,
                        Some(&mut returned),
                        None,
                        None,
                    )
                };
                if ok.is_err() {
                    break;
                }
                // Brief debounce for atomic editor saves
                thread::sleep(Duration::from_millis(80));
                let path = config_file_path();
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(cfg) = ShellConfig::parse_str(&content) {
                        sender.send(ShellEvent::ConfigReloaded(Box::new(cfg)));
                    }
                }
            }
            unsafe {
                let _ = CloseHandle(handle);
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelestia_core::settings::Setting;

    #[test]
    fn saving_replaces_only_the_changed_lines() {
        let dir = std::env::temp_dir().join(format!("caelestia-save-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "\u{feff}# mine\n[appearance]\nsurface_opacity = 0.92 # see-through\n").unwrap();

        let mut cfg = ShellConfig::default();
        let fields = [Setting::FrameOpacity(0.8).apply(&mut cfg), Setting::Lyrics(false).apply(&mut cfg)];
        save_fields_to(&path, &cfg, &fields).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("\u{feff}# mine\n[appearance]\n"), "{text}");
        assert!(text.contains("surface_opacity = 0.8 # see-through"), "{text}");
        let saved = ShellConfig::parse_str(text.trim_start_matches('\u{feff}')).unwrap();
        assert_eq!(saved.appearance.surface_opacity, 0.8);
        assert!(!saved.media.lyrics);
        assert!(!dir.join("config.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

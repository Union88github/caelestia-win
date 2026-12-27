//! Hot-reloaded config loader & zero-polling `ReadDirectoryChangesW` watcher.
//! Reads `%APPDATA%\caelestia-win\config.toml` (or `.json`); creates default
//! config once on first run and performs zero steady-state disk writes.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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

static CONFIG_SAVE_REV: AtomicU64 = AtomicU64::new(0);
static NEXT_STAGING_ID: AtomicU64 = AtomicU64::new(1);

/// Writes `fields` from `cfg` into the config file, keeping the rest of it.
/// The new text moves into place with a rename, so the file is never half written.
/// Returns the updated save revision so older watcher snapshots can be ignored.
pub fn save_fields(cfg: &ShellConfig, fields: &[Field]) -> Result<u64, String> {
    save_fields_to(&config_file_path(), cfg, fields)?;
    Ok(CONFIG_SAVE_REV.fetch_add(1, Ordering::AcqRel) + 1)
}

fn create_staging_file(target: &Path) -> Result<(PathBuf, fs::File), String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let _ = fs::create_dir_all(parent);
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = NEXT_STAGING_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.{pid}.{seq}.tmp"));
        if candidate == target {
            continue;
        }
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.to_string()),
        }
    }
    Err("could not create a unique temporary config file".into())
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
    // Select format from BOM-stripped contents, matching `ShellConfig::parse_str`.
    let json = body.trim_start().starts_with('{');
    let body = settings::write_fields(body, json, cfg, fields)?;
    let (staging, mut file) = create_staging_file(&path)?;
    if let Err(err) = file
        .write_all(format!("{bom}{body}").as_bytes())
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = fs::remove_file(&staging);
        return Err(err.to_string());
    }
    drop(file);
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
                let save_revision = CONFIG_SAVE_REV.load(Ordering::Acquire);
                let path = config_file_path();
                if let Ok(content) = fs::read_to_string(&path) {
                    if let Ok(cfg) = ShellConfig::parse_str(&content) {
                        sender.send(ShellEvent::ConfigReloaded {
                            config: Box::new(cfg),
                            save_revision,
                        });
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
        let saved = ShellConfig::parse_str(&text).unwrap();
        assert_eq!(saved.appearance.surface_opacity, 0.8);
        assert!(!saved.media.lyrics);
        assert!(!dir.join("config.tmp").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saving_detects_json_from_content_and_keeps_unrelated_tmp_files() {
        let dir = std::env::temp_dir().join(format!("caelestia-save-json-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Extensionless JSON file (e.g. symlink target of config.json) with UTF-8 BOM.
        let json_dotfile = dir.join("my-caelestia-config");
        fs::write(&json_dotfile, "\u{feff}{\"appearance\":{\"profile_name\":\"Alex\"}}").unwrap();
        let mut cfg = ShellConfig::default();
        let fields = [Setting::Frosted(false).apply(&mut cfg)];
        save_fields_to(&json_dotfile, &cfg, &fields).unwrap();
        let saved_json = fs::read_to_string(&json_dotfile).unwrap();
        assert!(saved_json.starts_with("\u{feff}{"), "{saved_json}");
        assert_eq!(ShellConfig::parse_str(&saved_json).unwrap().appearance.blur_sigma_dp, 0.0);

        // Target file named `config.tmp` and an unrelated sibling `other.tmp` both survive safely.
        let tmp_config = dir.join("config.tmp");
        let unrelated_tmp = dir.join("other.tmp");
        fs::write(&tmp_config, "[appearance]\ntheme = \"sakura\"\n").unwrap();
        fs::write(&unrelated_tmp, "keep-me").unwrap();
        let fields = [Setting::Theme("light").apply(&mut cfg)];
        save_fields_to(&tmp_config, &cfg, &fields).unwrap();
        let saved_toml = fs::read_to_string(&tmp_config).unwrap();
        assert!(saved_toml.contains("theme = \"light\""), "{saved_toml}");
        assert_eq!(fs::read_to_string(&unrelated_tmp).unwrap(), "keep-me");

        // No leftover temporary staging files.
        let leftover: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftover.is_empty(), "{leftover:?}");

        fs::remove_dir_all(&dir).unwrap();
    }
}

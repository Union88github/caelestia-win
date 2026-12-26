//! Changes made on the settings page, written back to the config file in place.

use serde_json::Value;

use crate::config::{BarConfig, ShellConfig};

/// One change from the settings page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Setting {
    Theme(&'static str),
    WallpaperColors(bool),
    FrameOpacity(f32),
    CardOpacity(f32),
    Frosted(bool),
    /// Show or hide a bar module, such as "tray".
    Module(&'static str, bool),
    /// Status icons on compact (second screen) bars.
    CompactStatus(bool),
    Clock24h(bool),
    ClockSeconds(bool),
    WorkspaceTrail(bool),
    HoverDashboard(bool),
    HoverPopouts(bool),
    HideOnFullscreen(bool),
    Lyrics(bool),
}

/// A changed `[section] key` in the config file.
pub type Field = (&'static str, &'static str);

/// The blur used when frosted glass is switched on.
const FROSTED_SIGMA_DP: f32 = 22.0;

impl Setting {
    /// Applies the change and returns the field it changed.
    pub fn apply(self, cfg: &mut ShellConfig) -> Field {
        let appearance = &mut cfg.appearance;
        match self {
            Self::Theme(name) => {
                appearance.theme = name.into();
                ("appearance", "theme")
            }
            Self::WallpaperColors(on) => {
                appearance.dynamic_wallpaper = on;
                ("appearance", "dynamic_wallpaper")
            }
            Self::FrameOpacity(value) => {
                appearance.surface_opacity = value.clamp(0., 1.);
                ("appearance", "surface_opacity")
            }
            Self::CardOpacity(value) => {
                appearance.layer_opacity = value.clamp(0., 1.);
                ("appearance", "layer_opacity")
            }
            Self::Frosted(on) => {
                appearance.blur_sigma_dp = if on { FROSTED_SIGMA_DP } else { 0. };
                ("appearance", "blur_sigma_dp")
            }
            Self::Module(name, show) => {
                show_module(&mut cfg.bar.modules, name, show);
                ("bar", "modules")
            }
            Self::CompactStatus(show) => {
                show_module(&mut cfg.bar.compact_modules, "status_icons", show);
                ("bar", "compact_modules")
            }
            Self::Clock24h(on) => {
                cfg.bar.clock_24h = on;
                ("bar", "clock_24h")
            }
            Self::ClockSeconds(on) => {
                cfg.bar.clock_show_seconds = on;
                ("bar", "clock_show_seconds")
            }
            Self::WorkspaceTrail(on) => {
                cfg.bar.workspace_trail = on;
                ("bar", "workspace_trail")
            }
            Self::HoverDashboard(on) => {
                cfg.interaction.hover_dashboard = on;
                ("interaction", "hover_dashboard")
            }
            Self::HoverPopouts(on) => {
                cfg.interaction.hover_popouts = on;
                ("interaction", "hover_popouts")
            }
            Self::HideOnFullscreen(on) => {
                cfg.interaction.hide_on_fullscreen = on;
                ("interaction", "hide_on_fullscreen")
            }
            Self::Lyrics(on) => {
                cfg.media.lyrics = on;
                ("media", "lyrics")
            }
        }
    }
}

/// A slider on the settings page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Slider {
    FrameOpacity,
    CardOpacity,
}

impl Slider {
    /// The values at either end of the track.
    pub fn range(self) -> (f32, f32) {
        match self {
            Self::FrameOpacity => (0.5, 1.0),
            Self::CardOpacity => (0.3, 1.0),
        }
    }

    pub fn value(self, cfg: &ShellConfig) -> f32 {
        match self {
            Self::FrameOpacity => cfg.appearance.surface_opacity,
            Self::CardOpacity => cfg.appearance.layer_opacity,
        }
    }

    /// Where the knob sits, 0 to 1.
    pub fn fraction(self, cfg: &ShellConfig) -> f32 {
        let (low, high) = self.range();
        ((self.value(cfg) - low) / (high - low)).clamp(0., 1.)
    }

    /// The setting for a pointer `fraction` of the way along, in whole percent.
    pub fn at(self, fraction: f32) -> Setting {
        let (low, high) = self.range();
        let value = ((low + (high - low) * fraction.clamp(0., 1.)) * 100.).round() / 100.;
        match self {
            Self::FrameOpacity => Setting::FrameOpacity(value),
            Self::CardOpacity => Setting::CardOpacity(value),
        }
    }
}

/// Adds or removes a bar module, putting it back where the default layout has it.
fn show_module(list: &mut Vec<String>, name: &str, show: bool) {
    if !show {
        list.retain(|module| module != name);
        return;
    }
    if list.iter().any(|module| module == name) {
        return;
    }
    let default = BarConfig::default().modules;
    let at = default.iter().position(|module| module == name).unwrap_or(default.len());
    // Just after the nearest default neighbour above it that is still listed.
    let index = (0..at)
        .rev()
        .find_map(|j| {
            let nth = default[..=j].iter().filter(|module| **module == default[j]).count();
            list.iter()
                .enumerate()
                .filter(|(_, module)| **module == default[j])
                .take(nth)
                .last()
                .map(|(i, _)| i + 1)
        })
        .unwrap_or(0);
    list.insert(index.min(list.len()), name.into());
}

/// Rewrites `fields` in the config text with their values from `cfg`, keeping
/// everything else, comments included, as it was.
pub fn write_fields(text: &str, json: bool, cfg: &ShellConfig, fields: &[Field]) -> Result<String, String> {
    let values = serde_json::to_value(cfg).map_err(|err| err.to_string())?;
    let value = |section: &str, key: &str| values.get(section).and_then(|s| s.get(key)).map(rounded);
    if json {
        let mut doc: Value = serde_json::from_str(text.trim_start()).map_err(|err| err.to_string())?;
        let root = doc.as_object_mut().ok_or("the config is not an object")?;
        for &(section, key) in fields {
            let Some(new) = value(section, key) else { continue };
            let table = root.entry(section).or_insert_with(|| Value::Object(Default::default()));
            let table = table.as_object_mut().ok_or_else(|| format!("{section} is not an object"))?;
            table.insert(key.into(), new);
        }
        return Ok(serde_json::to_string_pretty(&doc).map_err(|err| err.to_string())? + "\n");
    }
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|err: toml_edit::TomlError| err.to_string())?;
    for &(section, key) in fields {
        let Some(mut new) = value(section, key).as_ref().and_then(toml_value) else { continue };
        let table = doc.as_table_mut().entry(section).or_insert_with(toml_edit::table);
        let table = table.as_table_like_mut().ok_or_else(|| format!("[{section}] is not a table"))?;
        match table.get_mut(key).and_then(|item| item.as_value_mut()) {
            Some(old) => {
                keep_style(old, &mut new);
                *old = new;
            }
            None => {
                table.insert(key, toml_edit::value(new));
            }
        }
    }
    Ok(doc.to_string())
}

/// Config numbers are `f32`; drop the noise they pick up as `f64`.
fn rounded(value: &Value) -> Value {
    match value.as_f64() {
        Some(number) if !value.is_i64() && !value.is_u64() => Value::from((number * 1e4).round() / 1e4),
        _ => value.clone(),
    }
}

fn toml_value(value: &Value) -> Option<toml_edit::Value> {
    Some(match value {
        Value::Bool(flag) => (*flag).into(),
        Value::Number(number) if number.is_i64() => number.as_i64()?.into(),
        Value::Number(number) => number.as_f64()?.into(),
        Value::String(text) => text.as_str().into(),
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(toml_value(item)?);
            }
            array.into()
        }
        _ => return None,
    })
}

/// Keeps the trailing comment and the one-per-line layout of the old value.
fn keep_style(old: &toml_edit::Value, new: &mut toml_edit::Value) {
    if let (Some(old), Some(new)) = (old.as_array(), new.as_array_mut()) {
        if old.to_string().contains('\n') {
            for item in new.iter_mut() {
                item.decor_mut().set_prefix("\n    ");
            }
            new.set_trailing_comma(true);
            new.set_trailing("\n");
        }
    }
    *new.decor_mut() = old.decor().clone();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_modules_return_to_their_place() {
        let default = BarConfig::default();
        for name in ["logo", "active_window", "tray", "power"] {
            let mut cfg = ShellConfig::default();
            Setting::Module(name, false).apply(&mut cfg);
            assert!(!cfg.bar.modules.iter().any(|m| m == name));
            Setting::Module(name, true).apply(&mut cfg);
            assert_eq!(cfg.bar.modules, default.modules, "{name}");
        }
        let mut cfg = ShellConfig::default();
        Setting::CompactStatus(true).apply(&mut cfg);
        assert_eq!(cfg.bar.compact_modules, ["workspaces", "spacer", "clock", "status_icons", "power"]);
    }

    #[test]
    fn writing_keeps_comments_and_other_fields() {
        let text = "# mine\n[appearance]\ntheme = \"sakura\" # pink\nsurface_opacity = 0.95\n\n[bar]\nmodules = [\n    \"logo\",\n    \"clock\",\n]\n";
        let mut cfg = ShellConfig::parse_str(text).unwrap();
        let fields = [
            Setting::FrameOpacity(0.9).apply(&mut cfg),
            Setting::Theme("light").apply(&mut cfg),
            Setting::Module("tray", true).apply(&mut cfg),
            Setting::Lyrics(false).apply(&mut cfg),
        ];
        let out = write_fields(text, false, &cfg, &fields).unwrap();
        assert!(out.starts_with("# mine\n[appearance]\ntheme = \"light\" # pink\nsurface_opacity = 0.9\n"), "{out}");
        assert!(out.contains("modules = [\n    \"logo\",\n    \"tray\",\n    \"clock\",\n]\n"), "{out}");
        assert!(out.contains("[media]\nlyrics = false\n"), "{out}");
        let parsed = ShellConfig::parse_str(&out).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn json_configs_can_be_written_too() {
        let text = r#"{"appearance":{"profile_name":"Alex"}}"#;
        let mut cfg = ShellConfig::parse_str(text).unwrap();
        let field = Setting::Frosted(false).apply(&mut cfg);
        let out = write_fields(text, true, &cfg, &[field]).unwrap();
        assert_eq!(ShellConfig::parse_str(&out).unwrap(), cfg);
        assert!(out.contains("\"profile_name\": \"Alex\""), "{out}");
    }

    #[test]
    fn geometry_changes_need_a_rebuild() {
        let base = ShellConfig::default();
        let mut next = base.clone();
        Setting::Frosted(false).apply(&mut next);
        Setting::Theme("light").apply(&mut next);
        assert!(!base.needs_rebuild(&next));
        next.bar.width_dp = 70.;
        assert!(base.needs_rebuild(&next));
    }
}

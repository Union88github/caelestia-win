//! Pure state reducer for MotionWM's bar server, which speaks the GlazeWM 3
//! WebSocket JSON protocol (so GlazeWM itself also works).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionWmWindow {
    pub id: String,
    pub handle: u64,
    pub title: String,
    pub process_name: String,
    pub class_name: String,
    pub has_focus: bool,
    pub is_fullscreen: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionWmWorkspace {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub is_displayed: bool,
    pub has_focus: bool,
    pub window_count: usize,
    pub window_processes: Vec<String>,
    #[serde(default)]
    pub windows: Vec<MotionWmWindow>,
    pub has_fullscreen: bool,
}

impl MotionWmWorkspace {
    /// Returns up to `max_icons` category icons for windows in this workspace.
    pub fn app_icons(&self, max_icons: usize) -> Vec<&'static str> {
        if max_icons == 0 {
            return Vec::new();
        }
        if !self.windows.is_empty() {
            self.windows
                .iter()
                .take(max_icons)
                .map(|w| window_category_icon(&w.process_name, &w.title, &w.class_name))
                .collect()
        } else {
            self.window_processes
                .iter()
                .take(max_icons)
                .map(|p| app_category_icon(p))
                .collect()
        }
    }

    pub fn is_occupied(&self) -> bool {
        self.window_count > 0 || !self.windows.is_empty() || !self.window_processes.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotionWmMonitorState {
    pub device_name: String,
    pub has_focus: bool,
    pub workspaces: Vec<MotionWmWorkspace>,
    pub active_workspace_name: String,
    pub active_workspace_idx: usize,
    pub has_fullscreen: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MotionWmState {
    pub connected: bool,
    pub monitors: HashMap<String, MotionWmMonitorState>,
    pub focused_window: Option<MotionWmWindow>,
    pub tiling_direction: String,
}

impl MotionWmState {
    /// Reduces a `query monitors` response JSON into `MotionWmState`.
    pub fn apply_monitors_query(&mut self, json: &str) -> bool {
        let Ok(env) = serde_json::from_str::<RawEnvelope<RawMonitorsData>>(json) else {
            return false;
        };
        let Some(monitors) = env.data.and_then(|d| d.monitors) else {
            return false;
        };

        let mut next_monitors = HashMap::with_capacity(monitors.len());
        let mut focused_win: Option<MotionWmWindow> = None;

        for m in monitors {
            if m.device_name.is_empty() {
                continue;
            }
            let mut workspaces = Vec::new();
            let mut mon_fs = false;

            for ws in m.children {
                if ws.node_type != "workspace" {
                    continue;
                }
                let display_name = if ws.display_name.is_empty() {
                    ws.name.clone()
                } else {
                    ws.display_name
                };
                let mut wins = Vec::new();
                collect_windows(ws.children, &mut wins);

                let ws_fs = wins.iter().any(|w| w.is_fullscreen);
                if ws.is_displayed && ws_fs {
                    mon_fs = true;
                }
                if let Some(fw) = wins.iter().find(|w| w.has_focus) {
                    focused_win = Some(fw.clone());
                }

                workspaces.push(MotionWmWorkspace {
                    id: ws.id,
                    name: ws.name,
                    display_name,
                    is_displayed: ws.is_displayed,
                    has_focus: ws.has_focus,
                    window_count: wins.len(),
                    // Avoid duplicating every `w.process_name`; `app_icons` reads `windows` first.
                    window_processes: Vec::new(),
                    windows: wins,
                    has_fullscreen: ws_fs,
                });
            }

            // Sort workspaces by display_name numerically when possible so 1,2,3,4 stay in order.
            workspaces.sort_by_key(|w| {
                w.display_name
                    .parse::<i32>()
                    .unwrap_or_else(|_| w.name.parse::<i32>().unwrap_or(999))
            });
            let (active_ws_idx, active_ws_name) = workspaces
                .iter()
                .position(|w| w.is_displayed)
                .map(|pos| (pos, workspaces[pos].name.clone()))
                .unwrap_or((0, String::new()));

            let dev = m.device_name;
            next_monitors.insert(
                dev.clone(),
                MotionWmMonitorState {
                    device_name: dev,
                    has_focus: m.has_focus,
                    workspaces,
                    active_workspace_name: active_ws_name,
                    active_workspace_idx: active_ws_idx,
                    has_fullscreen: mon_fs,
                },
            );
        }

        self.connected = true;
        self.monitors = next_monitors;
        if focused_win.is_some() {
            self.focused_window = focused_win;
        }
        true
    }

    pub fn apply_focused_query(&mut self, json: &str) -> bool {
        let Ok(env) = serde_json::from_str::<RawEnvelope<RawFocusedData>>(json) else {
            return false;
        };
        self.focused_window = env
            .data
            .and_then(|d| d.focused)
            .filter(|f| f.node_type == "window")
            .map(RawNode::into_window);
        true
    }
}

fn de_or_default<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    Ok(serde_json::Value::deserialize(de)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

fn de_null_default<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct RawEnvelope<T> { #[serde(default)] data: Option<T> }
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawMonitorsData { #[serde(deserialize_with = "de_null_default")] monitors: Option<Vec<RawMonitor>> }
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawFocusedData { #[serde(deserialize_with = "de_null_default")] focused: Option<RawNode> }
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawMonitor {
    #[serde(deserialize_with = "de_or_default")] device_name: String,
    #[serde(deserialize_with = "de_or_default")] has_focus: bool,
    #[serde(deserialize_with = "de_null_default")] children: Vec<RawNode>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawWindowState { #[serde(rename = "type", deserialize_with = "de_or_default")] state_type: String }
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawNode {
    #[serde(rename = "type", deserialize_with = "de_or_default")] node_type: String,
    #[serde(deserialize_with = "de_or_default")] id: String,
    #[serde(deserialize_with = "de_or_default")] name: String,
    #[serde(deserialize_with = "de_or_default")] display_name: String,
    #[serde(deserialize_with = "de_or_default")] is_displayed: bool,
    #[serde(deserialize_with = "de_or_default")] has_focus: bool,
    #[serde(deserialize_with = "de_or_default")] handle: u64,
    #[serde(deserialize_with = "de_or_default")] title: String,
    #[serde(deserialize_with = "de_or_default")] process_name: String,
    #[serde(deserialize_with = "de_or_default")] class_name: String,
    #[serde(deserialize_with = "de_null_default")] state: RawWindowState,
    #[serde(deserialize_with = "de_or_default")] is_visible: Option<bool>,
    #[serde(deserialize_with = "de_null_default")] children: Vec<RawNode>,
}

impl RawNode {
    fn into_window(self) -> MotionWmWindow {
        MotionWmWindow {
            id: self.id, handle: self.handle, title: self.title,
            process_name: self.process_name, class_name: self.class_name, has_focus: self.has_focus,
            // MotionWM includes hidden windows. GlazeWM can omit isVisible.
            is_fullscreen: self.state.state_type == "fullscreen" && self.is_visible != Some(false),
        }
    }
}

fn collect_windows(children: Vec<RawNode>, out: &mut Vec<MotionWmWindow>) {
    for ch in children {
        match ch.node_type.as_str() {
            "window" => out.push(ch.into_window()),
            "split" | "workspace" => collect_windows(ch.children, out),
            _ => {}
        }
    }
}

/// Every Material Symbols Rounded ligature returned by `app_category_icon` / `window_category_icon`.
pub const ALL_APP_CATEGORY_ICONS: &[&str] = &[
    "code", "terminal", "web", "music_note", "movie", "videocam", "forum", "chat", "mail",
    "calendar_month", "folder", "download", "sports_esports", "edit_note", "description",
    "palette", "photo_library", "settings", "monitor_heart", "shield", "calculate",
    "shopping_bag", "computer", "alarm", "cloud", "desktop_windows",
];

fn normalize_app_stem(raw: &str) -> &str {
    let trimmed = raw.trim();
    let leaf = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if leaf.len() >= 4 && leaf.as_bytes()[leaf.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &leaf[..leaf.len() - 4]
    } else {
        leaf
    }
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    haystack.as_bytes().windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

const GENERIC_HOST_PROCESSES: &[&str] = &[
    "applicationframehost", "javaw", "java", "electron", "wwahost", "msedgewebview2",
    "dllhost", "rundll32", "python", "pythonw", "node", "sihost", "searchhost",
];

fn is_generic_host_process(stem: &str) -> bool {
    GENERIC_HOST_PROCESSES.iter().any(|h| stem.eq_ignore_ascii_case(h))
}

type CategoryRule = (&'static str, &'static [&'static str], &'static [&'static str], &'static [&'static str]);

// (icon, exact, tokens, substrings) ordered by precedence: terminals precede code editors.
const CATEGORY_RULES: &[CategoryRule] = &[
    ("terminal",
        &["wt", "cmd", "pwsh", "powershell", "bash", "sh", "zsh", "fish", "wsl", "mintty", "conhost", "openconsole", "putty", "kitty", "rio", "warp", "hyper", "tabby", "cmder", "conemu", "conemu64", "termius", "mobaxterm", "xshell", "securecrt", "electerm", "ubuntu", "debian", "kali", "arch"],
        &["wt", "pwsh", "cmd", "wsl", "bash", "zsh", "fish"],
        &["windowsterminal", "windows terminal", "terminal", "wezterm", "alacritty", "ghostty", "powershell", "mobaxterm", "termius", "conemu", "cmder", "putty", "securecrt", "xshell", "electerm", "git-bash", "git bash"]),
    ("code",
        &["code", "codium", "vscodium", "cursor", "windsurf", "zed", "antigravity", "t3", "t3code", "devenv", "idea", "idea64", "rider", "rider64", "clion", "clion64", "pycharm", "pycharm64", "webstorm", "webstorm64", "goland", "goland64", "rustrover", "rustrover64", "datagrip", "datagrip64", "phpstorm", "phpstorm64", "rubymine", "rubymine64", "studio64", "fleet", "nvim", "neovide", "gvim", "vim", "emacs", "hx", "helix", "atom", "sublime", "sublime_text", "sublime_merge", "eclipse", "netbeans", "qtcreator", "codeblocks", "devcpp", "arduino", "postman", "insomnia", "bruno", "hoppscotch", "dbeaver", "tableplus", "heidisql", "pgadmin", "pgadmin4", "ssms", "githubdesktop", "gitkraken", "fork", "sourcetree", "lazygit", "docker", "podman", "wireshark", "fiddler", "proxyman", "charles", "unity", "godot", "matlab", "rstudio", "jupyter"],
        &["code", "vscode", "zed", "cursor", "windsurf", "t3", "nvim", "vim", "emacs", "godot", "unity"],
        &["vscode", "vscodium", "visual studio", "antigravity", "t3code", "t3 code", "jetbrains", "intellij", "pycharm", "webstorm", "clion", "goland", "rustrover", "datagrip", "phpstorm", "rubymine", "android studio", "sublime", "neovide", "qtcreator", "postman", "insomnia", "dbeaver", "tableplus", "heidisql", "pgadmin", "mongodbcompass", "mongodb compass", "github desktop", "githubdesktop", "gitkraken", "sourcetree", "docker", "wireshark", "fiddler", "proxyman", "unrealeditor", "unreal engine", "unity hub", "rstudio", "arduino"]),
    ("web",
        &["chrome", "chromium", "thorium", "msedge", "edge", "firefox", "librewolf", "waterfox", "floorp", "tor", "brave", "opera", "operagx", "opera_gx", "vivaldi", "zen", "arc", "dia", "comet", "duckduckgo", "mullvadbrowser", "helium", "midori", "palemoon", "safari", "maxthon", "whale", "coccoc", "browser"],
        &["chrome", "firefox", "msedge", "edge", "brave", "opera", "vivaldi", "zen", "arc"],
        &["chromium", "thorium", "librewolf", "waterfox", "floorp", "operagx", "opera gx", "zen-browser", "zen browser", "duckduckgo", "mullvadbrowser", "palemoon", "google chrome", "microsoft edge", "mozilla firefox"]),
    ("music_note",
        &["spotify", "itunes", "tidal", "qobuz", "deezer", "soundcloud", "musicbee", "foobar2000", "aimp", "winamp", "mediamonkey", "dopamine", "cider", "wmplayer", "zunemusic", "audacity", "fl", "fl64", "fl32", "flstudio", "reaper", "cubase", "voicemeeter", "eartrumpet", "fxsound"],
        &[],
        &["spotify", "applemusic", "apple music", "youtubemusic", "youtube music", "amazonmusic", "amazon music", "soundcloud", "musicbee", "foobar2000", "mediamonkey", "zunemusic", "media player", "audacity", "fl studio", "ableton", "studio one", "voicemeeter", "eartrumpet", "fxsound", "steelseries", "music"]),
    ("videocam",
        &["obs", "obs64", "obs32", "streamlabs", "resolve", "afterfx", "premiere", "capcut", "filmora", "vegas", "shotcut", "kdenlive", "clipchamp", "handbrake", "sharex", "snippingtool", "screenclippinghost", "zoom", "loom", "medal"],
        &["obs", "zoom", "loom"],
        &["obs64", "obs studio", "streamlabs", "davinci", "premiere", "after effects", "afterfx", "capcut", "filmora", "shotcut", "kdenlive", "clipchamp", "handbrake", "sharex", "snipping", "screenclipping", "nvidia app", "geforce experience"]),
    ("movie",
        &["vlc", "mpv", "mpvnet", "potplayer", "potplayermini", "potplayermini64", "mpc-hc", "mpc-hc64", "mpc-be", "mpc-be64", "jellyfin", "plex", "stremio", "kodi", "netflix", "primevideo", "disneyplus", "youtube", "twitch", "bilibili"],
        &["vlc", "mpv", "plex", "kodi"],
        &["potplayer", "mpc-hc", "mpc-be", "jellyfin", "stremio", "netflix", "prime video", "disney+", "youtube", "twitch", "bilibili"]),
    ("forum",
        &["discord", "discordptb", "discordcanary", "vesktop", "armcord", "vencord", "telegram", "ayugram", "unigram", "kotatogram", "slack", "teams", "ms-teams", "whatsapp", "signal", "messenger", "viber", "line", "zalo", "wechat", "weixin", "qq", "kakaotalk", "element", "mattermost", "rocketchat", "skype", "teamspeak", "ts3client", "mumble", "guilded", "revolt", "beeper", "hexchat"],
        &["discord", "telegram", "slack", "teams", "whatsapp", "signal", "zalo", "viber", "qq"],
        &["discord", "vesktop", "telegram", "ayugram", "unigram", "ms-teams", "microsoft teams", "whatsapp", "messenger", "wechat", "weixin", "kakaotalk", "mattermost", "teamspeak", "guilded", "beeper"]),
    ("chat",
        &["chatgpt", "claude", "perplexity", "copilot", "gemini", "lmstudio", "jan", "anythingllm", "cherrystudio", "ollama"],
        &["chatgpt", "claude", "perplexity", "copilot", "gemini", "ollama"],
        &["lm studio", "lmstudio", "anythingllm", "cherry studio", "cherrystudio"]),
    ("mail",
        &["outlook", "olk", "thunderbird", "betterbird", "mailbird", "mailclient", "mailspring", "spark", "protonmail", "bluemail", "wino"],
        &["outlook", "thunderbird", "mail"],
        &["outlook", "thunderbird", "betterbird", "mailbird", "mailspring", "proton mail", "protonmail", "bluemail", "wino mail"]),
    ("calendar_month", &["calendar", "morgen", "fantastical", "amie"], &[], &["calendar", "notion calendar"]),
    ("alarm", &["clock", "time"], &[], &["alarm", "stopwatch", "timer"]),
    ("cloud", &["weather"], &[], &["weather"]),
    ("download",
        &["qbittorrent", "transmission", "deluge", "utorrent", "bittorrent", "tixati", "idman", "fdm", "jdownloader", "motrix", "neatdm", "aria2"],
        &[],
        &["qbittorrent", "utorrent", "bittorrent", "transmission", "deluge", "tixati", "jdownloader", "motrix", "free download manager", "internet download manager"]),
    ("folder",
        &["explorer", "files", "onecommander", "dopus", "totalcmd", "totalcmd64", "freecommander", "q-dir", "xyplorer", "doublecmd", "everything", "listary", "filezilla", "winscp", "cyberduck", "wiztree", "windirstat", "treesize", "7zfm", "winrar", "peazip", "nanazip", "localsend", "dropbox", "onedrive"],
        &["explorer", "files", "everything", "winrar", "7zfm", "winscp"],
        &["file explorer", "onecommander", "directory opus", "totalcmd", "freecommander", "xyplorer", "doublecmd", "filezilla", "cyberduck", "wiztree", "windirstat", "treesize", "peazip", "nanazip", "localsend", "dropbox", "onedrive", "google drive"]),
    ("sports_esports",
        &["steam", "steamwebhelper", "epicgameslauncher", "galaxyclient", "battlenet", "battle.net", "eadesktop", "upc", "riotclientux", "riotclientservices", "xbox", "xboxpcapp", "playnite", "heroic", "prismlauncher", "modrinth", "multimc", "curseforge", "overwolf", "wemod", "retroarch", "dolphin", "pcsx2", "rpcs3", "ryujinx", "yuzu", "cemu", "ppsspp", "bluestacks", "hd-player", "dnplayer", "minecraft", "leagueclient", "valorant", "cs2", "csgo", "dota2", "overwatch", "r5apex", "fortnite", "genshinimpact", "yuanshen", "starrail", "zenlesszonezero", "robloxplayerbeta", "roblox", "gta5", "cyberpunk2077", "eldenring", "bg3", "hollow_knight", "terraria", "stardew", "osu", "osu!", "warframe", "destiny2", "rocketleague", "pathofexile", "wow", "ffxiv", "tslgame", "rainbowsix", "helldivers2", "deadlock", "factorio", "rimworld", "palworld", "ts4"],
        &["steam", "xbox", "valorant", "cs2", "csgo", "dota2", "osu", "wow", "bg3", "gta5"],
        &["steam", "epicgames", "epic games", "battle.net", "battlenet", "riotclient", "playnite", "prismlauncher", "modrinth", "curseforge", "overwolf", "retroarch", "bluestacks", "minecraft", "league of legends", "leagueclient", "valorant", "overwatch", "fortnite", "genshin", "starrail", "honkai", "zenless", "wuthering", "roblox", "cyberpunk", "eldenring", "elden ring", "baldur", "terraria", "stardew", "warframe", "destiny", "rocketleague", "pathofexile", "final fantasy", "marvel-win64", "helldivers", "factorio", "rimworld", "palworld", "civilization", "game"]),
    ("edit_note",
        &["obsidian", "notion", "onenote", "logseq", "joplin", "anytype", "appflowy", "capacities", "evernote", "simplenote", "typora", "marktext", "zettlr", "notepad", "notepad++", "stickynotes", "ticktick", "todoist", "anki", "zotero", "scrivener"],
        &["obsidian", "notion", "onenote", "notepad", "anki", "zotero"],
        &["obsidian", "notion", "onenote", "logseq", "joplin", "anytype", "appflowy", "evernote", "simplenote", "standard notes", "typora", "marktext", "notepad", "sticky notes", "stickynotes", "ticktick", "todoist"]),
    ("description",
        &["winword", "excel", "powerpnt", "msaccess", "mspub", "visio", "soffice", "swriter", "scalc", "simpress", "wps", "et", "wpp", "desktopeditors", "acrobat", "acrord32", "sumatrapdf", "foxitpdfreader", "foxitreader", "pdfxedit", "okular", "calibre", "kindle", "draw.io"],
        &["word", "excel", "powerpoint", "acrobat", "calibre", "kindle"],
        &["winword", "libreoffice", "onlyoffice", "wps office", "sumatrapdf", "foxit", "pdf-xchange", "pdfxedit", "microsoft word", "microsoft excel", "powerpoint", "draw.io", "diagrams.net"]),
    ("palette",
        &["figma", "photoshop", "illustrator", "indesign", "lightroom", "gimp", "krita", "inkscape", "paintdotnet", "mspaint", "aseprite", "clipstudiopaint", "coreldrw", "canva", "blender", "maya", "3dsmax", "zbrush", "acad", "fusion360", "sldworks", "freecad", "sketchup", "kicad", "pureref"],
        &["figma", "gimp", "krita", "blender", "maya", "canva", "mspaint"],
        &["photoshop", "illustrator", "indesign", "lightroom", "affinity", "inkscape", "paint.net", "paintdotnet", "aseprite", "clip studio", "clipstudiopaint", "coreldraw", "cinema 4d", "autocad", "fusion 360", "fusion360", "solidworks", "freecad", "sketchup", "kicad", "pureref"]),
    ("photo_library",
        &["photos", "imageglass", "i_view64", "i_view32", "xnviewmp", "xnview", "nomacs", "honeyview", "fsviewer", "quicklook"],
        &[],
        &["microsoft.photos", "imageglass", "irfanview", "xnview", "honeyview", "faststone", "quicklook", "photos"]),
    ("monitor_heart",
        &["taskmgr", "perfmon", "procexp", "procexp64", "systeminformer", "processhacker", "hwinfo64", "hwinfo32", "hwmonitor", "cpuz", "gpu-z", "diskinfo64", "diskmark64", "latmon", "speccy"],
        &[],
        &["taskmgr", "task manager", "resource monitor", "process explorer", "process hacker", "system informer", "hwinfo", "hwmonitor", "cpu-z", "gpu-z", "crystaldisk", "core temp"]),
    ("shield",
        &["bitwarden", "1password", "keepass", "keepassxc", "dashlane", "nordpass", "enpass", "tailscale", "wireguard", "mullvad-vpn", "protonvpn", "nordvpn", "surfshark", "expressvpn", "openvpn", "clash", "v2rayn", "nekoray", "flclash", "hiddify", "sechealthui", "mbam", "glasswire", "simplewall"],
        &[],
        &["bitwarden", "1password", "keepass", "proton pass", "dashlane", "nordpass", "tailscale", "wireguard", "mullvad", "protonvpn", "proton vpn", "nordvpn", "surfshark", "expressvpn", "openvpn", "cloudflare warp", "v2rayn", "nekoray", "flclash", "hiddify", "windows security", "defender", "malwarebytes", "glasswire"]),
    ("calculate", &["calc", "calculator", "calculatorapp", "speedcrunch", "qalculate", "geogebra"], &[], &["calculator", "speedcrunch", "qalculate", "geogebra"]),
    ("shopping_bag", &["winstore.app"], &[], &["microsoft store", "winstore"]),
    ("computer",
        &["vmware", "virtualbox", "virtualboxvm", "vmconnect", "virtmgmt", "qemu", "parsec", "parsecd", "moonlight", "rustdesk", "anydesk", "teamviewer", "mstsc", "vncviewer"],
        &[],
        &["vmware", "virtualbox", "hyper-v", "parsec", "moonlight", "rustdesk", "anydesk", "teamviewer", "remote desktop", "vnc"]),
    ("settings",
        &["systemsettings", "settings", "control", "regedit", "mmc", "powertoys", "windhawk", "winaerotweaker", "autohotkey", "wallpaper32", "wallpaper64", "fancontrol", "msiafterburner", "signalrgb", "openrgb", "lghub", "armourycrate", "icue", "displayfusion", "monitorian", "rufus", "ventoy"],
        &[],
        &["systemsettings", "settings", "control panel", "regedit", "powertoys", "windhawk", "winaero", "autohotkey", "wallpaper engine", "fancontrol", "afterburner", "signalrgb", "openrgb", "lghub", "razer", "armoury crate", "nzxt cam", "displayfusion", "twinkle tray", "monitorian", "rufus", "ventoy"]),
];

fn match_stem(stem: &str) -> Option<&'static str> {
    if stem.is_empty() {
        return None;
    }
    for &(icon, exact, tokens, substrings) in CATEGORY_RULES {
        if exact.iter().any(|e| stem.eq_ignore_ascii_case(e)) {
            return Some(icon);
        }
        if !tokens.is_empty()
            && stem
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| !t.is_empty())
                .any(|tok| tokens.iter().any(|target| tok.eq_ignore_ascii_case(target)))
        {
            return Some(icon);
        }
        if substrings.iter().any(|sub| contains_ascii_ci(stem, sub)) {
            return Some(icon);
        }
    }
    None
}

fn match_category_text(raw: &str) -> Option<&'static str> {
    match_stem(normalize_app_stem(raw))
}

/// Maps a Windows process name to an upstream Caelestia Material Symbols Rounded icon ligature.
pub fn app_category_icon(process_name: &str) -> &'static str {
    match_category_text(process_name).unwrap_or("desktop_windows")
}

/// Maps a window using its process name, title, and Win32 class name.
/// Inspects the title for generic host processes (e.g. `ApplicationFrameHost` for UWP apps,
/// `javaw` for Minecraft, `electron`) or when the process name is unrecognized.
pub fn window_category_icon(process_name: &str, title: &str, class_name: &str) -> &'static str {
    let stem = normalize_app_stem(process_name);
    if is_generic_host_process(stem) {
        return match_category_text(title)
            .or_else(|| match_category_text(class_name))
            .unwrap_or("desktop_windows");
    }
    match_stem(stem)
        .or_else(|| match_category_text(title))
        .or_else(|| match_category_text(class_name))
        .unwrap_or("desktop_windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_fullscreen_window_does_not_hide_the_active_workspace() {
        let mut state = MotionWmState::default();
        for (visibility, expected) in [(Some(false), false), (Some(true), true), (None, true)] {
            let mut window = serde_json::json!({"type":"window", "state":{"type":"fullscreen"}});
            if let Some(visible) = visibility {
                window["isVisible"] = visible.into();
            }
            let response = serde_json::json!({"data":{"monitors":[{
                "deviceName":"primary", "children":[
                    {"type":"workspace", "name":"1", "isDisplayed":false},
                    {"type":"workspace", "name":"2", "isDisplayed":true, "children":[
                        {"type":"window", "state":{"type":"tiling"}, "hasFocus":true},
                        window
                    ]}
                ]
            }]}});
            assert!(state.apply_monitors_query(&response.to_string()));
            let monitor = &state.monitors["primary"];
            assert_eq!(monitor.active_workspace_idx, 1);
            assert_eq!(monitor.has_fullscreen, expected);
        }
    }

    #[test]
    fn parses_a_monitors_payload() {
        let sample = r#"{
          "messageType": "client_response",
          "data": {
            "monitors": [
              {
                "type": "monitor",
                "deviceName": "\\\\.\\DISPLAY2",
                "hasFocus": false,
                "children": [
                  {
                    "type": "workspace", "id": "w4", "name": "4", "displayName": "1",
                    "isDisplayed": true, "hasFocus": false,
                    "children": [
                      {"type":"window","id":"win1","handle":134350,"title":"Linkin Park","processName":"Spotify","className":"Chrome_WidgetWin_1","hasFocus":false,"state":{"type":"tiling"}}
                    ]
                  },
                  {
                    "type": "workspace", "id": "w5", "name": "5", "displayName": "2",
                    "isDisplayed": false, "hasFocus": false, "children": []
                  }
                ]
              },
              {
                "type": "monitor",
                "deviceName": "\\\\.\\DISPLAY1",
                "hasFocus": true,
                "children": [
                  {
                    "type": "workspace", "id": "w7", "name": "7", "displayName": "4",
                    "isDisplayed": true, "hasFocus": true,
                    "children": [
                      {"type":"window","id":"win2","handle":16056732,"title":"bar","processName":"T3 Code (Beta)","className":"Chrome_WidgetWin_1","hasFocus":true,"state":{"type":"tiling"}}
                    ]
                  },
                  {
                    "type": "workspace", "id": "w1", "name": "1", "displayName": "1",
                    "isDisplayed": false, "hasFocus": false, "children": []
                  }
                ]
              }
            ]
          }
        }"#;
        let mut st = MotionWmState::default();
        assert!(st.apply_monitors_query(sample));
        assert!(st.connected);
        let d1 = &st.monitors["\\\\.\\DISPLAY1"];
        assert_eq!(d1.workspaces.len(), 2);
        assert_eq!(d1.workspaces[0].display_name, "1");
        assert_eq!(d1.workspaces[1].display_name, "4");
        assert_eq!(d1.active_workspace_idx, 1);
        assert_eq!(st.focused_window.as_ref().unwrap().process_name, "T3 Code (Beta)");
        assert_eq!(d1.workspaces[1].windows.len(), 1);
        assert_eq!(d1.workspaces[1].app_icons(5), vec!["code"]);
    }

    #[test]
    fn detects_popular_windows_apps_and_avoids_false_positives() {
        let cases = [
            // Code & dev
            ("Code.exe", "code"),
            ("Cursor", "code"),
            ("Windsurf.exe", "code"),
            ("devenv.exe", "code"),
            ("idea64.exe", "code"),
            ("rustrover64.exe", "code"),
            ("Postman.exe", "code"),
            ("Docker Desktop", "code"),
            ("GitHubDesktop.exe", "code"),
            ("DBeaver.exe", "code"),
            ("T3 Code (Beta)", "code"),
            // Terminals
            ("WindowsTerminal.exe", "terminal"),
            ("wt.exe", "terminal"),
            ("pwsh.exe", "terminal"),
            ("cmd.exe", "terminal"),
            ("wezterm-gui.exe", "terminal"),
            ("alacritty.exe", "terminal"),
            ("ghostty.exe", "terminal"),
            ("MobaXterm.exe", "terminal"),
            // Browsers
            ("chrome.exe", "web"),
            ("msedge.exe", "web"),
            ("firefox.exe", "web"),
            ("brave.exe", "web"),
            ("opera_gx.exe", "web"),
            ("vivaldi.exe", "web"),
            ("zen.exe", "web"),
            ("Arc.exe", "web"),
            // Music & audio
            ("Spotify.exe", "music_note"),
            ("AppleMusic.exe", "music_note"),
            ("foobar2000.exe", "music_note"),
            ("FL64.exe", "music_note"),
            ("Audacity.exe", "music_note"),
            // Video players & editors
            ("vlc.exe", "movie"),
            ("mpv.exe", "movie"),
            ("PotPlayerMini64.exe", "movie"),
            ("Stremio.exe", "movie"),
            ("obs64.exe", "videocam"),
            ("Resolve.exe", "videocam"),
            ("ShareX.exe", "videocam"),
            ("Zoom.exe", "videocam"),
            // Chat & AI
            ("Discord.exe", "forum"),
            ("Vesktop.exe", "forum"),
            ("Telegram.exe", "forum"),
            ("WhatsApp.exe", "forum"),
            ("Zalo.exe", "forum"),
            ("Slack.exe", "forum"),
            ("ms-teams.exe", "forum"),
            ("ChatGPT.exe", "chat"),
            ("Claude.exe", "chat"),
            ("LM Studio.exe", "chat"),
            // Mail, calendar, clock, weather
            ("olk.exe", "mail"),
            ("OUTLOOK.EXE", "mail"),
            ("thunderbird.exe", "mail"),
            ("Notion Calendar", "calendar_month"),
            // Downloads & files
            ("qbittorrent.exe", "download"),
            ("IDMan.exe", "download"),
            ("explorer.exe", "folder"),
            ("Everything.exe", "folder"),
            ("7zFM.exe", "folder"),
            ("WinRAR.exe", "folder"),
            ("LocalSend.exe", "folder"),
            // Games & launchers
            ("steam.exe", "sports_esports"),
            ("EpicGamesLauncher.exe", "sports_esports"),
            ("RiotClientUx.exe", "sports_esports"),
            ("VALORANT-Win64-Shipping.exe", "sports_esports"),
            ("LeagueClient.exe", "sports_esports"),
            ("cs2.exe", "sports_esports"),
            ("GenshinImpact.exe", "sports_esports"),
            ("RobloxPlayerBeta.exe", "sports_esports"),
            ("osu!.exe", "sports_esports"),
            // Notes, office, design, photos
            ("Obsidian.exe", "edit_note"),
            ("Notion.exe", "edit_note"),
            ("notepad++.exe", "edit_note"),
            ("WINWORD.EXE", "description"),
            ("EXCEL.EXE", "description"),
            ("SumatraPDF.exe", "description"),
            ("Figma.exe", "palette"),
            ("Photoshop.exe", "palette"),
            ("blender.exe", "palette"),
            ("krita.exe", "palette"),
            ("ImageGlass.exe", "photo_library"),
            // System, monitor, security, calc, store, remote
            ("SystemSettings.exe", "settings"),
            ("PowerToys.exe", "settings"),
            ("MSIAfterburner.exe", "settings"),
            ("Taskmgr.exe", "monitor_heart"),
            ("HWiNFO64.exe", "monitor_heart"),
            ("Bitwarden.exe", "shield"),
            ("1Password.exe", "shield"),
            ("Tailscale.exe", "shield"),
            ("v2rayN.exe", "shield"),
            ("CalculatorApp.exe", "calculate"),
            ("WinStore.App.exe", "shopping_bag"),
            ("vmware.exe", "computer"),
            ("RustDesk.exe", "computer"),
            ("mstsc.exe", "computer"),
            // False-positive guards & unknown fallback
            ("SearchHost.exe", "desktop_windows"),
            ("InternetFoo.exe", "desktop_windows"),
            ("RandomUnknownApp.exe", "desktop_windows"),
        ];
        for (proc, expected) in cases {
            assert_eq!(app_category_icon(proc), expected, "process={proc}");
        }
    }

    #[test]
    fn disambiguates_generic_host_windows_by_title() {
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "Settings", "ApplicationFrameWindow"), "settings");
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "Calculator", "ApplicationFrameWindow"), "calculate");
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "Photos", "ApplicationFrameWindow"), "photo_library");
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "Microsoft Store", "ApplicationFrameWindow"), "shopping_bag");
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "Clock", "ApplicationFrameWindow"), "alarm");
        assert_eq!(window_category_icon("ApplicationFrameHost.exe", "WhatsApp", "ApplicationFrameWindow"), "forum");
        assert_eq!(window_category_icon("javaw.exe", "Minecraft 1.21.4", "GLFW30"), "sports_esports");
        assert_eq!(window_category_icon("electron.exe", "Discord - #general", "Chrome_WidgetWin_1"), "forum");
        // Normal browser stays "web" even if the active tab title mentions Spotify or Settings.
        assert_eq!(window_category_icon("chrome.exe", "Spotify - Web Player", "Chrome_WidgetWin_1"), "web");
    }

    #[test]
    fn tolerates_null_and_wrong_typed_fields_in_monitors_payload() {
        let json = r#"{
            "data": {
                "monitors": [{
                    "deviceName": "\\\\.\\DISPLAY1",
                    "hasFocus": true,
                    "children": [{
                        "type": "workspace",
                        "name": "1",
                        "displayName": null,
                        "isDisplayed": true,
                        "hasFocus": true,
                        "children": [{
                            "type": "window",
                            "id": "w1",
                            "handle": "0x1234",
                            "title": null,
                            "processName": "chrome",
                            "state": null,
                            "children": null
                        }]
                    }]
                }]
            }
        }"#;
        let mut s = MotionWmState::default();
        assert!(s.apply_monitors_query(json));
        let mon = s.monitors.get("\\\\.\\DISPLAY1").expect("monitor parsed despite null fields");
        assert_eq!(mon.workspaces.len(), 1);
        assert_eq!(mon.workspaces[0].windows.len(), 1);
        assert_eq!(mon.workspaces[0].windows[0].process_name, "chrome");
    }
}

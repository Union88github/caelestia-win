<div align="center">

# Caelestia Win

**A native Windows 11 sidebar and dashboard, inspired by [Caelestia Shell](https://github.com/caelestia-dots/shell).**

[![Windows build](https://github.com/braces157/caelestia-win/actions/workflows/windows.yml/badge.svg)](https://github.com/braces157/caelestia-win/actions/workflows/windows.yml)
[![Latest release](https://img.shields.io/github/v/release/braces157/caelestia-win?color=c9b3f5&label=Windows%20x64)](https://github.com/braces157/caelestia-win/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-a8d8c2)](LICENSE)

[**Download for Windows x64**](https://github.com/braces157/caelestia-win/releases/latest/download/caelestia-win-x64.zip) · [Start with Windows](#start-with-windows) · [Customize](#customize) · [Build](#build-from-source)

![Caelestia Win sidebar and dashboard cycling through the overview, media player, performance graphs and five-day forecast](docs/media/dashboard.gif)

<sub>Rendered by the app with sample data. The sidebar and dashboard are shown together for the demo.</sub>

</div>

Move the pointer to the top center of your screen to see your calendar, now playing, weather and system meters. Hover over the left bar for audio controls, network details or a window preview. With MotionWM running, you can also switch workspaces from the bar.

- **Across monitors** — Choose a full or compact layout, reorder modules, and adjust the width and frame on each display.
- **Media and system controls** — Control and seek playback, pick the output device, adjust volume, mute the microphone, and keep the PC awake. A visualizer moves with the sound, and lyrics follow the song.
- **Networks and devices** — Pick a saved Wi-Fi network or connect a Bluetooth headset from the bar, with battery levels where devices report them.
- **Notification center** — Notifications grouped by app, with quick toggles for Wi-Fi, Bluetooth, the microphone, keep awake, screenshots and settings.
- **Appearance** — Pick a fixed palette or derive one from your wallpaper. Rounded panels slide out of a translucent desktop frame.
- **Settings page** — Change colors, transparency and bar modules from the dashboard, without editing a file.
- **Native rendering** — Rust, Direct2D, DirectWrite and Windows Composition. Fonts and icons ship inside the executable.

<details>
<summary><b>More screenshots</b> · Light theme, quick controls and notifications</summary>

![Light dashboard](docs/media/light.png)

| Quick controls | Notification center |
| :---: | :---: |
| ![Volume and microphone controls](docs/media/audio.png)<br>![Wi-Fi network details](docs/media/network.png) | ![Notification center with sample messages](docs/media/notifications.png) |

</details>

## Install

1. Download the [Windows x64 ZIP](https://github.com/braces157/caelestia-win/releases/latest/download/caelestia-win-x64.zip) and extract the entire folder to a permanent location.
2. Run **`caelestia-shell.exe`**. Windows 11 and a Direct3D 11-capable graphics adapter are required. MotionWM is optional.
3. Press **Alt + Shift + D** to open the dashboard. The shell reserves space around the desktop. Run `.\caelestia-shell.exe --no-appbar` for an overlay without reserving space.

The portable build is unsigned. The [release page](https://github.com/braces157/caelestia-win/releases/latest) includes a SHA-256 checksum. Weather uses automatic IP-based location by default. See [Weather, lyrics and privacy](#weather-lyrics-and-privacy) for the opt-out settings.

## Start with Windows

Turn on **Start with Windows** in the Settings page (click your avatar on the dashboard), or run from PowerShell in the extracted folder:

```powershell
.\caelestia-shell.exe --install-startup
.\caelestia-shell.exe --startup-status
```

Caelestia registers a per-user Windows Startup entry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) so it launches at sign-in at normal priority, including on battery, and appears in Task Manager's Startup apps. It leaves other bars and their startup settings alone. Enable it again if you move the folder.

To disable automatic startup, turn off the switch in Settings or run `.\caelestia-shell.exe --uninstall-startup`. This leaves the current session running. (If you upgraded from v0.2.0 or earlier and previously ran `install-startup.ps1`, you can also delete the old `Caelestia Win - ...` task in Task Scheduler.)

## Controls

| Action | Shortcut or gesture |
| --- | --- |
| Dashboard | **Alt + Shift + D**, click the logo or clock, or hover at the top center |
| Notification center | **Alt + Shift + N** or right-click the clock |
| Session menu | **Alt + Shift + P** or click the power icon |
| Switch MotionWM workspaces | Click a workspace or scroll over the workspace list |
| Change volume | Scroll on the upper half of the bar, outside the workspaces |
| Mute or unmute | Right-click the speaker |
| Change display brightness | Scroll on the lower half of the bar, on supported displays |
| Choose speakers or headphones | Hover the speaker icon and click a device |
| Jump within a song | Click the arc around the cover, or the progress bar on the Media page |
| Read the whole song | Click the lyrics on the Media page; click a line to jump to it |
| Turn Wi-Fi or Bluetooth on or off | Hover its icon and use the switch |
| Join a saved network or connect a headset | Click it in the Wi-Fi or Bluetooth popup |
| Switch Windows power mode | Hover the battery icon and pick Saver, Balanced or Performance |
| Change settings | Click your avatar on the dashboard, or Settings in the notification center |
| Keep the PC and screen awake | Use the switch in the session menu or notification center; click the cup on the bar to stop |

The brightness popup also appears when you use the brightness keys or the Windows slider on displays that report changes to Windows.

The session menu includes keep awake, lock, sleep, sign-out, restart and shutdown. Save your work before selecting a power action. Keep awake ends when Caelestia closes.

Choosing an output device moves calls too, unless you picked a separate device for calls in Windows. Seeking works with players that support it.

## Customize

The Settings page (click your avatar on the dashboard) covers the common choices. It writes them into your config file and keeps your comments and layout.

On first launch, Caelestia writes `%APPDATA%\caelestia-win\config.toml`. Edit the existing sections in that file for everything else. If `config.json` is present in the same folder, it takes precedence.

```toml
[appearance]
profile_name = "Alex"
theme = "sakura"
dynamic_wallpaper = false
surface_opacity = 0.95
blur_sigma_dp = 22.0

[bar]
width_dp = 60.0
modules = ["logo", "workspaces", "spacer", "active_window", "spacer", "tray", "clock", "status_icons", "power"]
clock_24h = true

[interaction]
hover_dashboard = true
hover_popouts = true
hover_close_delay_ms = 280
hide_on_fullscreen = true
```

- **Themes** — Choose `caelestia`, `sakura` or `light`. Set `dynamic_wallpaper = true` for a wallpaper-derived dark palette.
- **Transparency** — `surface_opacity` sets how solid the border and popups are, and `layer_opacity` the pills and cards on them. `blur_sigma_dp = 0` swaps the frosted glass for plain see-through.
- **Portrait** — Place a square `profile.png` beside the config and restart. Without a picture the profile card shows a moon.
- **Displays** — Edit the generated `monitors` entries. The default for `DISPLAY2` is a compact bar. Set `compact = false` to use the full layout.
- **MotionWM** — Workspaces come from MotionWM's `[bar_compat]` server at `ws://127.0.0.1:6123`; change the address under `[motionwm]`. MotionWM already leaves Caelestia's windows alone. GlazeWM speaks the same protocol, so it works too.
- **Reloading** — Layout and theme changes reload on save. Restart for changes to the portrait, weather provider settings or MotionWM connection.

See the [configuration definitions and defaults](crates/caelestia-core/src/config.rs) for the complete field list.

### Weather, lyrics and privacy

Weather uses [ipwho.is](https://ipwho.is/) to estimate your location and sends coordinates to [Open-Meteo](https://open-meteo.com/) for the forecast. For a manual location, set `auto_location = false` and supply `latitude`, `longitude` and `city` under `[weather]`. To disable weather requests entirely, use the following setting before starting the app.

```toml
[weather]
enabled = false
```

While the Media page is open, Caelestia asks [LRCLIB](https://lrclib.net/) for lyrics, sending the song's title, artist and album. Turn this off on the Settings page, or with:

```toml
[media]
lyrics = false
```

The visualizer reads your PC's sound output only while the Media page shows a playing song, and nothing is recorded or sent. Windows lists nearby Wi-Fi networks only to apps allowed to use your location.

The window preview captures the focused window locally. Notifications depend on Windows granting listener access. Check previews, titles, locations and notifications before sharing a screenshot.

## Troubleshooting

- **No bar on one monitor?** Exit fullscreen or set `hide_on_fullscreen = false`. Check that the monitor is enabled in the config.
- **Two bars appear after sign-in?** Check the startup settings of any other bar you have installed.
- **No media controls or notifications?** Use an app that exposes a Windows media session. Notification access varies by Windows installation.
- **Updating or removing Caelestia?** Disable startup first if removing it. End `caelestia-shell.exe` in Task Manager, then replace or remove the extracted folder. Settings stay in `%APPDATA%\caelestia-win`.

## Build from source

Install [Rust stable for Windows](https://rustup.rs/) and [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) with Desktop development with C++ and the Windows SDK.

```powershell
git clone https://github.com/braces157/caelestia-win.git
cd caelestia-win
cargo test --workspace --locked
cargo build --release --locked
.\target\release\caelestia-shell.exe
```

The [core crate](crates/caelestia-core) handles layout, color, animation and state. The [shell crate](crates/caelestia-shell) connects Windows services to the renderer. See [Contributing](CONTRIBUTING.md) for visual checks and demo generation.

## Credits and license

Caelestia Win is an independent Windows project inspired by [Caelestia](https://github.com/caelestia-dots/shell). Original code is [MIT licensed](LICENSE). See [third-party notices](THIRD_PARTY.md) for the fonts, Material Symbols, color utilities, weather and lyrics attribution.

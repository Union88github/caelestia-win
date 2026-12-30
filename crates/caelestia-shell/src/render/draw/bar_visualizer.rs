//! Customizable 60 FPS Direct2D 1.1 bar audio visualizer renderer.
//! Supports 8 distinct styles, 6 color modes, 3 reactivity feels, peak-hold caps,
//! beat-reactive bass pulses, and both horizontal (top/bottom) and vertical (left/right) bars.

use std::f32::consts::TAU;
use std::sync::{Arc, Weak};

use caelestia_core::color::{extract_seed_from_rgba, Hct};
use caelestia_core::config::{VisualizerColor, VisualizerReactivity, VisualizerStyle};
use caelestia_core::state::SharedBitmap;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_BEZIER_SEGMENT, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
};
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;

use super::*;

pub const MAX_VIZ_BARS: usize = 24;

/// Per-host (or Settings Hub live preview) animation & ballistics state.
/// Fixed-size stack struct: zero heap allocations per frame.
#[derive(Clone, Debug)]
pub struct VizAnimState {
    pub levels: [f32; MAX_VIZ_BARS],
    pub slow: [f32; MAX_VIZ_BARS],
    pub peaks: [f32; MAX_VIZ_BARS],
    peak_hold_s: [f32; MAX_VIZ_BARS],
    prev_bass: f32,
    pub beat_pulse: f32,
    pub phase: f32,
    pub silence_secs: f32,
    album_art: Weak<BitmapSource>,
    pub album_accent: Option<Rgba>,
}

impl Default for VizAnimState {
    fn default() -> Self {
        Self {
            levels: [0.0; MAX_VIZ_BARS],
            slow: [0.0; MAX_VIZ_BARS],
            peaks: [0.0; MAX_VIZ_BARS],
            peak_hold_s: [0.0; MAX_VIZ_BARS],
            prev_bass: 0.0,
            beat_pulse: 0.0,
            phase: 0.0,
            silence_secs: 99.0,
            album_art: Weak::new(),
            album_accent: None,
        }
    }
}

struct ReactivityParams {
    floor_gate: f32,
    gamma: f32,
    tau_up: f32,
    tau_down: f32,
    peak_hold: f32,
    peak_fall: f32,
    beat_gain: f32,
}

fn reactivity_params(r: VisualizerReactivity) -> ReactivityParams {
    match r {
        VisualizerReactivity::Calm => ReactivityParams {
            floor_gate: 0.10,
            gamma: 1.55,
            tau_up: 0.045,
            tau_down: 0.160,
            peak_hold: 0.42,
            peak_fall: 0.90,
            beat_gain: 0.10,
        },
        VisualizerReactivity::Balanced => ReactivityParams {
            floor_gate: 0.12,
            gamma: 1.90,
            tau_up: 0.022,
            tau_down: 0.095,
            peak_hold: 0.30,
            peak_fall: 1.35,
            beat_gain: 0.18,
        },
        VisualizerReactivity::Punchy => ReactivityParams {
            floor_gate: 0.15,
            gamma: 2.35,
            tau_up: 0.010,
            tau_down: 0.055,
            peak_hold: 0.22,
            peak_fall: 1.95,
            beat_gain: 0.28,
        },
    }
}

impl VizAnimState {
    pub fn reset(&mut self) {
        self.levels.fill(0.0);
        self.slow.fill(0.0);
        self.peaks.fill(0.0);
        self.peak_hold_s.fill(0.0);
        self.prev_bass = 0.0;
        self.beat_pulse = 0.0;
        self.silence_secs = 99.0;
    }

    /// True if recent audio has been active (used for `viz_hide_when_silent` hysteresis).
    pub fn is_audible(&self) -> bool {
        self.silence_secs < 1.35 || self.levels.iter().any(|&v| v > 0.015)
    }

    /// True once every bar, peak, and pulse has settled cleanly to zero.
    pub fn is_settled_silent(&self) -> bool {
        self.beat_pulse < 0.005
            && self.levels.iter().all(|&v| v < 0.004)
            && self.slow.iter().all(|&v| v < 0.004)
            && self.peaks.iter().all(|&v| v < 0.004)
    }

    fn sync_album_accent(&mut self, album_art: Option<&SharedBitmap>) {
        match album_art {
            Some(bmp) => {
                // Holding a `Weak` keeps the allocation reserved, preventing pointer-reuse ABA bugs.
                if !std::ptr::eq(self.album_art.as_ptr(), Arc::as_ptr(bmp)) {
                    self.album_art = Arc::downgrade(bmp);
                    self.album_accent = extract_vibrant_album_color(bmp);
                }
            }
            None => {
                if self.album_art.strong_count() > 0 || self.album_accent.is_some() {
                    self.album_art = Weak::new();
                    self.album_accent = None;
                }
            }
        }
    }

    /// Advances visualizer physics from live FFT bands (`spectrum`).
    pub fn step(
        &mut self,
        spectrum: &[f32],
        dt: f32,
        bar_count: usize,
        reactivity: VisualizerReactivity,
        sensitivity: f32,
        active: bool,
        album_art: Option<&SharedBitmap>,
    ) {
        let dt = dt.clamp(0.001, 0.08);
        let n = bar_count.clamp(4, MAX_VIZ_BARS);
        let sens = if sensitivity.is_finite() { sensitivity.clamp(0.5, 2.0) } else { 1.0 };
        self.sync_album_accent(album_art);
        self.phase = (self.phase + dt * 3.2) % TAU;

        let rp = reactivity_params(reactivity);
        let mut targets = [0.0f32; MAX_VIZ_BARS];
        let mut max_raw = 0.0f32;
        let mut bass_now = 0.0f32;

        if active && !spectrum.is_empty() {
            let len = spectrum.len();
            // Compute low-band energy (lowest ~25% of spectrum) for beat-flux detection.
            let bass_n = (len / 4).max(1);
            for &v in &spectrum[..bass_n] {
                if v.is_finite() {
                    bass_now += v.clamp(0.0, 1.0);
                }
            }
            bass_now /= bass_n as f32;

            let flux = (bass_now - self.prev_bass).max(0.0);
            if flux > 0.08 {
                self.beat_pulse = (self.beat_pulse + flux * 2.8).min(1.0);
            }
            self.prev_bass = bass_now;

            let denom = (n.saturating_sub(1)).max(1) as f32;
            for (i, slot) in targets.iter_mut().enumerate().take(n) {
                let lo = (i * len) / n;
                let hi = (((i + 1) * len) / n).max(lo + 1).min(len);
                let mut peak = 0.0f32;
                let mut sq_sum = 0.0f32;
                let mut count = 0usize;
                for &v in &spectrum[lo..hi] {
                    if v.is_finite() {
                        let c = v.clamp(0.0, 1.0);
                        peak = peak.max(c);
                        sq_sum += c * c;
                        count += 1;
                    }
                }
                let rms = if count > 0 { (sq_sum / count as f32).sqrt() } else { 0.0 };
                let combined = 0.55 * peak + 0.45 * rms;
                max_raw = max_raw.max(combined);

                // Subtle treble tilt so snares/vocals/hi-hats balance naturally against bass.
                let frac = i as f32 / denom;
                let tilt = 0.94 + 0.34 * frac;
                let boosted = combined * tilt * sens;
                let gated = ((boosted - rp.floor_gate) / (1.0 - rp.floor_gate).max(0.05)).clamp(0.0, 1.0);
                let shaped = gated.powf(rp.gamma);
                // Add crisp transient kick to low/mid bars on bass onset.
                let beat_weight = (1.0 - frac * 0.65).max(0.15);
                *slot = (shaped + flux * rp.beat_gain * beat_weight * sens).clamp(0.0, 1.0);
            }
        } else {
            self.prev_bass = 0.0;
        }

        if max_raw > 0.035 && active {
            self.silence_secs = 0.0;
        } else {
            self.silence_secs = (self.silence_secs + dt).min(99.0);
        }

        self.apply_ballistics(&targets, dt, n, &rp);
    }

    /// Drives the Settings Hub live preview hero: uses live system audio when playing,
    /// or a crisp synthetic beat wave when silent so users immediately see each style move.
    pub fn step_preview(
        &mut self,
        spectrum: &[f32],
        dt: f32,
        bar_count: usize,
        reactivity: VisualizerReactivity,
        sensitivity: f32,
        album_art: Option<&SharedBitmap>,
    ) {
        let has_live = spectrum.iter().any(|&v| v.is_finite() && v > 0.04);
        if has_live {
            self.step(spectrum, dt, bar_count, reactivity, sensitivity, true, album_art);
            return;
        }
        let dt = dt.clamp(0.001, 0.08);
        let n = bar_count.clamp(4, MAX_VIZ_BARS);
        let sens = if sensitivity.is_finite() { sensitivity.clamp(0.5, 2.0) } else { 1.0 };
        self.sync_album_accent(album_art);
        self.phase = (self.phase + dt * 3.8) % TAU;

        let rp = reactivity_params(reactivity);
        let mut synth = [0.0f32; MAX_VIZ_BARS];
        fill_synthetic_wave(self.phase, n, sens, &mut synth);

        // Synthetic kick pulse on beat crests.
        let kick = ((self.phase * 2.0).sin().max(0.0)).powf(3.0);
        if kick > 0.65 && self.prev_bass <= 0.65 {
            self.beat_pulse = (self.beat_pulse + 0.72).min(1.0);
        }
        self.prev_bass = kick;
        self.silence_secs = 0.0;
        self.apply_ballistics(&synth, dt, n, &rp);
    }

    fn apply_ballistics(
        &mut self,
        targets: &[f32; MAX_VIZ_BARS],
        dt: f32,
        n: usize,
        rp: &ReactivityParams,
    ) {
        let alpha_up = 1.0 - (-dt / rp.tau_up).exp();
        let alpha_down = 1.0 - (-dt / rp.tau_down).exp();
        let alpha_slow_up = 1.0 - (-dt / 0.08).exp();
        let alpha_slow_down = 1.0 - (-dt / 0.28).exp();

        self.beat_pulse *= (-dt / 0.22).exp();
        if self.beat_pulse < 0.003 {
            self.beat_pulse = 0.0;
        }

        for i in 0..MAX_VIZ_BARS {
            let tgt = if i < n { targets[i] } else { 0.0 };
            let cur = self.levels[i];
            let alpha = if tgt > cur { alpha_up } else { alpha_down };
            let next = cur + (tgt - cur) * alpha;
            self.levels[i] = if next < 0.002 { 0.0 } else { next.min(1.0) };

            let sc = self.slow[i];
            let sa = if self.levels[i] > sc { alpha_slow_up } else { alpha_slow_down };
            let snext = sc + (self.levels[i] - sc) * sa;
            self.slow[i] = if snext < 0.002 { 0.0 } else { snext.min(1.0) };

            if self.levels[i] >= self.peaks[i] {
                self.peaks[i] = self.levels[i];
                self.peak_hold_s[i] = rp.peak_hold;
            } else if self.peak_hold_s[i] > 0.0 {
                self.peak_hold_s[i] = (self.peak_hold_s[i] - dt).max(0.0);
            } else {
                let pnext = (self.peaks[i] - rp.peak_fall * dt).max(self.levels[i]);
                self.peaks[i] = if pnext < 0.002 { 0.0 } else { pnext };
            }
        }
    }
}

/// Generates a crisp static snapshot state for Settings Hub style cards so every card
/// renders via the exact same `draw_bar_visualizer` code path (1-to-1 match with live bar).
pub(crate) fn preview_snapshot_state(bar_count: usize, phase: f32, album_accent: Option<Rgba>) -> VizAnimState {
    let n = bar_count.clamp(4, MAX_VIZ_BARS);
    let mut state = VizAnimState {
        phase,
        beat_pulse: 0.62,
        silence_secs: 0.0,
        album_accent,
        ..Default::default()
    };
    fill_synthetic_wave(phase, n, 1.05, &mut state.levels);
    for i in 0..n {
        state.slow[i] = (state.levels[i] * 0.78 + 0.16).min(0.96);
        state.peaks[i] = (state.levels[i] + 0.16).min(0.98);
    }
    state
}

fn fill_synthetic_wave(phase: f32, n: usize, sensitivity: f32, out: &mut [f32; MAX_VIZ_BARS]) {
    let denom = (n.saturating_sub(1)).max(1) as f32;
    let beat = ((phase * 2.0).sin() * 0.5 + 0.5).powf(2.4);
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let f = i as f32 / denom;
        let bass = (-(f - 0.14).powi(2) * 32.0).exp() * (0.45 + 0.50 * beat);
        let low_mid = (-(f - 0.42).powi(2) * 26.0).exp()
            * (0.38 + 0.52 * ((phase * 1.6 + f * 4.5).sin() * 0.5 + 0.5));
        let high_mid = (-(f - 0.72).powi(2) * 34.0).exp()
            * (0.28 + 0.58 * ((phase * 2.5 + f * 7.5).cos() * 0.5 + 0.5));
        let shimmer = (0.14 + 0.24 * ((phase * 2.1 + i as f32 * 1.15).sin() * 0.5 + 0.5)) * (1.0 - 0.35 * f);
        let raw = (bass + low_mid + high_mid + shimmer) * 0.84 * sensitivity;
        *slot = raw.clamp(0.08, 0.96);
    }
}

fn extract_vibrant_album_color(bmp: &SharedBitmap) -> Option<Rgba> {
    let (width, height, bgra) = (bmp.0, bmp.1, &bmp.2);
    if width == 0 || height == 0 || bgra.len() < 4 {
        return None;
    }
    // Downsample to at most ~256 pixels for <50µs one-time seed extraction per track.
    let total = (width as usize) * (height as usize);
    let stride = (total / 256).max(1);
    let mut rgba = Vec::with_capacity((total / stride + 1) * 4);
    for idx in (0..total).step_by(stride) {
        let o = idx * 4;
        if o + 3 < bgra.len() {
            // Convert BGRA -> RGBA.
            rgba.push(bgra[o + 2]);
            rgba.push(bgra[o + 1]);
            rgba.push(bgra[o]);
            rgba.push(bgra[o + 3]);
        }
    }
    let (seed, _) = extract_seed_from_rgba(&rgba);
    let argb = 0xFF00_0000u32
        | ((seed.r as u32) << 16)
        | ((seed.g as u32) << 8)
        | (seed.b as u32);
    let hct = Hct::from_argb(argb);
    // Lift chroma & tone so the bar visualizer always pops cleanly on dark glass.
    let vibrant = Hct::from(hct.hue, hct.chroma.clamp(42.0, 84.0), 76.0).argb;
    Some(Rgba::from_rgb(
        ((vibrant >> 16) & 0xFF) as u8,
        ((vibrant >> 8) & 0xFF) as u8,
        (vibrant & 0xFF) as u8,
    ))
}

pub(crate) fn viz_color_at(
    mode: VisualizerColor,
    t: f32,
    level: f32,
    pal: &M3DarkPalette,
    album_accent: Option<Rgba>,
) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let lvl = level.clamp(0.0, 1.0);
    match mode {
        VisualizerColor::Theme => mix_rgba(pal.primary, pal.on_primary_container, lvl * 0.24),
        VisualizerColor::Gradient => mix_rgba(mix_rgba(pal.primary, pal.tertiary, t), pal.on_surface, lvl * 0.14),
        VisualizerColor::Spectrum => {
            const STOPS: [Rgba; 6] = [
                Rgba::from_rgb(0xfb, 0x71, 0x85), // coral
                Rgba::from_rgb(0xfb, 0xbf, 0x24), // amber
                Rgba::from_rgb(0x4a, 0xde, 0x80), // mint
                Rgba::from_rgb(0x38, 0xbd, 0xf8), // sky
                Rgba::from_rgb(0x81, 0x8c, 0xf8), // indigo
                Rgba::from_rgb(0xe8, 0x79, 0xf9), // orchid
            ];
            let scaled = t * (STOPS.len() - 1) as f32;
            let idx = (scaled.floor() as usize).min(STOPS.len() - 2);
            mix_rgba(STOPS[idx], STOPS[idx + 1], scaled - idx as f32)
        }
        VisualizerColor::Album => mix_rgba(album_accent.unwrap_or(pal.primary), pal.on_surface, lvl * 0.20),
        VisualizerColor::Heat => {
            const LOW: Rgba = Rgba::from_rgb(0x4a, 0xde, 0x80);
            const MID: Rgba = Rgba::from_rgb(0xfb, 0xbf, 0x24);
            const HIGH: Rgba = Rgba::from_rgb(0xfb, 0x71, 0x85);
            if lvl < 0.55 { mix_rgba(LOW, MID, lvl / 0.55) } else { mix_rgba(MID, HIGH, (lvl - 0.55) / 0.45) }
        }
        VisualizerColor::Mono => pal.on_surface.with_alpha(0.50 + 0.45 * lvl),
    }
}

/// Orientation helper unifying horizontal (`top`/`bottom`) and vertical (`left`/`right`) visualizer layouts.
#[derive(Clone, Copy)]
struct VizAxis {
    area: RectF,
    horiz: bool,
}

impl VizAxis {
    #[inline] fn main_span(self) -> f32 { if self.horiz { self.area.w } else { self.area.h } }
    #[inline] fn cross_span(self) -> f32 { if self.horiz { self.area.h } else { self.area.w } }
    #[inline] fn main_start(self) -> f32 { if self.horiz { self.area.x } else { self.area.y } }
    #[inline] fn cross_start(self) -> f32 { if self.horiz { self.area.y } else { self.area.x } }
    #[inline] fn mid_cross(self) -> f32 { self.cross_start() + self.cross_span() * 0.5 }
    #[inline] fn pt(self, main: f32, cross: f32) -> Vector2 {
        if self.horiz { Vector2::new(main, cross) } else { Vector2::new(cross, main) }
    }
    #[inline] fn rect(self, main: f32, cross: f32, main_len: f32, cross_len: f32) -> RectF {
        if self.horiz { RectF::new(main, cross, main_len, cross_len) } else { RectF::new(cross, main, cross_len, main_len) }
    }
    #[inline] fn spine(self) -> (Vector2, Vector2) {
        let m = self.mid_cross();
        (self.pt(self.main_start(), m), self.pt(self.main_start() + self.main_span(), m))
    }
}

fn fill_glow_bar(dc: &ID2D1DeviceContext, r: RectF, rad: f32, color: Rgba, scale: f32, lvl: f32, glow: bool, glow_thresh: f32, expand: f32, glow_alpha: f32) -> Result<()> {
    if glow && lvl > glow_thresh {
        let e = expand * scale;
        fill_rr(dc, RectF::new(r.x - e * 0.5, r.y - e * 0.5, r.w + e, r.h + e), rad + e * 0.5, color.with_alpha(glow_alpha * lvl))?;
    }
    fill_rr(dc, r, rad, color)
}

fn layout_bars(ax: VizAxis, scale: f32, n: usize, min_pitch: f32, gap_base: f32, bw_min: f32, bw_max: f32) -> (usize, f32, f32, f32) {
    let main = ax.main_span();
    let max_fit = ((main / (min_pitch * scale)).floor() as usize).clamp(4, MAX_VIZ_BARS);
    let count = n.min(max_fit);
    let gap = (gap_base * scale).min(main / (count as f32 * 2.5));
    let bw = ((main - gap * (count - 1) as f32) / count as f32).clamp(bw_min * scale, bw_max * scale);
    let start = ax.main_start() + (main - (bw * count as f32 + gap * (count - 1) as f32)) * 0.5;
    (count, start, bw, gap)
}

/// Shared bar-slot helper: registers `visualizer_rect` when rendering with a live
/// compositor overlay, or falls back to a crisp one-frame render for offscreen exports.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_viz_slot(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    slot: RectF,
    scale: f32,
    horizontal: bool,
    snap: &RenderSnapshot<'_>,
    has_layers: bool,
    visualizer_rect: &mut Option<RectF>,
) -> Result<()> {
    if has_layers {
        *visualizer_rect = Some(slot);
        return Ok(());
    }
    let bar_cfg = &snap.config.bar;
    let st = if snap.spectrum.is_empty() {
        preview_snapshot_state(bar_cfg.viz_bars, 1.15, None)
    } else {
        let mut st = VizAnimState::default();
        st.step(
            snap.spectrum,
            1.0 / 60.0,
            bar_cfg.viz_bars,
            bar_cfg.viz_reactivity_kind(),
            bar_cfg.viz_sensitivity,
            true,
            snap.media.art_bgra.as_ref(),
        );
        st
    };
    draw_bar_visualizer(
        dc,
        cache,
        slot,
        scale,
        horizontal,
        bar_cfg.viz_style_kind(),
        bar_cfg.viz_color_kind(),
        bar_cfg.viz_bars,
        bar_cfg.viz_peak_hold,
        bar_cfg.viz_glow,
        &st,
        snap.palette,
    )
}

/// Renders the chosen visualizer style cleanly inside `bounds` (physical px).
/// Works identically for live bar overlays (`viz_surface`), vertical bars, and Settings Hub previews.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_bar_visualizer(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    bounds: RectF,
    scale: f32,
    horizontal: bool,
    style: VisualizerStyle,
    color_mode: VisualizerColor,
    bar_count: usize,
    peak_hold: bool,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    if !scale.is_finite() || scale <= 0.0 || bounds.w < 4.0 || bounds.h < 4.0 {
        return Ok(());
    }
    let n = bar_count.clamp(4, MAX_VIZ_BARS);
    // Keep crisp breathing padding inside the slot so glow & rounded caps never clip.
    let pad_main = (1.5 * scale).min((if horizontal { bounds.w } else { bounds.h }) * 0.08);
    let pad_cross = (2.0 * scale).min((if horizontal { bounds.h } else { bounds.w }) * 0.12);
    let area = if horizontal {
        RectF::new(
            bounds.x + pad_main,
            bounds.y + pad_cross,
            (bounds.w - pad_main * 2.0).max(2.0),
            (bounds.h - pad_cross * 2.0).max(2.0),
        )
    } else {
        RectF::new(
            bounds.x + pad_cross,
            bounds.y + pad_main,
            (bounds.w - pad_cross * 2.0).max(2.0),
            (bounds.h - pad_main * 2.0).max(2.0),
        )
    };

    let ax = VizAxis { area, horiz: horizontal };
    match style {
        VisualizerStyle::Cava => draw_bars_style(dc, ax, scale, color_mode, n, peak_hold, glow, false, state, pal),
        VisualizerStyle::Mirror => draw_bars_style(dc, ax, scale, color_mode, n, peak_hold, glow, true, state, pal),
        VisualizerStyle::Ribbon => draw_ribbon(dc, cache, ax, scale, color_mode, n, glow, state, pal),
        VisualizerStyle::Led => draw_led(dc, ax, scale, color_mode, n, peak_hold, state, pal),
        VisualizerStyle::Matrix => draw_matrix(dc, ax, scale, color_mode, n, glow, state, pal),
        VisualizerStyle::Dual => draw_dual(dc, cache, ax, scale, color_mode, n, glow, state, pal),
        VisualizerStyle::Pulse => draw_pulse(dc, cache, ax, scale, color_mode, n, glow, state, pal),
        VisualizerStyle::Waveform => draw_waveform(dc, cache, ax, scale, color_mode, n, glow, state, pal),
    }
}

// ============================================================================
// 1 & 2. Classic Cava (Rising Rounded Bars) & Mirror (Center-Out Pills)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_bars_style(
    dc: &ID2D1DeviceContext,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    peak_hold: bool,
    glow: bool,
    mirror: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let cross = ax.cross_span();
    let (count, start, bw, gap) = if mirror {
        layout_bars(ax, scale, n, 3.6, 2.0, 1.8, 4.8)
    } else {
        layout_bars(ax, scale, n, 3.4, 1.8, 1.6, 5.2)
    };
    let min_h = if mirror { (bw * 1.05).min(cross * 0.32) } else { (2.2 * scale).min(cross * 0.25) };
    let cap_thick = (1.7 * scale).clamp(1.2, (2.4 * scale).max(1.2));
    let mid = ax.mid_cross();
    let denom = (count - 1).max(1) as f32;

    for i in 0..count {
        let frac = i as f32 / denom;
        let src_i = if mirror {
            (((frac - 0.5).abs() * 2.0 * (n - 1) as f32).round() as usize).min(n - 1)
        } else {
            sample_index(i, count, n)
        };
        let lvl = state.levels[src_i].clamp(0.0, 1.0);
        let pk = state.peaks[src_i].clamp(lvl, 1.0);
        let col_bar = viz_color_at(color_mode, frac, lvl, pal, state.album_accent);
        let pos = start + i as f32 * (bw + gap);
        let len = (min_h + lvl * (cross - min_h)).min(cross);
        let bar_r = if mirror {
            ax.rect(pos, mid - len * 0.5, bw, len)
        } else {
            ax.rect(pos, if ax.horiz { ax.area.bottom() - len } else { ax.area.x }, bw, len)
        };
        let rad = (bw * if mirror { 0.5 } else { 0.48 }).min(len * 0.5);
        let (gt, ge, ga) = if mirror { (0.40, 2.0, 0.22) } else { (0.45, 1.6, 0.20) };
        fill_glow_bar(dc, bar_r, rad, col_bar, scale, lvl, glow, gt, ge, ga)?;

        if peak_hold && pk > if mirror { 0.14 } else { 0.08 } && (pk - lvl) > if mirror { 0.06 } else { 0.03 } {
            let pk_len = (min_h + pk * (cross - min_h)).min(cross);
            let cap_col = mix_rgba(col_bar, pal.on_surface, 0.35).with_alpha(if mirror { 0.85 } else { 0.92 });
            if mirror {
                let dot_r = (bw * 0.34).clamp(1.0, (2.0 * scale).max(1.0));
                let lo = ax.cross_start() + dot_r;
                let hi = (ax.cross_start() + cross - dot_r).max(lo);
                for sign in [-1.0f32, 1.0] {
                    let p = ax.pt(pos + bw * 0.5, (mid + sign * (pk_len * 0.5 - dot_r)).clamp(lo, hi));
                    fill_ellipse(dc, p.X, p.Y, dot_r, dot_r, cap_col)?;
                }
            } else {
                let c = if ax.horiz { (ax.area.bottom() - pk_len).max(ax.area.y) } else { (ax.area.x + pk_len - cap_thick).min(ax.area.right() - cap_thick) };
                fill_rr(dc, ax.rect(pos, c, bw, cap_thick), cap_thick * 0.5, cap_col)?;
            }
        }
    }
    Ok(())
}

// ============================================================================
// 3. Ribbon (Smooth Cubic-Bezier Filled Wave + Glowing Crest)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_ribbon(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let pts_count = n.clamp(6, 18);
    let mut pts = [Vector2::default(); MAX_VIZ_BARS];
    let denom = (pts_count - 1).max(1) as f32;
    for (i, slot) in pts.iter_mut().enumerate().take(pts_count) {
        let lvl = state.levels[sample_index(i, pts_count, n)].clamp(0.0, 1.0);
        let t = i as f32 / denom;
        let amp = 0.08 + lvl * 0.90;
        let c = if ax.horiz { ax.area.bottom() - ax.area.h * amp } else { ax.area.x + ax.area.w * amp };
        *slot = ax.pt(ax.main_start() + ax.main_span() * t, c);
    }

    // Stable reference levels keep `RenderCache::ramps` hot at 60 FPS with zero rebuild churn.
    let c_start = viz_color_at(color_mode, 0.0, 0.55, pal, state.album_accent);
    let c_mid = viz_color_at(color_mode, 0.5, 0.80, pal, state.album_accent);
    let c_end = viz_color_at(color_mode, 1.0, 0.55, pal, state.album_accent);

    let factory = unsafe { dc.GetFactory()? };
    let (fill_geo, stroke_geo) = unsafe { (factory.CreatePathGeometry()?, factory.CreatePathGeometry()?) };
    unsafe {
        let (sink, ssink) = (fill_geo.Open()?, stroke_geo.Open()?);
        let base_c = if ax.horiz { ax.area.bottom() } else { ax.area.x };
        sink.BeginFigure(ax.pt(ax.main_start(), base_c), D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLine(pts[0]);
        ssink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_HOLLOW);
        add_smooth_curve(&sink, &pts[..pts_count]);
        add_smooth_curve(&ssink, &pts[..pts_count]);
        sink.AddLine(ax.pt(ax.main_start() + ax.main_span(), base_c));
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        ssink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close()?;
        ssink.Close()?;
    }

    let (fa, fb) = if ax.horiz {
        (Vector2::new(ax.area.x, ax.area.y), Vector2::new(ax.area.x, ax.area.bottom()))
    } else {
        (Vector2::new(ax.area.right(), ax.area.y), Vector2::new(ax.area.x, ax.area.y))
    };
    let fill_br = linear_brush(dc, cache, fa, fb, &[
        D2D1_GRADIENT_STOP { position: 0.0, color: col(c_mid.with_alpha(0.46)) },
        D2D1_GRADIENT_STOP { position: 1.0, color: col(c_start.with_alpha(0.04)) },
    ])?;
    let (sa, sb) = (ax.pt(ax.main_start(), ax.area.y), ax.pt(ax.main_start() + ax.main_span(), ax.area.y));
    let stroke_br = linear_brush(dc, cache, sa, sb, &[
        D2D1_GRADIENT_STOP { position: 0.0, color: col(c_start) },
        D2D1_GRADIENT_STOP { position: 0.5, color: col(c_mid) },
        D2D1_GRADIENT_STOP { position: 1.0, color: col(c_end) },
    ])?;
    let round = cache.round_stroke(dc).ok();
    unsafe {
        dc.FillGeometry(&fill_geo, &fill_br, None);
        if glow {
            let gbr = brush(dc, c_mid.with_alpha(0.24))?;
            dc.DrawGeometry(&stroke_geo, &gbr, 4.0 * scale, round);
        }
        dc.DrawGeometry(&stroke_geo, &stroke_br, 1.7 * scale, round);
    }
    Ok(())
}

// ============================================================================
// 4. LED (Segmented Hi-Fi Rack EQ + Floating Peak Caps)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_led(
    dc: &ID2D1DeviceContext,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    peak_hold: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let (main, cross) = (ax.main_span(), ax.cross_span());
    let cols = n.min(((main / (4.4 * scale)).floor() as usize).clamp(4, 18));
    let rows = ((cross / (3.3 * scale)).floor() as usize).clamp(4, 8);
    let (gap_m, gap_c) = ((1.8 * scale).min(main / (cols as f32 * 3.0)), (1.3 * scale).min(cross / (rows as f32 * 3.0)));
    let cell_m = ((main - gap_m * (cols - 1) as f32) / cols as f32).clamp(2.0 * scale, 6.0 * scale);
    let cell_c = ((cross - gap_c * (rows - 1) as f32) / rows as f32).clamp(1.5 * scale, 3.6 * scale);
    let total_c = cell_c * rows as f32 + gap_c * (rows - 1) as f32;
    let start_m = ax.main_start() + (main - (cell_m * cols as f32 + gap_m * (cols - 1) as f32)) * 0.5;
    let start_c = ax.cross_start() + (cross - total_c) * 0.5;
    let rad = (cell_c * 0.35).min(1.4 * scale);
    let ghost_br = brush(dc, pal.on_surface.with_alpha(0.09))?;
    let (cd, rd) = ((cols - 1).max(1) as f32, (rows - 1).max(1) as f32);

    for c in 0..cols {
        let src_i = sample_index(c, cols, n);
        let (lvl, pk) = (state.levels[src_i].clamp(0.0, 1.0), state.peaks[src_i].clamp(0.0, 1.0));
        let lit = (lvl * rows as f32).round() as usize;
        let peak_row = (peak_hold && pk > 0.08).then(|| ((pk * rows as f32).ceil() as usize).saturating_sub(1).min(rows - 1));
        let (cm, t) = (start_m + c as f32 * (cell_m + gap_m), c as f32 / cd);
        for r_idx in 0..rows {
            let cc = if ax.horiz { start_c + total_c - (r_idx + 1) as f32 * cell_c - r_idx as f32 * gap_c } else { start_c + r_idx as f32 * (cell_c + gap_c) };
            let cell = ax.rect(cm, cc, cell_m, cell_c);
            let is_peak = peak_row == Some(r_idx) && r_idx >= lit;
            if r_idx < lit || is_peak {
                let mut col_seg = viz_color_at(color_mode, t, (r_idx as f32 / rd).max(0.15), pal, state.album_accent);
                if is_peak { col_seg = mix_rgba(col_seg, pal.on_surface, 0.36); }
                fill_rr(dc, cell, rad, col_seg)?;
            } else {
                unsafe { dc.FillRoundedRectangle(&rrect(cell, rad), &ghost_br) };
            }
        }
    }
    Ok(())
}

// ============================================================================
// 5. Matrix (Nothing OS Quantized Circular Dot Grid)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_matrix(
    dc: &ID2D1DeviceContext,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let (main, cross) = (ax.main_span(), ax.cross_span());
    let cols = n.min(((main / (3.8 * scale)).floor() as usize).clamp(4, 20));
    let rows = ((cross / (3.8 * scale)).floor() as usize).clamp(4, 7);
    let (pitch_m, pitch_c) = ((main / cols as f32).min(6.5 * scale), (cross / rows as f32).min(6.5 * scale));
    let (total_m, total_c) = (pitch_m * cols as f32, pitch_c * rows as f32);
    let (start_m, start_c) = (ax.main_start() + (main - total_m) * 0.5, ax.cross_start() + (cross - total_c) * 0.5);
    let base_r = (pitch_m.min(pitch_c) * 0.34).clamp(1.0 * scale, 2.2 * scale);
    let ghost_br = brush(dc, pal.on_surface.with_alpha(0.09))?;
    let (cd, rd) = ((cols - 1).max(1) as f32, (rows - 1).max(1) as f32);

    for c in 0..cols {
        let lvl = state.levels[sample_index(c, cols, n)].clamp(0.0, 1.0);
        let lit = (lvl * rows as f32).round() as usize;
        let (cm, t) = (start_m + (c as f32 + 0.5) * pitch_m, c as f32 / cd);
        for r_idx in 0..rows {
            let cc = if ax.horiz { start_c + total_c - (r_idx as f32 + 0.5) * pitch_c } else { start_c + (r_idx as f32 + 0.5) * pitch_c };
            let center = ax.pt(cm, cc);
            if r_idx < lit {
                let is_crest = r_idx + 1 == lit && lvl > 0.65;
                let dot_col = viz_color_at(color_mode, t, r_idx as f32 / rd, pal, state.album_accent);
                let rad = if is_crest { base_r * 1.22 } else { base_r };
                if glow && is_crest { fill_ellipse(dc, center.X, center.Y, rad * 1.75, rad * 1.75, dot_col.with_alpha(0.28))?; }
                fill_ellipse(dc, center.X, center.Y, rad, rad, dot_col.with_alpha(0.94))?;
            } else {
                unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: center, radiusX: base_r * 0.82, radiusY: base_r * 0.82 }, &ghost_br) };
            }
        }
    }
    Ok(())
}

// ============================================================================
// 6. Dual (Layered Opposing Mirror Ribbons: Slow Glow + Live Inner Wave)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_dual(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let pts_count = n.clamp(6, 18);
    let denom = (pts_count - 1).max(1) as f32;
    let (mid, half) = (ax.mid_cross(), ax.cross_span() * 0.5);
    let build_mirror = |src: &[f32; MAX_VIZ_BARS], amp_scale: f32| -> Result<ID2D1PathGeometry> {
        let (mut a, mut b) = ([Vector2::default(); MAX_VIZ_BARS], [Vector2::default(); MAX_VIZ_BARS]);
        for i in 0..pts_count {
            let t = i as f32 / denom;
            let taper = (t * std::f32::consts::PI).sin().max(0.0).powf(0.45);
            let mag = (0.08 + src[sample_index(i, pts_count, n)].clamp(0.0, 1.0) * amp_scale * taper) * half;
            let m = ax.main_start() + ax.main_span() * t;
            a[i] = ax.pt(m, mid - mag);
            b[pts_count - 1 - i] = ax.pt(m, mid + mag);
        }
        let geo = unsafe { dc.GetFactory()?.CreatePathGeometry()? };
        unsafe {
            let sink = geo.Open()?;
            sink.BeginFigure(a[0], D2D1_FIGURE_BEGIN_FILLED);
            add_smooth_curve(&sink, &a[..pts_count]);
            sink.AddLine(b[0]);
            add_smooth_curve(&sink, &b[..pts_count]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
        }
        Ok(geo)
    };

    let (back_geo, front_geo) = (build_mirror(&state.slow, 0.98)?, build_mirror(&state.levels, 0.78)?);
    let c0 = viz_color_at(color_mode, 0.0, 0.65, pal, state.album_accent);
    let c1 = viz_color_at(color_mode, 0.5, 0.85, pal, state.album_accent);
    let c2 = viz_color_at(color_mode, 1.0, 0.65, pal, state.album_accent);
    let (sa, sb) = ax.spine();
    let ba = if glow { 0.34 } else { 0.22 };
    let back_br = linear_brush(dc, cache, sa, sb, &[
        D2D1_GRADIENT_STOP { position: 0.0, color: col(c0.with_alpha(ba)) },
        D2D1_GRADIENT_STOP { position: 0.5, color: col(c1.with_alpha(ba + 0.04)) },
        D2D1_GRADIENT_STOP { position: 1.0, color: col(c2.with_alpha(ba)) },
    ])?;
    let front_br = linear_brush(dc, cache, sa, sb, &[
        D2D1_GRADIENT_STOP { position: 0.0, color: col(c0.with_alpha(0.88)) },
        D2D1_GRADIENT_STOP { position: 0.5, color: col(c1.with_alpha(0.95)) },
        D2D1_GRADIENT_STOP { position: 1.0, color: col(c2.with_alpha(0.88)) },
    ])?;
    let spine_br = brush(dc, pal.on_surface.with_alpha(0.28))?;
    unsafe {
        dc.FillGeometry(&back_geo, &back_br, None);
        dc.FillGeometry(&front_geo, &front_br, None);
        dc.DrawLine(sa, sb, &spine_br, 0.9 * scale, None);
    }
    Ok(())
}

// ============================================================================
// 7. Pulse (Living Bass Orb + Beat Ripple Ring + Satellite Micro-Bars)
// ============================================================================

fn pulse_band_energies(levels: &[f32; MAX_VIZ_BARS], n: usize) -> (f32, f32, f32) {
    let n = n.clamp(4, MAX_VIZ_BARS);
    let avg = |lo: usize, hi: usize| -> f32 {
        let count = hi.saturating_sub(lo).max(1);
        let sum: f32 = (lo..lo + count).map(|i| levels[i.min(n - 1)].clamp(0.0, 1.0)).sum();
        (sum / count as f32).clamp(0.0, 1.0)
    };
    let b1 = (n / 3).max(1);
    let b2 = ((n * 2) / 3).max(b1 + 1).min(n - 1);
    (avg(0, b1), avg(b1, b2), avg(b2, n))
}

#[allow(clippy::too_many_arguments)]
fn draw_pulse(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let (cx, cy) = (ax.area.x + ax.area.w * 0.5, ax.area.y + ax.area.h * 0.5);
    let min_dim = ax.area.w.min(ax.area.h);
    let (bass, mid, high) = pulse_band_energies(&state.levels, n);
    let core_col = viz_color_at(color_mode, 0.25, 0.72, pal, state.album_accent);
    let ring_col = viz_color_at(color_mode, 0.78, 0.58, pal, state.album_accent);
    let max_r = (min_dim * 0.46).max(3.0 * scale);
    let min_core = (2.2 * scale).min(max_r * 0.80);
    let core_r = (max_r * (0.34 + 0.44 * bass)).clamp(min_core, max_r * 0.80);

    if glow {
        let halo_r = (core_r * (1.75 + 0.45 * state.beat_pulse)).min(max_r * 1.15);
        let rbr = radial_brush(dc, cache, Vector2::new(cx, cy), halo_r, &[
            D2D1_GRADIENT_STOP { position: 0.0, color: col(core_col.with_alpha(0.45)) },
            D2D1_GRADIENT_STOP { position: 0.6, color: col(ring_col.with_alpha(0.16)) },
            D2D1_GRADIENT_STOP { position: 1.0, color: col(core_col.with_alpha(0.0)) },
        ])?;
        unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: Vector2::new(cx, cy), radiusX: halo_r, radiusY: halo_r }, &rbr) };
    }
    if state.beat_pulse > 0.04 {
        let rr = core_r + (max_r - core_r) * (1.0 - state.beat_pulse * 0.72);
        let rbr = brush(dc, ring_col.with_alpha(state.beat_pulse * 0.75))?;
        unsafe { dc.DrawEllipse(&D2D1_ELLIPSE { point: Vector2::new(cx, cy), radiusX: rr, radiusY: rr }, &rbr, (1.4 * scale).max(1.0), None) };
    }
    fill_ellipse(dc, cx, cy, core_r, core_r, core_col)?;
    fill_ellipse(dc, cx - core_r * 0.22, cy - core_r * 0.22, core_r * 0.34, core_r * 0.34, mix_rgba(core_col, pal.on_surface, 0.55).with_alpha(0.70))?;

    let main_span = ax.main_span();
    if main_span > min_dim * 1.9 {
        let (bw, gap, base_off) = ((2.4 * scale).min(min_dim * 0.14), 3.5 * scale, max_r + 4.5 * scale);
        let main_mid = ax.main_start() + main_span * 0.5;
        let cross_mid = ax.mid_cross();
        for (idx, sl) in [mid, high].into_iter().enumerate() {
            let offset = base_off + idx as f32 * (bw + gap);
            if offset + bw * 0.5 > main_span * 0.48 { break; }
            let len = (2.6 * scale + sl * (min_dim * 0.68)).min(min_dim * 0.88);
            let scol = viz_color_at(color_mode, 0.55 + idx as f32 * 0.25, sl, pal, state.album_accent).with_alpha(0.86);
            for sign in [-1.0f32, 1.0] {
                fill_rr(dc, ax.rect(main_mid + sign * offset - bw * 0.5, cross_mid - len * 0.5, bw, len), bw * 0.5, scol)?;
            }
        }
    }
    Ok(())
}

// ============================================================================
// 8. Waveform (Glowing Symmetrical Oscilloscope Scope)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn draw_waveform(
    dc: &ID2D1DeviceContext,
    cache: &RenderCache,
    ax: VizAxis,
    scale: f32,
    color_mode: VisualizerColor,
    n: usize,
    glow: bool,
    state: &VizAnimState,
    pal: &M3DarkPalette,
) -> Result<()> {
    let pts_count = (n + 6).clamp(14, MAX_VIZ_BARS);
    let denom = (pts_count - 1).max(1) as f32;
    let (mid, half) = (ax.mid_cross(), ax.cross_span() * 0.46);
    let mut pts = [Vector2::default(); MAX_VIZ_BARS];
    for (i, slot) in pts.iter_mut().enumerate().take(pts_count) {
        let t = i as f32 / denom;
        let lvl = state.levels[sample_index(i, pts_count, n)].clamp(0.0, 1.0);
        let taper = (t * std::f32::consts::PI).sin().max(0.0).powf(0.55);
        let disp = (i as f32 * 2.35 + state.phase * 2.4).sin() * (0.06 + lvl * 0.94) * taper * half;
        *slot = ax.pt(ax.main_start() + ax.main_span() * t, mid + disp);
    }

    let geo = unsafe { dc.GetFactory()?.CreatePathGeometry()? };
    unsafe {
        let sink = geo.Open()?;
        sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_HOLLOW);
        add_smooth_curve(&sink, &pts[..pts_count]);
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close()?;
    }

    let c0 = viz_color_at(color_mode, 0.0, 0.60, pal, state.album_accent);
    let c1 = viz_color_at(color_mode, 0.5, 0.85, pal, state.album_accent);
    let c2 = viz_color_at(color_mode, 1.0, 0.60, pal, state.album_accent);
    let (sa, sb) = ax.spine();
    let line_br = linear_brush(dc, cache, sa, sb, &[
        D2D1_GRADIENT_STOP { position: 0.0, color: col(c0) },
        D2D1_GRADIENT_STOP { position: 0.5, color: col(c1) },
        D2D1_GRADIENT_STOP { position: 1.0, color: col(c2) },
    ])?;
    let base_br = brush(dc, pal.on_surface.with_alpha(0.14))?;
    let round = cache.round_stroke(dc).ok();
    unsafe {
        dc.DrawLine(sa, sb, &base_br, 0.8 * scale, None);
        if glow {
            let gbr = brush(dc, c1.with_alpha(0.24))?;
            dc.DrawGeometry(&geo, &gbr, 4.2 * scale, round);
        }
        dc.DrawGeometry(&geo, &line_br, 1.65 * scale, round);
    }
    Ok(())
}

// ============================================================================
// Geometry Helpers
// ============================================================================

#[inline]
fn sample_index(i: usize, dst_count: usize, src_count: usize) -> usize {
    if dst_count <= 1 || src_count <= 1 {
        return 0;
    }
    ((i * (src_count - 1)) / (dst_count - 1)).min(src_count - 1)
}

/// Appends smooth Catmull-Rom cubic Bezier segments through `pts` (requires `pts.len() >= 2`).
unsafe fn add_smooth_curve(
    sink: &windows::Win32::Graphics::Direct2D::ID2D1GeometrySink,
    pts: &[Vector2],
) {
    if pts.len() < 2 {
        return;
    }
    if pts.len() == 2 {
        unsafe { sink.AddLine(pts[1]) };
        return;
    }
    let last = pts.len() - 1;
    for i in 0..last {
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 1 >= last { pts[last] } else { pts[i + 2] };
        let c1 = Vector2::new(p1.X + (p2.X - p0.X) / 6.0, p1.Y + (p2.Y - p0.Y) / 6.0);
        let c2 = Vector2::new(p2.X - (p3.X - p1.X) / 6.0, p2.Y - (p3.Y - p1.Y) / 6.0);
        unsafe {
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: c1,
                point2: c2,
                point3: p2,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
        ID2D1Factory1,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppPBGRA,
        IWICImagingFactory, WICBitmapCacheOnLoad, WICBitmapEncoderNoCache,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };

    const ALL_STYLES: [VisualizerStyle; 8] = [
        VisualizerStyle::Cava,
        VisualizerStyle::Mirror,
        VisualizerStyle::Ribbon,
        VisualizerStyle::Led,
        VisualizerStyle::Matrix,
        VisualizerStyle::Dual,
        VisualizerStyle::Pulse,
        VisualizerStyle::Waveform,
    ];

    const ALL_COLORS: [VisualizerColor; 6] = [
        VisualizerColor::Theme,
        VisualizerColor::Gradient,
        VisualizerColor::Spectrum,
        VisualizerColor::Album,
        VisualizerColor::Heat,
        VisualizerColor::Mono,
    ];

    fn save_wic_png(wic: &IWICImagingFactory, bmp: &windows::Win32::Graphics::Imaging::IWICBitmap, path: &std::path::Path) {
        unsafe {
            let stream = wic.CreateStream().unwrap();
            let wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), 0x40000000).unwrap();
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).unwrap();
            enc.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut()).unwrap();
            let frame = frame.unwrap();
            frame.Initialize(None).unwrap();
            let (mut w, mut h) = (0u32, 0u32);
            bmp.GetSize(&mut w, &mut h).unwrap();
            frame.SetSize(w, h).unwrap();
            let mut fmt = GUID_WICPixelFormat32bppPBGRA;
            frame.SetPixelFormat(&mut fmt).unwrap();
            frame.WriteSource(bmp, std::ptr::null()).unwrap();
            frame.Commit().unwrap();
            enc.Commit().unwrap();
        }
    }

    #[test]
    fn ballistics_react_to_transients_and_decay_cleanly() {
        let mut st = VizAnimState::default();
        let mut spec = [0.0f32; 26];
        for (i, v) in spec.iter_mut().enumerate() {
            *v = if i < 6 { 0.85 } else if i < 16 { 0.55 } else { 0.35 };
        }
        for _ in 0..8 {
            st.step(&spec, 1.0 / 60.0, 12, VisualizerReactivity::Punchy, 1.0, true, None);
        }
        assert!(st.levels[0] > 0.45, "bass should rise quickly: {}", st.levels[0]);
        assert!(st.peaks[0] >= st.levels[0], "peak must track or lead bar");
        assert!(st.is_audible());
        assert!(!st.is_settled_silent());

        // Decay during silence to complete rest.
        for _ in 0..180 {
            st.step(&[], 1.0 / 60.0, 12, VisualizerReactivity::Punchy, 1.0, false, None);
        }
        assert!(st.is_settled_silent(), "visualizer must settle cleanly to zero when paused");
    }

    #[test]
    fn all_8_styles_x_6_colors_render_horizontal_and_vertical() {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap() };
        let factory: ID2D1Factory1 = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap() };
        let cache = RenderCache::default();
        let pal = M3DarkPalette::caelestia_default();
        let state = preview_snapshot_state(14, 1.15, Some(Rgba::from_rgb(0xf4, 0x72, 0xb6)));

        let w = 680u32;
        let h = 520u32;
        let bmp = unsafe { wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad).unwrap() };
        let rt = unsafe { factory.CreateWicBitmapRenderTarget(&bmp, &D2D1_RENDER_TARGET_PROPERTIES::default()).unwrap() };
        let dc: ID2D1DeviceContext = rt.cast().unwrap();

        unsafe {
            dc.BeginDraw();
            dc.Clear(Some(&col(pal.surface)));
        }

        // Draw 8 horizontal slots on the left and 8 vertical slots on the right.
        for (i, &style) in ALL_STYLES.iter().enumerate() {
            let color_mode = ALL_COLORS[i % ALL_COLORS.len()];
            let hy = 16.0 + i as f32 * 62.0;
            let h_pill = RectF::new(16.0, hy, 280.0, 48.0);
            let pbg = brush(&dc, pal.surface_container).unwrap();
            unsafe { dc.FillRoundedRectangle(&rrect(h_pill, 14.0), &pbg) };
            draw_bar_visualizer(&dc, &cache, h_pill, 1.0, true, style, color_mode, 14, true, true, &state, &pal).unwrap();

            let vx = 320.0 + (i % 4) as f32 * 86.0;
            let vy = 16.0 + (i / 4) as f32 * 246.0;
            let v_pill = RectF::new(vx, vy, 58.0, 224.0);
            unsafe { dc.FillRoundedRectangle(&rrect(v_pill, 14.0), &pbg) };
            draw_bar_visualizer(&dc, &cache, v_pill, 1.0, false, style, color_mode, 12, true, true, &state, &pal).unwrap();
        }

        unsafe { dc.EndDraw(None, None).unwrap() };

        // Verify every single style actually draws visible non-background pixels (catches NaN path bugs).
        let bg = pal.surface;
        for &style in &ALL_STYLES {
            let bw = 120u32;
            let bh = 40u32;
            let sbmp = unsafe { wic.CreateBitmap(bw, bh, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad).unwrap() };
            let srt = unsafe { factory.CreateWicBitmapRenderTarget(&sbmp, &D2D1_RENDER_TARGET_PROPERTIES::default()).unwrap() };
            let sdc: ID2D1DeviceContext = srt.cast().unwrap();
            unsafe {
                sdc.BeginDraw();
                sdc.Clear(Some(&col(bg)));
            }
            draw_bar_visualizer(
                &sdc,
                &cache,
                RectF::new(0.0, 0.0, bw as f32, bh as f32),
                1.0,
                true,
                style,
                VisualizerColor::Theme,
                12,
                true,
                true,
                &state,
                &pal,
            )
            .unwrap();
            unsafe { sdc.EndDraw(None, None).unwrap() };
            let mut pixels = vec![0u8; (bw * bh * 4) as usize];
            unsafe { sbmp.CopyPixels(std::ptr::null(), bw * 4, &mut pixels).unwrap() };
            let lit = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| {
                    (px[2] as i32 - bg.r as i32).abs()
                        + (px[1] as i32 - bg.g as i32).abs()
                        + (px[0] as i32 - bg.b as i32).abs()
                        > 40
                })
                .count();
            assert!(
                lit >= 35,
                "style {style:?} drew too few visible pixels ({lit}); possible NaN or empty geometry"
            );
        }

        if let Ok(dir) = std::env::var("SHELL_RENDER_DIR") {
            let p = std::path::Path::new(&dir).join("viz_all_styles_sheet.png");
            save_wic_png(&wic, &bmp, &p);
        }
    }

    #[test]
    fn pulse_band_energies_respond_for_four_and_eight_bars() {
        let mut levels = [0.0f32; MAX_VIZ_BARS];
        levels[0] = 0.9;
        levels[1] = 0.6;
        levels[2] = 0.5;
        levels[3] = 0.4;
        let (b4, m4, h4) = pulse_band_energies(&levels, 4);
        assert!(b4 > 0.8 && m4 > 0.5 && h4 > 0.4, "4 bars: b={b4} m={m4} h={h4}");

        for (i, slot) in levels.iter_mut().enumerate().take(8) {
            *slot = 0.8 - i as f32 * 0.05;
        }
        let (b8, m8, h8) = pulse_band_energies(&levels, 8);
        assert!(b8 > 0.7 && m8 > 0.5 && h8 > 0.4, "8 bars: b={b8} m={m8} h={h8}");
    }
}

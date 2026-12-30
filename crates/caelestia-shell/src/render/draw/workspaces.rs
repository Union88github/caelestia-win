//! Universal workspace indicator slots (vertical & horizontal) across all
//! 7 `WorkspaceStyle` variants. DWM moves the highlight clip over a second,
//! recoloured copy of the same ink surface without repainting on focus changes.
use super::*;
use caelestia_core::config::{WorkspaceAnimStyle, WorkspaceStyle};
use windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_F;

const MAX_SLOT_ICONS: usize = 8;
const MAX_SLOT_LABEL: usize = 24;

#[derive(Clone, Copy, PartialEq)]
struct WorkspaceSlot {
    /// Offset along the main axis (Y when vertical, X when horizontal).
    pos: f32,
    /// Extent along the main axis (height when vertical, width when horizontal).
    len: f32,
    occupied: bool,
    icon_count: u8,
    icons: [&'static str; MAX_SLOT_ICONS],
    label_len: u8,
    label: [u8; MAX_SLOT_LABEL],
}

impl WorkspaceSlot {
    #[inline]
    fn icons(&self) -> &[&'static str] {
        &self.icons[..self.icon_count as usize]
    }

    #[inline]
    fn label_str(&self) -> &str {
        std::str::from_utf8(&self.label[..self.label_len as usize]).unwrap_or("")
    }
}

fn fill_ws_icons(ws: &caelestia_core::motionwm::MotionWmWorkspace, max_icons: usize) -> ([&'static str; MAX_SLOT_ICONS], u8) {
    let mut out = [""; MAX_SLOT_ICONS];
    let limit = max_icons.min(MAX_SLOT_ICONS);
    let mut n = 0usize;
    if !ws.windows.is_empty() {
        for w in ws.windows.iter().take(limit) {
            out[n] = window_category_icon(&w.process_name, &w.title, &w.class_name);
            n += 1;
        }
    } else {
        for p in ws.window_processes.iter().take(limit) {
            out[n] = app_category_icon(p);
            n += 1;
        }
    }
    (out, n as u8)
}

fn pack_label(s: &str) -> ([u8; MAX_SLOT_LABEL], u8) {
    let mut buf = [0u8; MAX_SLOT_LABEL];
    let mut len = s.len().min(MAX_SLOT_LABEL);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    buf[..len].copy_from_slice(&s.as_bytes()[..len]);
    (buf, len as u8)
}

pub struct WorkspaceInk {
    pub bounds: RectF,
    pub clip_bounds: Option<RectF>,
    pub scale: f32,
    horizontal: bool,
    compact: bool,
    style: WorkspaceStyle,
    anim: WorkspaceAnimStyle,
    active_idx: usize,
    slots: Vec<WorkspaceSlot>,
    row_step: f32,
    icon_size: f32,
    label_size: f32,
    inset: f32,
    diameter: f32,
    fill: Rgba,
    ink: Rgba,
}

impl PartialEq for WorkspaceInk {
    fn eq(&self, other: &Self) -> bool {
        // Static-slot styles (Apps/Single/Numbers/Letters) animate via DWM clip slide
        // without repainting `ink_surface` on focus changes.
        let active_affects_paint = matches!(
            self.style,
            WorkspaceStyle::Dots | WorkspaceStyle::Lines | WorkspaceStyle::Pacman
        );
        self.bounds == other.bounds
            && self.clip_bounds == other.clip_bounds
            && self.scale == other.scale
            && self.horizontal == other.horizontal
            && self.compact == other.compact
            && self.style == other.style
            && self.anim == other.anim
            && (!active_affects_paint || self.active_idx == other.active_idx)
            && self.slots == other.slots
            && self.row_step == other.row_step
            && self.icon_size == other.icon_size
            && self.label_size == other.label_size
            && self.inset == other.inset
            && self.diameter == other.diameter
            && self.fill == other.fill
            && self.ink == other.ink
    }
}

impl WorkspaceInk {
    #[cfg(test)]
    pub(super) fn layout(
        monitor: &MotionWmMonitorState,
        compact: bool,
        width: f32,
        scale: f32,
        max_icons: usize,
        palette: &M3DarkPalette,
    ) -> Option<Self> {
        Self::layout_styled(
            monitor,
            false,
            compact,
            width,
            scale,
            WorkspaceStyle::Apps,
            max_icons,
            WorkspaceAnimStyle::Smooth,
            palette,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn layout_styled(
        monitor: &MotionWmMonitorState,
        horizontal: bool,
        compact: bool,
        cross_size: f32,
        scale: f32,
        style: WorkspaceStyle,
        max_icons: usize,
        anim: WorkspaceAnimStyle,
        palette: &M3DarkPalette,
    ) -> Option<Self> {
        if monitor.workspaces.is_empty() {
            return None;
        }
        let cross_pad = (if compact { 5. } else { 6. }) * scale;
        let inset = if horizontal {
            match style {
                WorkspaceStyle::Lines => (if compact { 6. } else { 8. }) * scale,
                WorkspaceStyle::Dots => (if compact { 3.5 } else { 5. }) * scale,
                _ => (if compact { 2. } else { 3. }) * scale,
            }
        } else {
            cross_pad
        };
        let diameter = (cross_size - 2. * cross_pad).max(scale);
        let empty_gap = (if compact { 3. } else { 4. }) * scale;
        let group_gap = if horizontal {
            (if compact { 5. } else { 6. }) * scale
        } else {
            (if compact { 7. } else { 10. }) * scale
        };
        let row_step = if horizontal {
            (if compact { 14. } else { 17. }) * scale
        } else {
            (if compact { 15. } else { 20. }) * scale
        };
        let icon_size = if horizontal {
            (if compact { 12. } else { 14. }) * scale
        } else {
            (if compact { 13.5 } else { 17.5 }) * scale
        };
        let horiz_icon_pad = (if compact { 3.5 } else { 5. }) * scale;
        let label_size = (if compact { 10.5 } else { 12.0 }) * scale;
        let active_idx = monitor
            .active_workspace_idx
            .min(monitor.workspaces.len().saturating_sub(1));

        let mut slots = Vec::with_capacity(monitor.workspaces.len());
        let mut cursor = inset;
        let mut prev_has_icons = false;
        for (i, ws) in monitor.workspaces.iter().enumerate() {
            let occupied = ws.is_occupied();
            let mut icons = [""; MAX_SLOT_ICONS];
            let mut icon_count = 0u8;
            let mut label = [0u8; MAX_SLOT_LABEL];
            let mut label_len = 0u8;
            let (len, gap) = match style {
                WorkspaceStyle::Apps => {
                    (icons, icon_count) = fill_ws_icons(ws, max_icons);
                    let has_icons = icon_count > 0;
                    let use_group_gap = max_icons > 1 && (prev_has_icons || has_icons);
                    let gap = if use_group_gap { group_gap } else { empty_gap };
                    let len = if horizontal {
                        if !has_icons {
                            diameter
                        } else {
                            let content_w = icon_size + icon_count.saturating_sub(1) as f32 * row_step;
                            (content_w + horiz_icon_pad * 2.0).max(diameter)
                        }
                    } else {
                        diameter + icon_count.saturating_sub(1) as f32 * row_step
                    };
                    prev_has_icons = has_icons;
                    (len, gap)
                }
                WorkspaceStyle::Single => {
                    (icons, icon_count) = fill_ws_icons(ws, 1);
                    (diameter, empty_gap)
                }
                WorkspaceStyle::Dots => {
                    let inactive_len = (if compact { 8.5 } else { 10. }) * scale;
                    let active_len = (if compact { 20. } else { 24. }) * scale;
                    let len = if i == active_idx { active_len } else { inactive_len };
                    let dot_gap = (if compact { 3.5 } else { 4.5 }) * scale;
                    (len, dot_gap)
                }
                WorkspaceStyle::Numbers => {
                    let trimmed = ws.display_name.trim();
                    if trimmed.is_empty() {
                        let num = stack_fmt!(16, "{}", i + 1);
                        (label, label_len) = pack_label(num.as_str());
                    } else {
                        (label, label_len) = pack_label(trimmed);
                    }
                    (diameter, empty_gap)
                }
                WorkspaceStyle::Letters => {
                    label[0] = b'A' + (i % 26) as u8;
                    label_len = 1;
                    (diameter, empty_gap)
                }
                WorkspaceStyle::Pacman => {
                    let dot_len = (if compact { 12. } else { 14. }) * scale;
                    let len = if i == active_idx { diameter } else { dot_len };
                    let pac_gap = (if compact { 2.5 } else { 3.5 }) * scale;
                    (len, pac_gap)
                }
                WorkspaceStyle::Lines => {
                    let inactive_len = (if compact { 10. } else { 12. }) * scale;
                    let active_len = (if compact { 22. } else { 26. }) * scale;
                    let len = if i == active_idx { active_len } else { inactive_len };
                    let line_gap = (if compact { 5. } else { 6. }) * scale;
                    (len, line_gap)
                }
            };
            if i > 0 {
                cursor += gap;
            }
            slots.push(WorkspaceSlot { pos: cursor, len, occupied, icon_count, icons, label_len, label });
            cursor += len;
        }
        let main_len = cursor + inset;
        let bounds = if horizontal {
            RectF::new(0., 0., main_len, diameter)
        } else {
            RectF::new(0., 0., diameter, main_len)
        };

        Some(Self {
            bounds,
            clip_bounds: None,
            scale,
            horizontal,
            compact,
            style,
            anim,
            active_idx,
            slots,
            row_step,
            icon_size,
            label_size,
            inset,
            diameter,
            fill: palette.primary,
            ink: palette.on_primary,
        })
    }

    #[cfg(test)]
    pub fn is_horizontal(&self) -> bool {
        self.horizontal
    }

    pub fn indicator_cross_size(&self) -> f32 {
        match self.style {
            WorkspaceStyle::Dots => (if self.compact { 6.5 } else { 7.5 }) * self.scale,
            WorkspaceStyle::Lines => (if self.compact { 3.5 } else { 4.2 }) * self.scale,
            WorkspaceStyle::Apps
            | WorkspaceStyle::Single
            | WorkspaceStyle::Numbers
            | WorkspaceStyle::Letters
            | WorkspaceStyle::Pacman => self.diameter,
        }
    }

    pub fn indicator_corner_radius(&self, rect: RectF) -> f32 {
        let max_r = rect.w.min(rect.h) * 0.5;
        match self.style {
            WorkspaceStyle::Numbers | WorkspaceStyle::Letters => {
                ((if self.compact { 6.0 } else { 7.5 }) * self.scale).min(max_r)
            }
            WorkspaceStyle::Apps
            | WorkspaceStyle::Single
            | WorkspaceStyle::Dots
            | WorkspaceStyle::Lines
            | WorkspaceStyle::Pacman => max_r,
        }
    }

    fn indicator_rect(&self, slot_rect: RectF) -> RectF {
        let cross = self.indicator_cross_size();
        if self.horizontal {
            let h = cross.min(slot_rect.h);
            RectF::new(slot_rect.x, slot_rect.y + (slot_rect.h - h) * 0.5, slot_rect.w, h)
        } else {
            let w = cross.min(slot_rect.w);
            RectF::new(slot_rect.x + (slot_rect.w - w) * 0.5, slot_rect.y, w, slot_rect.h)
        }
    }

    pub fn clipped_indicator_rect(&self, motion: &WorkspaceTrailAnim, horizontal: bool) -> RectF {
        let r = self.bounds;
        let cross = self.indicator_cross_size();
        let min = cross.min(8. * self.scale);
        let raw = if horizontal {
            let h = cross.min(r.h);
            let cy = r.y + (r.h - h) * 0.5;
            let left = motion.start.value.clamp(0., (r.w - min).max(0.));
            let right = motion.end.value.clamp(left + min, r.w.max(left + min));
            RectF::new(r.x + left, cy, right - left, h)
        } else {
            let w = cross.min(r.w);
            let cx = r.x + (r.w - w) * 0.5;
            let top = motion.start.value.clamp(0., (r.h - min).max(0.));
            let bottom = motion.end.value.clamp(top + min, r.h.max(top + min));
            RectF::new(cx, r.y + top, w, bottom - top)
        };
        if let Some(clip) = self.clip_bounds {
            let l = raw.x.max(clip.x);
            let t = raw.y.max(clip.y);
            let rr = raw.right().min(clip.right());
            let b = raw.bottom().min(clip.bottom());
            RectF::new(l, t, (rr - l).max(0.0), (b - t).max(0.0))
        } else {
            raw
        }
    }

    pub(super) fn place(&mut self, pill: RectF, active: usize, trail: &mut WorkspaceTrailAnim, enabled: bool) {
        self.bounds.x = pill.x + (pill.w - self.bounds.w).max(0.0) * 0.5;
        self.bounds.y = pill.y + (pill.h - self.bounds.h).max(0.0) * 0.5;
        self.clip_bounds = None;
        let slot = &self.slots[active.min(self.slots.len() - 1)];
        trail.set_bounds_styled(slot.pos, slot.pos + slot.len, enabled, self.anim);
    }

    pub(super) fn slots(&self) -> impl Iterator<Item = RectF> + '_ {
        let r = self.bounds;
        let horizontal = self.horizontal;
        self.slots.iter().map(move |s| {
            if horizontal {
                RectF::new(r.x + s.pos, r.y, s.len, r.h)
            } else {
                RectF::new(r.x, r.y + s.pos, r.w, s.len)
            }
        })
    }

    pub(super) fn draw_base(
        &self,
        dc: &ID2D1DeviceContext,
        fonts: &FontEngine,
        palette: &M3DarkPalette,
        settled: Option<usize>,
    ) -> Result<()> {
        for (i, (slot, rect)) in self.slots.iter().zip(self.slots()).enumerate() {
            let is_active = settled == Some(i);
            // In compositor mode, ink_surface is transparent for Pac-Man; skip the active dot
            // so it never peeks through Pac-Man's open mouth.
            if self.style == WorkspaceStyle::Pacman && !is_active && i == self.active_idx {
                continue;
            }
            let color = if is_active {
                // Offscreen exports have no compositor, so draw the highlight here.
                if self.style != WorkspaceStyle::Pacman {
                    let ind = self.indicator_rect(rect);
                    fill_rr(dc, ind, self.indicator_corner_radius(ind), self.fill)?;
                }
                match self.style {
                    WorkspaceStyle::Dots | WorkspaceStyle::Lines => continue,
                    WorkspaceStyle::Pacman => self.fill,
                    _ => self.ink,
                }
            } else if slot.occupied {
                palette.on_surface_variant
            } else {
                palette.outline_variant
            };
            self.draw_slot(dc, fonts, slot, rect, color, is_active)?;
        }
        Ok(())
    }

    pub fn paint(&self, dc: &ID2D1DeviceContext, offset: POINT, fonts: &FontEngine) -> Result<()> {
        unsafe {
            dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }
        if let Some(clip) = self.clip_bounds {
            unsafe {
                dc.Clear(Some(&col(Rgba::new(0, 0, 0, 0))));
                dc.PushAxisAlignedClip(
                    &D2D_RECT_F { left: clip.x, top: clip.y, right: clip.right(), bottom: clip.bottom() },
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
            }
        }
        let res = match self.style {
            WorkspaceStyle::Dots | WorkspaceStyle::Lines => {
                unsafe { dc.Clear(Some(&col(self.fill))) };
                Ok(())
            }
            WorkspaceStyle::Pacman => {
                unsafe { dc.Clear(Some(&col(Rgba::new(0, 0, 0, 0)))) };
                if let Some((slot, rect)) = self.slots.iter().zip(self.slots()).nth(self.active_idx) {
                    self.draw_slot(dc, fonts, slot, rect, self.fill, true)
                } else {
                    Ok(())
                }
            }
            _ => {
                unsafe { dc.Clear(Some(&col(self.fill))) };
                let mut err = Ok(());
                for (slot, rect) in self.slots.iter().zip(self.slots()) {
                    if let Err(e) = self.draw_slot(dc, fonts, slot, rect, self.ink, true) {
                        err = Err(e);
                        break;
                    }
                }
                err
            }
        };
        if self.clip_bounds.is_some() {
            unsafe { dc.PopAxisAlignedClip() };
        }
        res
    }

    fn draw_slot(
        &self,
        dc: &ID2D1DeviceContext,
        fonts: &FontEngine,
        slot: &WorkspaceSlot,
        rect: RectF,
        color: Rgba,
        on_active: bool,
    ) -> Result<()> {
        match self.style {
            WorkspaceStyle::Apps | WorkspaceStyle::Single => self.draw_icons_or_dot(dc, fonts, slot, rect, color),
            WorkspaceStyle::Dots => {
                let r = (if slot.occupied { if self.compact { 2.35 } else { 2.75 } } else if self.compact { 1.7 } else { 2.0 }) * self.scale;
                fill_ellipse(dc, rect.x + rect.w * 0.5, rect.y + rect.h * 0.5, r, r, color)
            }
            WorkspaceStyle::Numbers | WorkspaceStyle::Letters => draw_centered_text(
                dc, fonts, slot.label_str(), FAMILY_SANS, self.label_size,
                if on_active { FontEngine::weight_bold() } else { FontEngine::weight_medium() },
                rect, color,
            ),
            WorkspaceStyle::Pacman => {
                let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
                if on_active {
                    self.draw_pacman(dc, Vector2::new(cx, cy), (self.diameter * 0.36).min(10.0 * self.scale), color)
                } else {
                    let r = (if slot.occupied { if self.compact { 2.2 } else { 2.6 } } else if self.compact { 1.8 } else { 2.1 }) * self.scale;
                    fill_ellipse(dc, cx, cy, r, r, color)
                }
            }
            WorkspaceStyle::Lines => {
                let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
                let thick = (if self.compact { 2.5 } else { 3.2 }) * self.scale;
                let tick = if self.horizontal {
                    RectF::new(cx - slot.len * 0.5, cy - thick * 0.5, slot.len, thick)
                } else {
                    RectF::new(cx - thick * 0.5, cy - slot.len * 0.5, thick, slot.len)
                };
                fill_rr(dc, tick, thick * 0.5, color)
            }
        }
    }

    fn draw_icons_or_dot(
        &self,
        dc: &ID2D1DeviceContext,
        fonts: &FontEngine,
        slot: &WorkspaceSlot,
        rect: RectF,
        color: Rgba,
    ) -> Result<()> {
        let icons = slot.icons();
        if icons.is_empty() {
            let r = if slot.occupied { self.diameter * 0.17 } else { self.diameter / 8. };
            return fill_ellipse(dc, rect.x + rect.w * 0.5, rect.y + rect.h * 0.5, r, r, color);
        }
        let span = self.icon_size + icons.len().saturating_sub(1) as f32 * self.row_step;
        let start_x = rect.x + (rect.w - span) * 0.5;
        for (k, &icon) in icons.iter().enumerate() {
            let ir = if self.horizontal {
                RectF::new(start_x + k as f32 * self.row_step, rect.y, self.icon_size, rect.h)
            } else {
                RectF::new(rect.x, rect.y + k as f32 * self.row_step, self.diameter, self.diameter)
            };
            draw_icon(dc, fonts, icon, self.icon_size, ir, color)?;
        }
        Ok(())
    }

    fn draw_pacman(&self, dc: &ID2D1DeviceContext, center: Vector2, r: f32, color: Rgba) -> Result<()> {
        // 60° wedge mouth facing right (+X) in horizontal mode or down (+Y) in vertical mode.
        let mouth_dir = if self.horizontal { 0.0 } else { std::f32::consts::FRAC_PI_2 };
        let half_mouth = std::f32::consts::FRAC_PI_6;
        let start = mouth_dir + half_mouth;
        let end = mouth_dir - half_mouth;
        let p_start = Vector2::new(center.X + r * start.cos(), center.Y + r * start.sin());
        let p_end = Vector2::new(center.X + r * end.cos(), center.Y + r * end.sin());

        let path = unsafe { dc.GetFactory()?.CreatePathGeometry()? };
        let sink = unsafe { path.Open()? };
        unsafe {
            sink.BeginFigure(center, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(p_start);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p_end,
                size: D2D_SIZE_F { width: r, height: r },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_LARGE,
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            let fg = brush(dc, color)?;
            dc.FillGeometry(&path, &fg, None);
        }
        Ok(())
    }
}

#[cfg(test)]
fn test_monitor() -> MotionWmMonitorState {
    let mut monitor = MotionWmMonitorState::default();
    monitor.workspaces = vec![Default::default(); 3];
    monitor.workspaces[0].display_name = "1".into();
    monitor.workspaces[0].window_processes = vec!["chrome".into()];
    monitor.workspaces[2].window_processes = vec![
        "T3 Code".into(),
        "Spotify".into(),
        "pwsh".into(),
        "Discord".into(),
        "Obsidian".into(),
        "Steam".into(),
    ];
    monitor
}

#[test]
fn workspaces_stack_multiple_app_icons_and_respect_cap() {
    let empty = MotionWmMonitorState::default();
    let monitor = test_monitor();
    let palette = M3DarkPalette::caelestia_default();
    for scale in [1., 1.25, 1.75, 2.] {
        for (compact, width, diameter, row_step, group_gap) in [
            (false, 40., 28., 20., 10.),
            (true, 30., 20., 15., 7.),
        ] {
            assert!(WorkspaceInk::layout(&empty, compact, width * scale, scale, 5, &palette).is_none());
            let ink = WorkspaceInk::layout(&monitor, compact, width * scale, scale, 5, &palette).unwrap();
            assert!(!ink.is_horizontal());
            assert_eq!(ink.slots[0].icons(), ["web"]);
            assert!(ink.slots[1].icons().is_empty());
            assert_eq!(ink.slots[2].icons(), ["code", "music_note", "terminal", "forum", "edit_note"]);

            let slots: Vec<_> = ink.slots().collect();
            assert!((slots[0].h - diameter * scale).abs() < 1e-3);
            assert!((slots[1].h - diameter * scale).abs() < 1e-3);
            assert!((slots[2].h - (diameter + 4. * row_step) * scale).abs() < 1e-3);
            assert!((slots[1].y - slots[0].bottom() - group_gap * scale).abs() < 1e-3);
            assert!((slots[2].y - slots[1].bottom() - group_gap * scale).abs() < 1e-3);
            assert!((slots[2].bottom() + ink.inset - ink.bounds.h).abs() < 1e-3);

            // max_icons = 1 switches to single-icon mode with compact uniform slots.
            let single = WorkspaceInk::layout(&monitor, compact, width * scale, scale, 1, &palette).unwrap();
            assert_eq!(single.slots[0].icons(), ["web"]);
            assert!(single.slots[1].icons().is_empty());
            assert_eq!(single.slots[2].icons(), ["code"]);
            let single_slots: Vec<_> = single.slots().collect();
            assert!(single_slots.iter().all(|s| (s.h - diameter * scale).abs() < 1e-3));

            // max_icons = 0 hides app icons while keeping occupied dots.
            let dots_only = WorkspaceInk::layout(&monitor, compact, width * scale, scale, 0, &palette).unwrap();
            assert!(dots_only.slots.iter().all(|s| s.icons().is_empty()));
            assert!(dots_only.slots[0].occupied);
            assert!(!dots_only.slots[1].occupied);
            assert!(dots_only.slots[2].occupied);
        }
    }
}

#[test]
fn workspaces_all_styles_layout_both_orientations_and_place_trail() {
    let all_styles = [
        WorkspaceStyle::Apps,
        WorkspaceStyle::Single,
        WorkspaceStyle::Dots,
        WorkspaceStyle::Numbers,
        WorkspaceStyle::Letters,
        WorkspaceStyle::Pacman,
        WorkspaceStyle::Lines,
    ];
    let monitor = test_monitor();
    let palette = M3DarkPalette::caelestia_default();

    for style in all_styles {
        for horizontal in [false, true] {
            for (compact, cross, diameter, empty_gap, group_gap, row_step) in [
                (false, 40., 28., 4., 10., 20.),
                (true, 30., 20., 3., 7., 15.),
            ] {
                let mut ink = WorkspaceInk::layout_styled(
                    &monitor,
                    horizontal,
                    compact,
                    cross,
                    1.0,
                    style,
                    5,
                    WorkspaceAnimStyle::Bouncy,
                    &palette,
                )
                .unwrap();
                assert_eq!(ink.is_horizontal(), horizontal);

                let slots: Vec<_> = ink.slots().collect();
                assert_eq!(slots.len(), 3);

                // Monotonic ordering and exact outer bounds.
                if horizontal {
                    assert!((ink.bounds.h - diameter).abs() < 1e-3);
                    assert!((slots[0].x - ink.inset).abs() < 1e-3);
                    for pair in slots.windows(2) {
                        assert!(pair[1].x > pair[0].x + pair[0].w);
                    }
                    assert!((slots.last().unwrap().x + slots.last().unwrap().w + ink.inset - ink.bounds.w).abs() < 1e-3);
                    assert!(slots.iter().all(|s| (s.h - diameter).abs() < 1e-3));
                } else {
                    assert!((ink.bounds.w - diameter).abs() < 1e-3);
                    assert!((slots[0].y - ink.inset).abs() < 1e-3);
                    for pair in slots.windows(2) {
                        assert!(pair[1].y > pair[0].y + pair[0].h);
                    }
                    assert!((slots.last().unwrap().bottom() + ink.inset - ink.bounds.h).abs() < 1e-3);
                    assert!(slots.iter().all(|s| (s.w - diameter).abs() < 1e-3));
                }

                // Style-specific slot invariants.
                match style {
                    WorkspaceStyle::Apps => {
                        assert_eq!(ink.slots[0].icons(), ["web"]);
                        assert!(ink.slots[1].icons().is_empty());
                        assert_eq!(ink.slots[2].icons().len(), 5);
                        let expected_len = if horizontal {
                            let isz: f32 = if compact { 12. } else { 14. };
                            let step: f32 = if compact { 14. } else { 17. };
                            let pad: f32 = if compact { 3.5 } else { 5. };
                            (isz + 4. * step + pad * 2.0).max(diameter)
                        } else {
                            diameter + 4. * row_step
                        };
                        let expected_gap = if horizontal {
                            if compact { 5. } else { 6. }
                        } else {
                            group_gap
                        };
                        assert!((ink.slots[2].len - expected_len).abs() < 1e-3);
                        assert!((ink.slots[1].pos - (ink.slots[0].pos + ink.slots[0].len) - expected_gap).abs() < 1e-3);
                    }
                    WorkspaceStyle::Single => {
                        assert_eq!(ink.slots[0].icons(), ["web"]);
                        assert!(ink.slots[1].icons().is_empty());
                        assert_eq!(ink.slots[2].icons(), ["code"]);
                        assert!(ink.slots.iter().all(|s| (s.len - diameter).abs() < 1e-3));
                        assert!((ink.slots[1].pos - (ink.slots[0].pos + ink.slots[0].len) - empty_gap).abs() < 1e-3);
                    }
                    WorkspaceStyle::Dots => {
                        let inactive_len = if compact { 8.5 } else { 10. };
                        let active_len = if compact { 20. } else { 24. };
                        assert!((ink.slots[0].len - active_len).abs() < 1e-3);
                        assert!((ink.slots[1].len - inactive_len).abs() < 1e-3);
                        assert!((ink.slots[2].len - inactive_len).abs() < 1e-3);
                        assert!(ink.slots.iter().all(|s| s.icons().is_empty()));
                        assert!((ink.indicator_cross_size() - if compact { 6.5 } else { 7.5 }).abs() < 1e-3);
                    }
                    WorkspaceStyle::Numbers => {
                        assert_eq!(ink.slots[0].label_str(), "1");
                        assert_eq!(ink.slots[1].label_str(), "2");
                        assert_eq!(ink.slots[2].label_str(), "3");
                        assert!(ink.slots.iter().all(|s| (s.len - diameter).abs() < 1e-3));
                    }
                    WorkspaceStyle::Letters => {
                        assert_eq!(ink.slots[0].label_str(), "A");
                        assert_eq!(ink.slots[1].label_str(), "B");
                        assert_eq!(ink.slots[2].label_str(), "C");
                        assert!(ink.slots.iter().all(|s| (s.len - diameter).abs() < 1e-3));
                    }
                    WorkspaceStyle::Pacman => {
                        let dot_len = if compact { 12. } else { 14. };
                        assert!((ink.slots[0].len - diameter).abs() < 1e-3);
                        assert!((ink.slots[1].len - dot_len).abs() < 1e-3);
                        assert!((ink.slots[2].len - dot_len).abs() < 1e-3);
                        assert!((ink.indicator_cross_size() - diameter).abs() < 1e-3);
                    }
                    WorkspaceStyle::Lines => {
                        let inactive_len = if compact { 10. } else { 12. };
                        let active_len = if compact { 22. } else { 26. };
                        assert!((ink.slots[0].len - active_len).abs() < 1e-3);
                        assert!((ink.slots[1].len - inactive_len).abs() < 1e-3);
                        assert!((ink.slots[2].len - inactive_len).abs() < 1e-3);
                        assert!((ink.indicator_cross_size() - if compact { 3.5 } else { 4.2 }).abs() < 1e-3);
                    }
                }

                // place() centers bounds inside pill and initializes/updates trail bounds.
                let pill = if horizontal {
                    RectF::new(20., 10., ink.bounds.w, cross)
                } else {
                    RectF::new(10., 20., cross, ink.bounds.h)
                };
                let mut trail = WorkspaceTrailAnim::new();
                ink.place(pill, 0, &mut trail, true);
                assert!((ink.bounds.x - (pill.x + (pill.w - ink.bounds.w) * 0.5)).abs() < 1e-3);
                assert!((ink.bounds.y - (pill.y + (pill.h - ink.bounds.h) * 0.5)).abs() < 1e-3);
                assert!(trail.initialized);
                assert!((trail.start.to - ink.slots[0].pos).abs() < 1e-3);
                assert!((trail.end.to - (ink.slots[0].pos + ink.slots[0].len)).abs() < 1e-3);

                ink.place(pill, 2, &mut trail, true);
                assert!(trail.is_active());
                assert!((trail.start.to - ink.slots[2].pos).abs() < 1e-3);
                assert!((trail.end.to - (ink.slots[2].pos + ink.slots[2].len)).abs() < 1e-3);
            }
        }
    }
}

#[test]
fn workspaces_render_all_styles_offscreen_d2d() -> Result<()> {
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Factory1, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapCacheOnLoad,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };

    let all_styles = [
        WorkspaceStyle::Apps,
        WorkspaceStyle::Single,
        WorkspaceStyle::Dots,
        WorkspaceStyle::Numbers,
        WorkspaceStyle::Letters,
        WorkspaceStyle::Pacman,
        WorkspaceStyle::Lines,
    ];
    let monitor = test_monitor();
    let palette = M3DarkPalette::caelestia_default();

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let fonts = FontEngine::new()?;
        let bitmap = wic.CreateBitmap(512, 512, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let target = factory.CreateWicBitmapRenderTarget(&bitmap, &D2D1_RENDER_TARGET_PROPERTIES::default())?;
        let dc: ID2D1DeviceContext = target.cast()?;

        for style in all_styles {
            for horizontal in [false, true] {
                for compact in [false, true] {
                    let cross = if compact { 30. } else { 40. };
                    let mut ink = WorkspaceInk::layout_styled(
                        &monitor,
                        horizontal,
                        compact,
                        cross,
                        1.0,
                        style,
                        5,
                        WorkspaceAnimStyle::Snappy,
                        &palette,
                    )
                    .unwrap();
                    let pill = if horizontal {
                        RectF::new(0., 0., ink.bounds.w, cross)
                    } else {
                        RectF::new(0., 0., cross, ink.bounds.h)
                    };
                    let mut trail = WorkspaceTrailAnim::new();
                    ink.place(pill, 1, &mut trail, true);

                    dc.BeginDraw();
                    dc.SetTransform(&Matrix3x2::identity());
                    dc.Clear(Some(&col(palette.surface)));
                    ink.draw_base(&dc, &fonts, &palette, Some(1))?;
                    ink.paint(&dc, POINT { x: 0, y: 0 }, &fonts)?;
                    dc.EndDraw(None, None)?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn workspaces_export_all_styles_preview_sheets() -> Result<()> {
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Factory1, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    };
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppPBGRA,
        IWICImagingFactory, WICBitmapCacheOnLoad, WICBitmapEncoderNoCache,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };

    let all_styles = [
        ("Apps", WorkspaceStyle::Apps),
        ("Single", WorkspaceStyle::Single),
        ("Dots", WorkspaceStyle::Dots),
        ("Numbers", WorkspaceStyle::Numbers),
        ("Letters", WorkspaceStyle::Letters),
        ("Pacman", WorkspaceStyle::Pacman),
        ("Lines", WorkspaceStyle::Lines),
    ];

    let mut monitor = MotionWmMonitorState::default();
    monitor.workspaces = vec![Default::default(); 4];
    monitor.active_workspace_idx = 1;
    monitor.workspaces[0].display_name = "1".into();
    monitor.workspaces[0].window_processes = vec!["chrome".into()];
    monitor.workspaces[1].display_name = "2".into();
    monitor.workspaces[1].window_processes = vec!["T3 Code".into(), "Spotify".into(), "pwsh".into()];
    monitor.workspaces[2].display_name = "3".into();
    monitor.workspaces[2].window_processes = vec!["Discord".into()];
    monitor.workspaces[3].display_name = "4".into();

    let palette = M3DarkPalette::caelestia_default();
    let scale = 2.0_f32;
    let out_dir = std::env::var_os("SHELL_RENDER_DIR");

    let save_png = |wic: &IWICImagingFactory,
                    bitmap: &windows::Win32::Graphics::Imaging::IWICBitmap,
                    w: u32,
                    h: u32,
                    name: &str|
     -> Result<()> {
        let Some(ref dir) = out_dir else {
            return Ok(());
        };
        let path = std::path::Path::new(dir).join(name);
        unsafe {
            let stream = wic.CreateStream()?;
            stream.InitializeFromFilename(
                &windows::core::HSTRING::from(path.as_os_str()),
                windows::Win32::Foundation::GENERIC_WRITE.0,
            )?;
            let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.unwrap();
            frame.Initialize(None)?;
            frame.SetSize(w, h)?;
            frame.WriteSource(bitmap, std::ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;
        }
        Ok(())
    };

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let fonts = FontEngine::new()?;

        // Horizontal sheet: all 7 styles stacked cleanly inside dark bar pills.
        let (hw, hh) = ((340.0 * scale) as u32, (380.0 * scale) as u32);
        let h_bmp = wic.CreateBitmap(hw, hh, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let h_target = factory.CreateWicBitmapRenderTarget(&h_bmp, &D2D1_RENDER_TARGET_PROPERTIES::default())?;
        let h_dc: ID2D1DeviceContext = h_target.cast()?;
        h_dc.BeginDraw();
        h_dc.SetTransform(&Matrix3x2::identity());
        h_dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        h_dc.Clear(Some(&col(palette.surface)));
        let cross_h = 34.0 * scale;
        let row_h = 48.0 * scale;
        for (idx, (label, style)) in all_styles.iter().enumerate() {
            let y = 20.0 * scale + idx as f32 * row_h;
            let lbl_rect = RectF::new(16.0 * scale, y, 76.0 * scale, cross_h);
            draw_text(
                &h_dc,
                &fonts,
                label,
                FAMILY_SANS,
                12.5 * scale,
                FontEngine::weight_medium(),
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                lbl_rect,
                palette.on_surface_variant,
                false,
            )?;
            let mut ink = WorkspaceInk::layout_styled(
                &monitor,
                true,
                false,
                cross_h,
                scale,
                *style,
                5,
                WorkspaceAnimStyle::Smooth,
                &palette,
            )
            .unwrap();
            let pill = RectF::new(100.0 * scale, y, ink.bounds.w, cross_h);
            let bg = brush(&h_dc, palette.surface_container_high)?;
            h_dc.FillRoundedRectangle(&rrect(pill, cross_h * 0.5), &bg);
            let stroke = brush(&h_dc, palette.outline_variant.with_alpha(0.3))?;
            h_dc.DrawRoundedRectangle(&rrect(pill, cross_h * 0.5), &stroke, 1.0 * scale, None);
            let mut trail = WorkspaceTrailAnim::new();
            ink.place(pill, monitor.active_workspace_idx, &mut trail, false);
            ink.draw_base(&h_dc, &fonts, &palette, Some(monitor.active_workspace_idx))?;
        }
        h_dc.EndDraw(None, None)?;
        save_png(&wic, &h_bmp, hw, hh, "ws_styles_horiz.png")?;

        // Vertical sheet: all 7 styles side-by-side inside dark vertical bar pills.
        let (vw, vh) = ((460.0 * scale) as u32, (280.0 * scale) as u32);
        let v_bmp = wic.CreateBitmap(vw, vh, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        let v_target = factory.CreateWicBitmapRenderTarget(&v_bmp, &D2D1_RENDER_TARGET_PROPERTIES::default())?;
        let v_dc: ID2D1DeviceContext = v_target.cast()?;
        v_dc.BeginDraw();
        v_dc.SetTransform(&Matrix3x2::identity());
        v_dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        v_dc.Clear(Some(&col(palette.surface)));
        let cross_v = 40.0 * scale;
        let col_w = 60.0 * scale;
        for (idx, (label, style)) in all_styles.iter().enumerate() {
            let x = 20.0 * scale + idx as f32 * col_w;
            let lbl_rect = RectF::new(x - 10.0 * scale, 12.0 * scale, cross_v + 20.0 * scale, 22.0 * scale);
            draw_text(
                &v_dc,
                &fonts,
                label,
                FAMILY_SANS,
                11.0 * scale,
                FontEngine::weight_medium(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                lbl_rect,
                palette.on_surface_variant,
                false,
            )?;
            let mut ink = WorkspaceInk::layout_styled(
                &monitor,
                false,
                false,
                cross_v,
                scale,
                *style,
                5,
                WorkspaceAnimStyle::Smooth,
                &palette,
            )
            .unwrap();
            let pill = RectF::new(x, 42.0 * scale, cross_v, ink.bounds.h);
            let bg = brush(&v_dc, palette.surface_container_high)?;
            v_dc.FillRoundedRectangle(&rrect(pill, cross_v * 0.5), &bg);
            let stroke = brush(&v_dc, palette.outline_variant.with_alpha(0.3))?;
            v_dc.DrawRoundedRectangle(&rrect(pill, cross_v * 0.5), &stroke, 1.0 * scale, None);
            let mut trail = WorkspaceTrailAnim::new();
            ink.place(pill, monitor.active_workspace_idx, &mut trail, false);
            ink.draw_base(&v_dc, &fonts, &palette, Some(monitor.active_workspace_idx))?;
        }
        v_dc.EndDraw(None, None)?;
        save_png(&wic, &v_bmp, vw, vh, "ws_styles_vert.png")?;
    }
    Ok(())
}

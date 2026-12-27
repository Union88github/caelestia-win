//! The Media page: the visualizer scene beside the track, controls, and lyrics.
use super::*;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_PARAGRAPH_ALIGNMENT_FAR, DWRITE_TEXT_ALIGNMENT_TRAILING, IDWriteTextFormat,
    IDWriteTextLayout,
};

const INSTRUMENTAL_MARK: &str = "♪  •  •  •";

pub(super) fn draw(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    snap: &RenderSnapshot<'_>,
    card_r: RectF,
    card_bg: Rgba,
    card_rim: Rgba,
    scale: f32,
    cache: &RenderCache,
    playback: &PlaybackMotion,
    dashboard: &Dashboard,
    viz_phase: f32,
    audio_peak: f32,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let dp = |v: f32| v * scale;
    fill_m3_card(dc, card_r, dp(26.0), card_bg, card_rim, scale)?;
    let scene = RectF::new(
        card_r.x + dp(8.0),
        card_r.y + dp(8.0),
        card_r.w * 0.43,
        card_r.h - dp(16.0),
    );
    media_scene::draw(dc, snap, scene, scale, cache, viz_phase, audio_peak)?;

    let lyrics = snap.lyrics.filter(|l| {
        snap.config.media.lyrics
            && snap.media.active
            && l.lines.iter().any(|line| !line.text.is_empty())
    });

    if let Some(lyrics) = lyrics
        && dashboard.lyrics_open
    {
        return draw_full_lyrics(
            dc,
            fonts,
            snap,
            card_r,
            scene,
            scale,
            lyrics,
            dashboard.lyrics_scroll,
            hovered_panel_idx,
            out_hits,
        );
    }

    draw_controls(
        dc,
        fonts,
        snap,
        card_r,
        scene,
        scale,
        cache,
        playback,
        lyrics,
        hovered_panel_idx,
        out_hits,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_controls(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    snap: &RenderSnapshot<'_>,
    card_r: RectF,
    scene: RectF,
    scale: f32,
    cache: &RenderCache,
    playback: &PlaybackMotion,
    lyrics: Option<&Lyrics>,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let pal = snap.palette;
    let dp = |v: f32| v * scale;
    let inner_h = card_r.h;
    let rx = scene.right() + dp(16.0);
    let rw = card_r.right() - rx - dp(24.0);
    let m_title = if snap.media.active { &snap.media.title } else { "Nothing playing" };
    let m_artist = if snap.media.active { &snap.media.artist } else { "Start playback in a media app" };
    let elapsed = snap.media.timeline.as_ref().map_or(0.0, media_timeline_elapsed);

    let (prog_y, trans_y, vol_y) = match lyrics {
        Some(l) if l.synced => {
            draw_text(
                dc, fonts, m_title, FAMILY_SANS, dp(22.0),
                FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_FAR,
                RectF::new(rx, card_r.y + dp(12.0), rw, dp(56.0)), pal.on_surface, true,
            )?;
            draw_text(
                dc, fonts, m_artist, FAMILY_SANS, dp(14.5),
                FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                RectF::new(rx, card_r.y + dp(72.0), rw, dp(21.0)), pal.primary, false,
            )?;

            let mid_top = card_r.y + dp(96.0);
            let vol_y = card_r.bottom() - dp(74.0);
            let mid_h = (vol_y - mid_top - dp(4.0)).max(dp(180.0));
            let pill_r = RectF::new(rx + dp(8.0), mid_top + mid_h * 0.03, rw - dp(16.0), dp(60.0));
            draw_synced_preview(dc, fonts, pal, pill_r, scale, l, elapsed, hovered_panel_idx, out_hits)?;

            (mid_top + mid_h * 0.38, mid_top + mid_h * 0.77, vol_y)
        }
        Some(_) => {
            let anchor = card_r.y + inner_h * 0.20;
            draw_text(
                dc, fonts, m_title, FAMILY_SANS, dp(23.0),
                FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_FAR,
                RectF::new(rx, anchor - dp(58.0), rw, dp(58.0)), pal.on_surface, true,
            )?;
            draw_text(
                dc, fonts, m_artist, FAMILY_SANS, dp(14.5),
                FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                RectF::new(rx, anchor + dp(5.0), rw, dp(22.0)), pal.primary, false,
            )?;
            let chip_w = dp(86.0);
            let chip_h = dp(28.0);
            let chip_r = RectF::new(rx + (rw - chip_w) * 0.5, anchor + dp(33.0), chip_w, chip_h);
            draw_lyrics_chip(dc, fonts, pal, chip_r, scale, hovered_panel_idx, out_hits)?;

            (card_r.y + inner_h * 0.435, card_r.y + inner_h * 0.66, card_r.bottom() - dp(76.0))
        }
        None => {
            draw_text(
                dc, fonts, m_title, FAMILY_SANS, dp(24.0),
                FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_FAR,
                RectF::new(rx, card_r.y + inner_h * 0.23 - dp(62.0), rw, dp(62.0)), pal.on_surface, true,
            )?;
            draw_text(
                dc, fonts, m_artist, FAMILY_SANS, dp(15.0),
                FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                RectF::new(rx, card_r.y + inner_h * 0.23 + dp(6.0), rw, dp(24.0)), pal.primary, false,
            )?;

            (card_r.y + inner_h * 0.415, card_r.y + inner_h * 0.645, card_r.bottom() - dp(78.0))
        }
    };

    playback::transport(
        dc,
        cache,
        pal,
        playback,
        Vector2::new(rx + rw * 0.5, trans_y),
        scale,
        false,
        hovered_panel_idx,
        out_hits,
    )?;

    if let Some(timeline) = &snap.media.timeline {
        let ratio = media_progress_frac(elapsed, timeline.duration);
        let track = RectF::new(rx + dp(24.0), prog_y, rw - dp(48.0), dp(6.0));
        let rail = brush(dc, pal.surface_container_highest)?;
        let ink = brush(dc, pal.primary)?;
        let fill = RectF::new(track.x, prog_y, track.w * ratio, track.h);
        let seekable = snap.media.can_seek && timeline.duration > 0.0;
        let thumb = if seekable && hovered_panel_idx == Some(out_hits.len()) { dp(8.5) } else { dp(6.0) };
        unsafe {
            dc.FillRoundedRectangle(&rrect(track, dp(3.0)), &rail);
            dc.FillRoundedRectangle(&rrect(fill, dp(3.0)), &ink);
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: Vector2::new(fill.right(), prog_y + dp(3.0)),
                    radiusX: thumb,
                    radiusY: thumb,
                },
                &ink,
            );
        }
        if seekable {
            out_hits.push(PanelHitRegion {
                rect: RectF::new(track.x, prog_y - dp(12.0), track.w, dp(30.0)),
                action: PanelClickAction::MediaSeek,
            });
        }
        for (x, secs) in [(track.x, elapsed), (track.right() - dp(64.0), timeline.duration)] {
            let t = secs as u64;
            draw_text(
                dc, fonts, &format!("{}:{:02}", t / 60, t % 60), FAMILY_RUBIK, dp(13.0),
                FontEngine::weight_medium(),
                if x == track.x { DWRITE_TEXT_ALIGNMENT_LEADING } else { DWRITE_TEXT_ALIGNMENT_TRAILING },
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                RectF::new(x, prog_y + dp(14.0), dp(64.0), dp(20.0)),
                pal.secondary, false,
            )?;
        }
    } else if snap.media.active && !snap.media.album.is_empty() && lyrics.is_none() {
        draw_text(
            dc, fonts, &snap.media.album, FAMILY_SANS, dp(14.0), FontEngine::weight_medium(),
            DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            RectF::new(rx, card_r.y + inner_h * 0.39, rw, dp(28.0)), pal.secondary, false,
        )?;
    }

    let vol_r = RectF::new(rx, vol_y, rw, dp(60.0));
    panels::media_slider(
        dc,
        fonts,
        snap,
        vol_r,
        scale,
        Hover { index: hovered_panel_idx, strength: 1.0 },
        out_hits,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_synced_preview(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    pal: &M3DarkPalette,
    pill_r: RectF,
    scale: f32,
    lyrics: &Lyrics,
    elapsed: f64,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let dp = |v: f32| v * scale;
    let hovered = hovered_panel_idx == Some(out_hits.len());
    let bg = brush(dc, pal.surface_container_high.with_alpha(0.62))?;
    let rim = brush(dc, pal.outline_variant.with_alpha(if hovered { 0.45 } else { 0.24 }))?;
    let accent = brush(dc, pal.primary)?;
    let rr = rrect(pill_r, dp(16.0));
    unsafe {
        dc.FillRoundedRectangle(&rr, &bg);
        if hovered {
            let wash = brush(dc, pal.primary.with_alpha(0.11))?;
            dc.FillRoundedRectangle(&rr, &wash);
        }
        dc.DrawRoundedRectangle(&rr, &rim, dp(1.0).max(1.0), None);
        let bar = RectF::new(pill_r.x + dp(10.0), pill_r.y + dp(12.0), dp(3.0), pill_r.h - dp(24.0));
        dc.FillRoundedRectangle(&rrect(bar, dp(1.5)), &accent);
    }

    let icon_r = RectF::new(pill_r.right() - dp(30.0), pill_r.y, dp(22.0), pill_r.h);
    draw_text(
        dc, fonts, "open_in_full", FAMILY_ICONS, dp(14.5),
        FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        icon_r,
        if hovered { pal.primary } else { pal.on_surface_variant.with_alpha(0.50) },
        false,
    )?;

    let cur_idx = lyrics.line_at(elapsed);
    let cur_raw = cur_idx
        .and_then(|i| lyrics.lines.get(i))
        .map(|l| l.text.as_str())
        .unwrap_or("");
    let search_from = cur_idx.map_or(0, |i| i + 1);
    let next_text = lyrics.lines[search_from..]
        .iter()
        .find(|l| !l.text.is_empty())
        .map(|l| l.text.as_str());

    let (cur_text, cur_col) = if cur_raw.is_empty() {
        (INSTRUMENTAL_MARK, pal.primary.with_alpha(0.88))
    } else {
        (cur_raw, pal.on_surface)
    };

    let tx = pill_r.x + dp(21.0);
    let tw = (pill_r.w - dp(54.0)).max(dp(40.0));
    if let Some(next) = next_text {
        draw_text(
            dc, fonts, cur_text, FAMILY_SANS, dp(13.5),
            FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            RectF::new(tx, pill_r.y + dp(9.0), tw, dp(21.0)), cur_col, false,
        )?;
        draw_text(
            dc, fonts, next, FAMILY_SANS, dp(12.0),
            FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            RectF::new(tx, pill_r.y + dp(32.0), tw, dp(19.0)),
            pal.on_surface_variant.with_alpha(0.65),
            false,
        )?;
    } else {
        draw_text(
            dc, fonts, cur_text, FAMILY_SANS, dp(14.0),
            FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            RectF::new(tx, pill_r.y + dp(10.0), tw, pill_r.h - dp(20.0)), cur_col, false,
        )?;
    }

    out_hits.push(PanelHitRegion { rect: pill_r, action: PanelClickAction::LyricsToggle });
    Ok(())
}

fn draw_lyrics_chip(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    pal: &M3DarkPalette,
    chip_r: RectF,
    scale: f32,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let dp = |v: f32| v * scale;
    let hovered = hovered_panel_idx == Some(out_hits.len());
    let bg = brush(dc, pal.surface_container_high.with_alpha(0.82))?;
    let rim = brush(dc, pal.outline_variant.with_alpha(if hovered { 0.55 } else { 0.30 }))?;
    let rr = rrect(chip_r, chip_r.h * 0.5);
    unsafe {
        dc.FillRoundedRectangle(&rr, &bg);
        if hovered {
            let wash = brush(dc, pal.primary.with_alpha(0.14))?;
            dc.FillRoundedRectangle(&rr, &wash);
        }
        dc.DrawRoundedRectangle(&rr, &rim, dp(1.0).max(1.0), None);
    }
    draw_text(
        dc, fonts, "lyrics", FAMILY_ICONS, dp(14.5),
        FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        RectF::new(chip_r.x + dp(13.0), chip_r.y, dp(18.0), chip_r.h), pal.primary, false,
    )?;
    draw_text(
        dc, fonts, "Lyrics", FAMILY_SANS, dp(12.5),
        FontEngine::weight_medium(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        RectF::new(chip_r.x + dp(35.0), chip_r.y, chip_r.w - dp(44.0), chip_r.h),
        if hovered { pal.primary } else { pal.on_surface },
        false,
    )?;
    out_hits.push(PanelHitRegion { rect: chip_r, action: PanelClickAction::LyricsToggle });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_full_lyrics(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    snap: &RenderSnapshot<'_>,
    card_r: RectF,
    scene: RectF,
    scale: f32,
    lyrics: &Lyrics,
    lyrics_scroll: usize,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let pal = snap.palette;
    let dp = |v: f32| v * scale;
    let rx = scene.right() + dp(14.0);
    let rw = card_r.right() - rx - dp(16.0);
    let top = card_r.y + dp(14.0);
    let bottom = card_r.bottom() - dp(14.0);

    // Compact header with track identity, reachable play/pause, and close.
    let btn_sz = dp(34.0);
    let btn_gap = dp(8.0);
    let close_r = RectF::new(rx + rw - btn_sz, top + dp(4.0), btn_sz, btn_sz);
    let play_r = RectF::new(close_r.x - btn_gap - btn_sz, top + dp(4.0), btn_sz, btn_sz);
    let title_w = (play_r.x - rx - dp(12.0)).max(dp(40.0));

    draw_text(
        dc, fonts, &snap.media.title, FAMILY_SANS, dp(15.5),
        FontEngine::weight_semibold(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        RectF::new(rx + dp(4.0), top, title_w, dp(22.0)), pal.on_surface, false,
    )?;
    draw_text(
        dc, fonts, &snap.media.artist, FAMILY_SANS, dp(12.5),
        FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        RectF::new(rx + dp(4.0), top + dp(22.0), title_w, dp(18.0)), pal.primary, false,
    )?;

    // Play/pause button
    let play_hovered = hovered_panel_idx == Some(out_hits.len());
    let primary_br = brush(dc, pal.primary)?;
    let play_center = Vector2::new(play_r.x + btn_sz * 0.5, play_r.y + btn_sz * 0.5);
    let play_rad = btn_sz * 0.5;
    unsafe {
        if play_hovered {
            let halo = brush(dc, pal.primary.with_alpha(0.22))?;
            dc.FillEllipse(
                &D2D1_ELLIPSE { point: play_center, radiusX: play_rad + dp(3.0), radiusY: play_rad + dp(3.0) },
                &halo,
            );
        }
        dc.FillEllipse(
            &D2D1_ELLIPSE { point: play_center, radiusX: play_rad, radiusY: play_rad },
            &primary_br,
        );
    }
    draw_text(
        dc, fonts, if snap.media.playing { "pause" } else { "play_arrow" }, FAMILY_ICONS, dp(19.0),
        FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        play_r, pal.on_primary, false,
    )?;
    out_hits.push(PanelHitRegion { rect: play_r, action: PanelClickAction::MediaPlayPause });

    // Close button -> LyricsToggle
    let close_hovered = hovered_panel_idx == Some(out_hits.len());
    let close_bg = brush(dc, pal.surface_container_high)?;
    let close_center = Vector2::new(close_r.x + btn_sz * 0.5, close_r.y + btn_sz * 0.5);
    unsafe {
        dc.FillEllipse(
            &D2D1_ELLIPSE { point: close_center, radiusX: play_rad, radiusY: play_rad },
            &close_bg,
        );
        if close_hovered {
            let wash = brush(dc, pal.primary.with_alpha(0.16))?;
            dc.FillEllipse(
                &D2D1_ELLIPSE { point: close_center, radiusX: play_rad, radiusY: play_rad },
                &wash,
            );
        }
    }
    draw_text(
        dc, fonts, "close", FAMILY_ICONS, dp(17.0),
        FontEngine::weight_normal(), DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        close_r, if close_hovered { pal.primary } else { pal.on_surface_variant }, false,
    )?;
    out_hits.push(PanelHitRegion { rect: close_r, action: PanelClickAction::LyricsToggle });

    // Slim live progress hairline (or subtle divider when no timeline)
    let div_y = top + dp(47.0);
    let elapsed = snap.media.timeline.as_ref().map_or(0.0, media_timeline_elapsed);
    if let Some(timeline) = &snap.media.timeline {
        let ratio = media_progress_frac(elapsed, timeline.duration);
        let track = RectF::new(rx + dp(4.0), div_y, rw - dp(8.0), dp(3.0));
        let rail = brush(dc, pal.surface_container_highest)?;
        let fill = RectF::new(track.x, track.y, track.w * ratio, track.h);
        unsafe {
            dc.FillRoundedRectangle(&rrect(track, dp(1.5)), &rail);
            if fill.w > 0.5 {
                dc.FillRoundedRectangle(&rrect(fill, dp(1.5)), &primary_br);
            }
        }
    } else {
        let line_br = brush(dc, pal.outline_variant.with_alpha(0.28))?;
        let line_r = RectF::new(rx + dp(4.0), div_y + dp(1.0), rw - dp(8.0), (1.0 * scale).max(1.0));
        unsafe { dc.FillRectangle(&rect_d2d(line_r), &line_br) };
    }

    let viewport = RectF::new(rx, div_y + dp(10.0), rw, (bottom - (div_y + dp(10.0))).max(dp(80.0)));
    unsafe {
        dc.PushAxisAlignedClip(&rect_d2d(viewport), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    }
    let result = if lyrics.synced {
        draw_synced_viewport(
            dc, fonts, pal, &primary_br, viewport, scale, lyrics, elapsed,
            snap.media.can_seek, hovered_panel_idx, out_hits,
        )
    } else {
        draw_unsynced_viewport(dc, fonts, pal, viewport, scale, lyrics, lyrics_scroll)
    };
    unsafe {
        dc.PopAxisAlignedClip();
    }
    result
}

fn measure_line(
    fonts: &FontEngine,
    fmt: &IDWriteTextFormat,
    text: &str,
    max_w: f32,
    max_h: f32,
    min_h: f32,
) -> Result<(IDWriteTextLayout, f32)> {
    let layout = fonts.layout(fmt, text, max_w, max_h)?;
    let mut metrics = Default::default();
    unsafe { layout.GetMetrics(&mut metrics)? };
    Ok((layout, metrics.height.clamp(min_h, max_h)))
}

fn clamp_to_viewport(r: RectF, vp: RectF) -> Option<RectF> {
    let x0 = r.x.max(vp.x);
    let y0 = r.y.max(vp.y);
    let x1 = r.right().min(vp.right());
    let y1 = r.bottom().min(vp.bottom());
    if x1 > x0 && y1 > y0 {
        Some(RectF::new(x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_synced_viewport(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    pal: &M3DarkPalette,
    accent_br: &ID2D1SolidColorBrush,
    vp: RectF,
    scale: f32,
    lyrics: &Lyrics,
    elapsed: f64,
    can_seek: bool,
    hovered_panel_idx: Option<usize>,
    out_hits: &mut Vec<PanelHitRegion>,
) -> Result<()> {
    let dp = |v: f32| v * scale;
    let active_ink = brush(dc, pal.on_surface)?;
    let dim_ink = brush(dc, pal.on_surface_variant)?;
    let active_bg = brush(dc, pal.primary.with_alpha(0.11))?;
    let hover_bg = brush(dc, pal.primary.with_alpha(0.08))?;

    let fmt_active = fonts.create_format(
        FAMILY_SANS, dp(16.0), FontEngine::weight_semibold(),
        DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, true,
    )?;
    let fmt_normal = fonts.create_format(
        FAMILY_SANS, dp(14.0), FontEngine::weight_normal(),
        DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, true,
    )?;

    let text_x = vp.x + dp(16.0);
    let text_w = (vp.w - dp(28.0)).max(dp(40.0));
    let max_line_h = dp(112.0);
    let line_gap = dp(8.0);
    let active_pad_v = dp(9.0);
    let row_pad_v = dp(5.0);
    let center_y = vp.y + vp.h * 0.45;

    let cur_opt = lyrics.line_at(elapsed);
    let (cur_bottom, next_start) = match cur_opt {
        Some(cur_idx) => {
            let raw = lyrics.lines[cur_idx].text.as_str();
            let instrumental = raw.is_empty();
            let display = if instrumental { INSTRUMENTAL_MARK } else { raw };
            let (layout, text_h) = measure_line(fonts, &fmt_active, display, text_w, max_line_h, dp(22.0))?;
            let box_h = text_h + active_pad_v * 2.0;
            let top = center_y - box_h * 0.5;
            let pill = RectF::new(vp.x + dp(2.0), top, vp.w - dp(4.0), box_h);
            let seekable_here = can_seek && !instrumental;
            let hovered = seekable_here && hovered_panel_idx == Some(out_hits.len());
            unsafe {
                dc.FillRoundedRectangle(&rrect(pill, dp(12.0)), &active_bg);
                if hovered {
                    dc.FillRoundedRectangle(&rrect(pill, dp(12.0)), &hover_bg);
                }
                let bar = RectF::new(vp.x + dp(6.0), top + dp(8.0), dp(3.0), (box_h - dp(16.0)).max(dp(10.0)));
                dc.FillRoundedRectangle(&rrect(bar, dp(1.5)), accent_br);
                let ink = if instrumental { accent_br } else { &active_ink };
                ink.SetOpacity(1.0);
                dc.DrawTextLayout(Vector2::new(text_x, top + active_pad_v), &layout, ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
            }
            if seekable_here
                && let Some(hit) = clamp_to_viewport(pill, vp)
                && hit.h >= dp(12.0)
            {
                out_hits.push(PanelHitRegion {
                    rect: hit,
                    action: PanelClickAction::LyricSeek(lyrics.lines[cur_idx].time as f32),
                });
            }

            // Walk upward for past lines (already sung), stopping before a line would clip the top edge.
            let mut cursor_bottom = top - line_gap;
            for i in (0..cur_idx).rev() {
                if cursor_bottom <= vp.y {
                    break;
                }
                let line = &lyrics.lines[i];
                if line.text.is_empty() {
                    cursor_bottom -= dp(12.0);
                    continue;
                }
                let (layout, text_h) = measure_line(fonts, &fmt_normal, &line.text, text_w, max_line_h, dp(19.0))?;
                let row_h = text_h + row_pad_v * 2.0;
                let row_top = cursor_bottom - row_h;
                if row_top < vp.y {
                    break;
                }
                let row = RectF::new(vp.x + dp(2.0), row_top, vp.w - dp(4.0), row_h);
                let hit = can_seek.then(|| clamp_to_viewport(row, vp)).flatten().filter(|h| h.h >= dp(12.0));
                let hovered = hit.is_some() && hovered_panel_idx == Some(out_hits.len());
                let dist = cur_idx - i;
                let base_alpha = match dist {
                    1 => 0.50,
                    2 => 0.35,
                    _ => 0.23,
                };
                let row_cy = row_top + row_h * 0.5;
                let edge_fade = ((row_cy - vp.y) / dp(42.0)).clamp(0.45, 1.0);
                unsafe {
                    if hovered {
                        dc.FillRoundedRectangle(&rrect(row, dp(10.0)), &hover_bg);
                        active_ink.SetOpacity(0.95);
                        dc.DrawTextLayout(Vector2::new(text_x, row_top + row_pad_v), &layout, &active_ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                    } else {
                        dim_ink.SetOpacity(base_alpha * edge_fade);
                        dc.DrawTextLayout(Vector2::new(text_x, row_top + row_pad_v), &layout, &dim_ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                    }
                }
                if let Some(hit_rect) = hit {
                    out_hits.push(PanelHitRegion {
                        rect: hit_rect,
                        action: PanelClickAction::LyricSeek(line.time as f32),
                    });
                }
                cursor_bottom = row_top - line_gap;
            }

            (top + box_h, cur_idx + 1)
        }
        None => {
            // Before the first timestamped line: place a gentle intro cue near the top so upcoming lines fill the sheet.
            let (layout, text_h) = measure_line(fonts, &fmt_active, INSTRUMENTAL_MARK, text_w, max_line_h, dp(22.0))?;
            let box_h = text_h + active_pad_v * 2.0;
            let top = vp.y + dp(6.0);
            let pill = RectF::new(vp.x + dp(2.0), top, vp.w - dp(4.0), box_h);
            unsafe {
                dc.FillRoundedRectangle(&rrect(pill, dp(12.0)), &active_bg);
                let bar = RectF::new(vp.x + dp(6.0), top + dp(8.0), dp(3.0), (box_h - dp(16.0)).max(dp(10.0)));
                dc.FillRoundedRectangle(&rrect(bar, dp(1.5)), accent_br);
                accent_br.SetOpacity(0.90);
                dc.DrawTextLayout(Vector2::new(text_x, top + active_pad_v), &layout, accent_br, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                accent_br.SetOpacity(1.0);
            }
            (top + box_h, 0)
        }
    };

    // Walk downward for upcoming lines, stopping before a line would clip the bottom edge.
    let mut cursor_top = cur_bottom + line_gap;
    for i in next_start..lyrics.lines.len() {
        if cursor_top >= vp.bottom() {
            break;
        }
        let line = &lyrics.lines[i];
        if line.text.is_empty() {
            cursor_top += dp(12.0);
            continue;
        }
        let (layout, text_h) = measure_line(fonts, &fmt_normal, &line.text, text_w, max_line_h, dp(19.0))?;
        let row_h = text_h + row_pad_v * 2.0;
        if cursor_top + row_h > vp.bottom() {
            break;
        }
        let row = RectF::new(vp.x + dp(2.0), cursor_top, vp.w - dp(4.0), row_h);
        let hit = can_seek.then(|| clamp_to_viewport(row, vp)).flatten().filter(|h| h.h >= dp(12.0));
        let hovered = hit.is_some() && hovered_panel_idx == Some(out_hits.len());
        let dist = i.saturating_sub(next_start) + 1;
        let base_alpha = match dist {
            1 => 0.78,
            2 => 0.58,
            3 => 0.40,
            4 => 0.28,
            _ => 0.20,
        };
        let row_cy = cursor_top + row_h * 0.5;
        let edge_fade = ((vp.bottom() - row_cy) / dp(42.0)).clamp(0.45, 1.0);
        unsafe {
            if hovered {
                dc.FillRoundedRectangle(&rrect(row, dp(10.0)), &hover_bg);
                active_ink.SetOpacity(0.95);
                dc.DrawTextLayout(Vector2::new(text_x, cursor_top + row_pad_v), &layout, &active_ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
            } else {
                dim_ink.SetOpacity(base_alpha * edge_fade);
                dc.DrawTextLayout(Vector2::new(text_x, cursor_top + row_pad_v), &layout, &dim_ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
            }
        }
        if let Some(hit_rect) = hit {
            out_hits.push(PanelHitRegion {
                rect: hit_rect,
                action: PanelClickAction::LyricSeek(line.time as f32),
            });
        }
        cursor_top += row_h + line_gap;
    }

    Ok(())
}

fn draw_unsynced_viewport(
    dc: &ID2D1DeviceContext,
    fonts: &FontEngine,
    pal: &M3DarkPalette,
    vp: RectF,
    scale: f32,
    lyrics: &Lyrics,
    lyrics_scroll: usize,
) -> Result<()> {
    let dp = |v: f32| v * scale;
    let ink = brush(dc, pal.on_surface)?;
    let fmt = fonts.create_format(
        FAMILY_SANS, dp(14.0), FontEngine::weight_normal(),
        DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, true,
    )?;

    let start = lyrics_scroll.min(lyrics.lines.len().saturating_sub(1));
    let text_x = vp.x + dp(6.0);
    let text_w = (vp.w - dp(20.0)).max(dp(40.0));
    let max_line_h = dp(112.0);
    let mut y = vp.y + dp(4.0);
    let mut visible = 0usize;

    for line in &lyrics.lines[start..] {
        if y >= vp.bottom() {
            break;
        }
        if line.text.is_empty() {
            visible += 1;
            y += dp(14.0);
            continue;
        }
        let (layout, text_h) = measure_line(fonts, &fmt, &line.text, text_w, max_line_h, dp(19.0))?;
        if visible > 0 && y + text_h > vp.bottom() {
            break;
        }
        visible += 1;
        unsafe {
            ink.SetOpacity(0.92);
            dc.DrawTextLayout(Vector2::new(text_x, y), &layout, &ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
        }
        y += text_h + dp(9.0);
    }

    // Subtle scrollbar on the right edge when lyrics exceed one viewport.
    if lyrics.lines.len() > visible || start > 0 {
        let total = lyrics.lines.len().max(1) as f32;
        let vis = visible.max(1) as f32;
        let track_r = RectF::new(vp.right() - dp(4.5), vp.y + dp(6.0), dp(3.0), (vp.h - dp(12.0)).max(dp(20.0)));
        let thumb_h = (track_r.h * (vis / total)).clamp(dp(22.0), track_r.h);
        let max_scroll = lyrics.lines.len().saturating_sub(visible.max(1)).max(1) as f32;
        let frac = (start as f32 / max_scroll).clamp(0.0, 1.0);
        let thumb_r = RectF::new(track_r.x, track_r.y + (track_r.h - thumb_h) * frac, track_r.w, thumb_h);
        let track_br = brush(dc, pal.surface_container_highest.with_alpha(0.45))?;
        let thumb_br = brush(dc, pal.outline.with_alpha(0.65))?;
        unsafe {
            dc.FillRoundedRectangle(&rrect(track_r, dp(1.5)), &track_br);
            dc.FillRoundedRectangle(&rrect(thumb_r, dp(1.5)), &thumb_br);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use caelestia_core::lyrics::{LyricLine, Lyrics};
    use windows::core::Interface;
    use windows::Win32::{
        Graphics::{Direct2D::*, Imaging::*},
        System::Com::*,
    };

    #[test]
    fn lyrics_and_spectrum_hit_regions_respect_config_and_bounds() -> Result<()> {
        let mut config = ShellConfig::default();
        let palette = M3DarkPalette::caelestia_default();
        let audio = AudioState { volume: 0.65, ..Default::default() };
        let synced = Lyrics {
            synced: true,
            lines: vec![
                LyricLine { time: 8.0, text: "Lanterns drift above the harbor pier".into() },
                LyricLine { time: 20.0, text: "Salt wind humming through the cedar eaves and stone wall".into() },
                LyricLine { time: 35.0, text: "Soft lavender reflections across the midnight tide".into() },
            ],
        };
        let unsynced = Lyrics {
            synced: false,
            lines: synced.lines.iter().map(|l| LyricLine { time: 0.0, text: l.text.clone() }).collect(),
        };
        let spectrum = [0.7f32; SPECTRUM_BANDS];
        let base_media = MediaState {
            active: true,
            playing: true,
            can_seek: true,
            timeline: Some(MediaTimeline {
                position: 22.0,
                duration: 180.0,
                rate: 0.0,
                sampled_at: std::time::Instant::now(),
            }),
            title: "The Moon and the Tides".into(),
            artist: "Island Radio".into(),
            ..Default::default()
        };
        let unseekable = MediaState { can_seek: false, ..base_media.clone() };

        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let fonts = FontEngine::new()?;

            for (enabled, open, can_seek, lyr) in [
                (true, false, true, Some(&synced)),
                (true, false, true, Some(&unsynced)),
                (true, true, true, Some(&synced)),
                (true, true, false, Some(&synced)),
                (true, true, true, Some(&unsynced)),
                (false, true, true, Some(&synced)),
            ] {
                config.media.lyrics = enabled;
                let mut dash = Dashboard::new(1920., 1080., 1., 1770.);
                dash.select(1);
                dash.step(1.0);
                dash.lyrics_open = open;
                dash.lyrics_scroll = 1;
                let (dw, dh) = dash.size();
                let bmp = wic.CreateBitmap(dw as u32, dh as u32, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
                let target = factory.CreateWicBitmapRenderTarget(&bmp, &D2D1_RENDER_TARGET_PROPERTIES::default())?;
                let dc: ID2D1DeviceContext = target.cast()?;
                let snap = RenderSnapshot {
                    palette: &palette,
                    wall_luminance: 0.18,
                    config: &config,
                    motionwm: &Default::default(),
                    audio: &audio,
                    media: if can_seek { &base_media } else { &unseekable },
                    network: &Default::default(),
                    bluetooth: &Default::default(),
                    battery: &Default::default(),
                    lock_keys: &Default::default(),
                    weather: &Default::default(),
                    gauges: &Default::default(),
                    notifications: &[],
                    tray_icons: &[],
                    active_icon: None,
                    active_preview: None,
                    brightness_pct: 0.6,
                    wifi_radio: None,
                    keep_awake: false,
                    wifi: &Default::default(),
                    bluetooth_devices: &[],
                    lyrics: lyr,
                    spectrum: &spectrum,
                };
                let mut hits = Vec::new();
                dc.BeginDraw();
                draw_dashboard_panel(
                    &dc, POINT::default(), 0, &fonts, &snap, &dash, &RenderCache::default(),
                    &PlaybackMotion::new(true), 0, 0.5, 0.4, 18., 31., 49., None, &mut hits,
                )?;
                dc.EndDraw(None, None)?;

                for hit in &hits {
                    assert!(hit.rect.x >= 0. && hit.rect.y >= 0. && hit.rect.right() <= dw && hit.rect.bottom() <= dh);
                }
                let has_toggle = hits.iter().any(|h| h.action == PanelClickAction::LyricsToggle);
                let has_seek = hits.iter().any(|h| matches!(h.action, PanelClickAction::LyricSeek(_)));
                let has_play = hits.iter().any(|h| h.action == PanelClickAction::MediaPlayPause);
                assert_eq!(has_toggle, enabled);
                assert!(has_play);
                assert_eq!(has_seek, enabled && open && can_seek && lyr.is_some_and(|l| l.synced));
            }
            CoUninitialize();
        }
        Ok(())
    }
}

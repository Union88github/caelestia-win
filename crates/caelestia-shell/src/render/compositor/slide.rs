use super::{Capsule, GraphicsEngine, MonitorVisualTree, top_left_surface_brush};
use crate::render::{dashboard::{Dashboard, TABS}, draw::PanelHitRegion};
use caelestia_core::color::Rgba;
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::UI::Color;
use windows::UI::Composition::{
    CompositionDrawingSurface, CompositionSurfaceBrush, ContainerVisual, SpriteVisual,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::core::Result;
use windows_numerics::Vector2;
use windows_numerics::Vector3;

/// Pages live only for the current sequence of tab switches. The header
/// samples the selected page. Each body samples the portion below the header.
struct Page {
    body: SpriteVisual,
    surface: CompositionDrawingSurface,
    size: SizeInt32,
    brush: CompositionSurfaceBrush,
    hits: Vec<PanelHitRegion>,
}

pub(super) struct Slide {
    viewport: ContainerVisual,
    header: SpriteVisual,
    underline: Capsule,
    pages: [Option<Page>; TABS],
}

impl Slide {
    pub(super) fn new(gfx: &GraphicsEngine, parent: &SpriteVisual, color: Rgba) -> Result<Self> {
        let c = &gfx.compositor;
        let viewport = c.CreateContainerVisual()?;
        let header = c.CreateSpriteVisual()?;
        viewport.Children()?.InsertAtTop(&header)?;
        let underline = Capsule::new(c, &viewport)?;
        underline
            .visual
            .SetBrush(&c.CreateColorBrushWithColor(Color {
                R: color.r,
                G: color.g,
                B: color.b,
                A: color.a,
            })?)?;
        parent.Children()?.InsertAtTop(&viewport)?;
        parent.SetClip(&c.CreateInsetClip()?)?;
        parent.SetBrush(None)?;
        Ok(Self {
            viewport,
            header,
            underline,
            pages: Default::default(),
        })
    }

    pub(super) fn position(&self, dy: f32) -> Result<()> {
        self.viewport.SetOffset(Vector3::new(0., dy, 0.))
    }

    pub(super) fn update(
        &mut self,
        gfx: &GraphicsEngine,
        dashboard: &Dashboard,
        hits: &mut Vec<PanelHitRegion>,
        mut paint: impl FnMut(
            &ID2D1DeviceContext,
            POINT,
            &Dashboard,
            &mut Vec<PanelHitRegion>,
        ) -> Result<()>,
    ) -> Result<()> {
        let (w, h) = dashboard.size();
        if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 {
            return Ok(());
        }
        let split = dashboard.body_top();
        let selected = dashboard.tab() as usize;
        let frame = dashboard.frame();
        let c = &gfx.compositor;
        let target_size = SizeInt32 { Width: w as i32, Height: h as i32 };
        let children = self.viewport.Children()?;
        // Retire off-screen pages first and recycle matching-size surfaces into
        // newly entered tabs to avoid churning multi-MB GPU allocations.
        let mut recycled: Vec<CompositionDrawingSurface> = Vec::new();
        for (i, dx) in frame.left.iter().enumerate() {
            if dx.is_none() && i != selected
                && let Some(page) = self.pages[i].take()
            {
                let _ = children.Remove(&page.body);
                if page.size == target_size {
                    recycled.push(page.surface);
                }
            }
        }
        for (i, dx) in frame.left.iter().enumerate() {
            if dx.is_none() && i != selected {
                continue;
            }
            // A third click can put the destination beyond the current viewport.
            // Prepare it now so revealing its first pixel requires no new paint.
            if self.pages[i].is_none() {
                let surface = match recycled.pop() {
                    Some(reused) => reused,
                    None => gfx.gfx_device.CreateDrawingSurface2(
                        target_size,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        DirectXAlphaMode::Premultiplied,
                    )?,
                };
                let mut regions = Vec::new();
                MonitorVisualTree::paint_surface(&surface, |dc, off| {
                    paint(dc, off, &dashboard.snapshot(i as u8), &mut regions)
                })?;
                // Only the header stays put while pages move, so only it takes clicks.
                regions.retain(|hit| is_header_hit(hit, split));
                let brush = top_left_surface_brush(c, &surface)?;
                let body = c.CreateSpriteVisual()?;
                body.SetSize(Vector2::new(w, (h - split).max(1.0)))?;
                let body_brush = top_left_surface_brush(c, &surface)?;
                body_brush.SetOffset(Vector2::new(0., -split))?;
                body.SetBrush(&body_brush)?;
                children.InsertAtBottom(&body)?;
                self.pages[i] = Some(Page {
                    body,
                    surface,
                    size: target_size,
                    brush,
                    hits: regions,
                });
            }
            if let Some(page) = &self.pages[i] {
                page.body.SetIsVisible(dx.is_some())?;
                if let Some(dx) = dx {
                    page.body.SetOffset(Vector3::new(*dx, split, 0.))?;
                }
                if i == selected {
                    hits.clone_from(&page.hits);
                    self.header.SetSize(Vector2::new(w, split))?;
                    self.header.SetBrush(&page.brush)?;
                }
            }
        }
        let r = dashboard.underline();
        self.underline.visual.SetSize(Vector2::new(w, split))?;
        self.underline.reveal(r)
    }
}

fn is_header_hit(hit: &PanelHitRegion, split: f32) -> bool {
    hit.rect.y >= 0.0 && hit.rect.bottom() <= split
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::dashboard::SETTINGS_TAB;
    use crate::render::draw::PanelClickAction;
    use caelestia_core::geometry::RectF;

    #[test]
    fn slide_filter_keeps_only_header_tabs_and_avatar() {
        let split = 59.0;
        let header_tab = PanelHitRegion {
            rect: RectF::new(500.0, 0.0, 90.0, 58.0),
            action: PanelClickAction::DashTab(1),
        };
        let header_avatar = PanelHitRegion {
            rect: RectF::new(21.0, 0.0, 120.0, 58.0),
            action: PanelClickAction::DashTab(SETTINGS_TAB),
        };
        let overview_weather_tile = PanelHitRegion {
            rect: RectF::new(14.0, 73.0, 260.0, 140.0),
            action: PanelClickAction::DashTab(3),
        };
        let overview_media_tile = PanelHitRegion {
            rect: RectF::new(620.0, 73.0, 200.0, 320.0),
            action: PanelClickAction::DashTab(1),
        };

        assert!(is_header_hit(&header_tab, split));
        assert!(is_header_hit(&header_avatar, split));
        assert!(!is_header_hit(&overview_weather_tile, split));
        assert!(!is_header_hit(&overview_media_tile, split));
    }
}

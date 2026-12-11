use crate::worker::Side;
use yarugc_app::kurbo::{Affine, Point, Rect, Size, Vec2};

const PAGE_MARGIN: f64 = 24.0;
const MIN_ZOOM: f64 = 1.0 / 1024.0;
const MAX_ZOOM: f64 = 1_048_576.0;

#[derive(Debug, Clone, Copy)]
pub struct Camera {
    pub zoom: f64,
    pub pan: Vec2,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Pane {
    pub rect: Rect,
    pub transform: Affine,
    pub scale: f64,
}

impl Camera {
    pub fn pane(self, viewport: Size, split: bool, side: Side, extent: Size) -> Option<Pane> {
        let width = if split {
            viewport.width / 2.0
        } else {
            viewport.width
        };
        let left = if split && side == Side::After {
            width
        } else {
            0.0
        };
        let rect = Rect::new(left, 0.0, left + width, viewport.height);
        if !rect.is_finite()
            || !extent.is_finite()
            || width <= PAGE_MARGIN
            || viewport.height <= PAGE_MARGIN
            || extent.width <= 0.0
            || extent.height <= 0.0
        {
            return None;
        }
        let fit = ((width - PAGE_MARGIN) / extent.width)
            .min((viewport.height - PAGE_MARGIN) / extent.height);
        let scale = fit * self.zoom;
        let origin = rect.center().to_vec2()
            - Vec2::new(extent.width / 2.0, extent.height / 2.0) * scale
            + self.pan * scale;
        Some(Pane {
            rect,
            transform: Affine::translate(origin) * Affine::scale(scale),
            scale,
        })
    }

    pub fn zoom_at(&mut self, factor: f64, anchor: Point, pane: Pane) {
        if !factor.is_finite() || factor <= 0.0 || !anchor.is_finite() {
            return;
        }
        let next = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let new_scale = pane.scale * next / self.zoom;
        let relative = anchor - pane.rect.center();
        self.pan += relative * (1.0 / new_scale - 1.0 / pane.scale);
        self.zoom = next;
    }

    /// Fit a page-space selection in either pane, preserving the shared
    /// comparison coordinate system. Degenerate lines/points get a minimum
    /// one-point framing extent.
    pub fn focus(&mut self, bounds: Rect, pane: Pane, extent: Size) -> bool {
        let center = bounds.center();
        let size = bounds.size();
        if !center.is_finite() || !size.is_finite() || size.width < 0.0 || size.height < 0.0 {
            return false;
        }
        let target_scale = ((pane.rect.width() - PAGE_MARGIN) / size.width.max(1.0))
            .min((pane.rect.height() - PAGE_MARGIN) / size.height.max(1.0));
        self.zoom = (self.zoom * target_scale / pane.scale).clamp(MIN_ZOOM, MAX_ZOOM);
        self.pan = Vec2::new(extent.width / 2.0, extent.height / 2.0) - center.to_vec2();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_a_paint_centers_it_in_both_panes_with_a_margin() -> Result<(), &'static str> {
        let mut camera = Camera::default();
        let viewport = Size::new(1200.0, 800.0);
        let extent = Size::new(600.0, 800.0);
        let bounds = Rect::new(20.0, 100.0, 140.0, 160.0);
        let pane = camera
            .pane(viewport, true, Side::After, extent)
            .ok_or("pane missing")?;
        assert!(camera.focus(bounds, pane, extent));
        for side in [Side::Before, Side::After] {
            let pane = camera
                .pane(viewport, true, side, extent)
                .ok_or("pane missing")?;
            assert!((pane.transform * bounds.center() - pane.rect.center()).length() < 1e-9);
            let framed = pane.transform.transform_rect_bbox(bounds);
            assert!((framed.width() - (pane.rect.width() - PAGE_MARGIN)).abs() < 1e-9);
            assert!(framed.y0 >= pane.rect.y0 && framed.y1 <= pane.rect.y1);
        }
        let pane = camera
            .pane(viewport, true, Side::Before, extent)
            .ok_or("pane missing")?;
        let point = Rect::new(200.0, 400.0, 200.0, 400.0);
        assert!(camera.focus(point, pane, extent));
        let pane = camera
            .pane(viewport, true, Side::After, extent)
            .ok_or("pane missing")?;
        assert!((pane.transform * point.center() - pane.rect.center()).length() < 1e-8);
        let zoom = camera.zoom;
        let pan = camera.pan;
        assert!(!camera.focus(Rect::new(f64::NAN, 0.0, 1.0, 1.0), pane, extent));
        assert_eq!(camera.zoom.to_bits(), zoom.to_bits());
        assert_eq!(camera.pan, pan);
        Ok(())
    }

    #[test]
    fn aligned_and_split_panes_use_one_page_coordinate_system() -> Result<(), &'static str> {
        let mut camera = Camera::default();
        let size = Size::new(1200.0, 800.0);
        let extent = Size::new(600.0, 800.0);
        let before = camera
            .pane(size, true, Side::Before, extent)
            .ok_or("expected a visible pane")?;
        let after = camera
            .pane(size, true, Side::After, extent)
            .ok_or("expected a visible pane")?;
        let point = Point::new(123.0, 456.0);
        assert!(
            ((after.transform * point) - (before.transform * point) - Vec2::new(600.0, 0.0))
                .length()
                < 1e-9
        );
        let anchor = before.transform * point;
        camera.zoom_at(2.0, anchor, before);
        let next = camera
            .pane(size, true, Side::Before, extent)
            .ok_or("expected a visible pane")?;
        assert!((next.transform * point - anchor).length() < 1e-9);
        let a = camera
            .pane(size, false, Side::Before, extent)
            .ok_or("expected a visible pane")?;
        let b = camera
            .pane(size, false, Side::After, extent)
            .ok_or("expected a visible pane")?;
        assert_eq!(a.transform, b.transform);
        Ok(())
    }
}

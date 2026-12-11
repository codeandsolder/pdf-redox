use crate::worker::Side;
use yarugc_app::kurbo::{Affine, Point, Rect, Size, Vec2};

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
        if width <= 24.0 || viewport.height <= 24.0 || extent.width <= 0.0 || extent.height <= 0.0 {
            return None;
        }
        let fit = ((width - 24.0) / extent.width).min((viewport.height - 24.0) / extent.height);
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
        let next = (self.zoom * factor).clamp(1.0 / 1024.0, 1_048_576.0);
        let new_scale = pane.scale * next / self.zoom;
        let relative = anchor - pane.rect.center();
        self.pan += relative * (1.0 / new_scale - 1.0 / pane.scale);
        self.zoom = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

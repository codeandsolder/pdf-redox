//! Viewport-driven rasterization at physical pixel resolution. Tile coordinates
//! are global in the rotated/cropped page coordinate system at each LOD.
use yarugc_app::kurbo::{Affine, Point, Rect, Vec2};

pub const EDGE: u16 = 512;
pub const GUTTER: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub page: usize,
    pub level: i32,
    pub x: i64,
    pub y: i64,
}

impl TileKey {
    pub fn at(page: usize, pixels_per_point: f64, point: Point) -> Self {
        let level = (2.0 * pixels_per_point.log2()).ceil() as i32;
        let span = f64::from(EDGE) / 2.0_f64.powf(f64::from(level) / 2.0);
        Self {
            page,
            level,
            x: (point.x / span).floor() as i64,
            y: (point.y / span).floor() as i64,
        }
    }

    pub fn density(self) -> f64 {
        2.0_f64.powf(f64::from(self.level) / 2.0)
    }

    pub fn rect(self) -> Rect {
        let span = f64::from(EDGE) / self.density();
        Rect::new(
            self.x as f64 * span,
            self.y as f64 * span,
            (self.x + 1) as f64 * span,
            (self.y + 1) as f64 * span,
        )
    }

    pub fn page_to_tile(self) -> Affine {
        let offset = Vec2::new(
            f64::from(GUTTER) - self.x as f64 * f64::from(EDGE),
            f64::from(GUTTER) - self.y as f64 * f64::from(EDGE),
        );
        Affine::translate(offset) * Affine::scale(self.density())
    }
}

/// Visible tiles, rounded upwards to half-octave sampling levels. The page
/// dimensions never determine the allocated raster size, only the visible area.
pub fn visible(page: usize, pixels_per_point: f64, viewport: Rect, extent: Rect) -> Vec<TileKey> {
    let area = viewport.intersect(extent);
    if area.width() <= 0.0
        || area.height() <= 0.0
        || !area.is_finite()
        || !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
    {
        return Vec::new();
    }
    let level = (2.0 * pixels_per_point.log2()).ceil() as i32;
    let span = f64::from(EDGE) / 2.0_f64.powf(f64::from(level) / 2.0);
    let x0 = (area.x0 / span).floor() as i64;
    let y0 = (area.y0 / span).floor() as i64;
    let x1 = (area.x1 / span).ceil() as i64;
    let y1 = (area.y1 / span).ceil() as i64;
    (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| TileKey { page, level, x, y }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_page_high_zoom_only_allocates_visible_tiles() {
        let extent = Rect::new(0.0, 0.0, 100_000.0, 100_000.0);
        let viewport = Rect::new(49_999.0, 50_000.0, 50_001.0, 50_002.0);
        let tiles = visible(3, 512.0, viewport, extent);
        assert!(tiles.len() >= 4 && tiles.len() <= 9);
        assert!(tiles.iter().all(|tile| tile.density() >= 512.0));
        for tile in tiles {
            let origin = tile.rect().origin();
            assert_eq!(
                tile.page_to_tile() * origin,
                Point::new(f64::from(GUTTER), f64::from(GUTTER))
            );
        }
        assert!(visible(3, 512.0, Rect::new(-100.0, -100.0, -1.0, -1.0), extent).is_empty());
    }
}

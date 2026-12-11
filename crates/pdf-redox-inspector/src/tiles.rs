//! Viewport-driven rasterization at physical pixel resolution. Tile coordinates
//! are global in the rotated/cropped page coordinate system at each LOD.
use yarugc_app::kurbo::{Affine, Point, Rect, Vec2};

pub const EDGE: u16 = 512;
pub const GUTTER: u16 = 2;

// Quantize only after rounding; the signed grid supports translated pages.
#[expect(clippy::cast_possible_truncation, reason = "rounded tile index")]
const fn grid_index(value: f64) -> i64 {
    value as i64
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded half-octave exponent"
)]
fn lod(density: f64) -> i32 {
    (2.0 * density.log2()).ceil() as i32
}

#[expect(
    clippy::cast_precision_loss,
    reason = "tile coordinates share the f64 page coordinate system"
)]
const fn coordinate(index: i64) -> f64 {
    index as f64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileKey {
    pub page: usize,
    pub level: i32,
    pub x: i64,
    pub y: i64,
}

impl TileKey {
    pub fn at(page: usize, pixels_per_point: f64, point: Point) -> Self {
        let level = lod(pixels_per_point);
        let span = f64::from(EDGE) / (f64::from(level) / 2.0).exp2();
        Self {
            page,
            level,
            x: grid_index((point.x / span).floor()),
            y: grid_index((point.y / span).floor()),
        }
    }

    pub fn density(self) -> f64 {
        (f64::from(self.level) / 2.0).exp2()
    }

    pub fn rect(self) -> Rect {
        let span = f64::from(EDGE) / self.density();
        Rect::new(
            coordinate(self.x) * span,
            coordinate(self.y) * span,
            (coordinate(self.x) + 1.0) * span,
            (coordinate(self.y) + 1.0) * span,
        )
    }

    pub fn page_to_tile(self) -> Affine {
        let offset = Vec2::new(
            (-coordinate(self.x)).mul_add(f64::from(EDGE), f64::from(GUTTER)),
            (-coordinate(self.y)).mul_add(f64::from(EDGE), f64::from(GUTTER)),
        );
        Affine::translate(offset) * Affine::scale(self.density())
    }
}

/// Assign each physical display pixel to exactly one tile. Keep the image
/// sampling transform unchanged: only the ownership rectangle is snapped.
pub fn display_rect(key: TileKey, page_to_canvas: Affine, canvas_to_device: Affine) -> Rect {
    let device_rect = (canvas_to_device * page_to_canvas).transform_rect_bbox(key.rect());
    canvas_to_device
        .inverse()
        .transform_rect_bbox(device_rect.round())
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
    let level = lod(pixels_per_point);
    let span = f64::from(EDGE) / (f64::from(level) / 2.0).exp2();
    let x0 = grid_index((area.x0 / span).floor());
    let y0 = grid_index((area.y0 / span).floor());
    let x1 = grid_index((area.x1 / span).ceil());
    let y1 = grid_index((area.y1 / span).ceil());
    (y0..y1)
        .flat_map(|y| (x0..x1).map(move |x| TileKey { page, level, x, y }))
        .collect()
}

/// Register both pages on the union of their visible tile cores. A page may
/// cover part of a requested tile even when its own page rectangle does not
/// intersect the viewport (e.g. panning just beyond a smaller page's edge).
pub fn registered_visible(
    page: usize,
    pixels_per_point: f64,
    viewport: Rect,
    extents: [Option<Rect>; 2],
) -> [Vec<TileKey>; 2] {
    let extents = extents.map(|extent| {
        extent.filter(|rect| rect.is_finite() && rect.width() > 0.0 && rect.height() > 0.0)
    });
    let Some(union) = extents.iter().flatten().copied().reduce(|a, b| a.union(b)) else {
        return [Vec::new(), Vec::new()];
    };
    let keys = visible(page, pixels_per_point, viewport, union);
    extents.map(|extent| {
        keys.iter()
            .copied()
            .filter(|key| {
                extent.is_some_and(|extent| {
                    let intersection = key.rect().intersect(extent);
                    intersection.width() > 0.0 && intersection.height() > 0.0
                })
            })
            .collect()
    })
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
        assert_eq!(
            visible(3, 512.0, Rect::new(-100.0, -100.0, -1.0, -1.0), extent),
            []
        );
    }

    #[test]
    fn registered_tiles_include_covered_pixels_beyond_the_viewport_edge() {
        let smaller = Rect::new(0.0, 0.0, 300.0, 100.0);
        let larger = Rect::new(0.0, 0.0, 800.0, 100.0);
        let viewport = Rect::new(400.0, 0.0, 700.0, 100.0);
        assert_eq!(visible(0, 1.0, viewport, smaller), [] as [TileKey; 0]);
        let keys = registered_visible(0, 1.0, viewport, [Some(smaller), Some(larger)]);
        assert_eq!(keys[0].len(), 1);
        assert_eq!(keys[1].len(), 2);
        assert_eq!(keys[0][0], keys[1][0]);
        assert_eq!(keys[0][0].rect(), Rect::new(0.0, 0.0, 512.0, 512.0));
    }

    #[test]
    fn adjacent_tiles_partition_device_pixels_at_fractional_zoom_and_origin() {
        let key = TileKey::at(0, 3.2, Point::new(0.0, 0.0));
        let next = TileKey {
            x: key.x + 1,
            ..key
        };
        let below = TileKey {
            y: key.y + 1,
            ..key
        };
        let page_to_canvas = Affine::translate((17.23, -31.87)) * Affine::scale(2.4);
        let canvas_to_device = Affine::scale(1.25) * Affine::translate((300.4, 192.7));
        let physical = |key| {
            canvas_to_device.transform_rect_bbox(display_rect(
                key,
                page_to_canvas,
                canvas_to_device,
            ))
        };
        let first = physical(key);
        let next = physical(next);
        let below = physical(below);
        for coord in [first.x0, first.y0, first.x1, first.y1, next.x0, below.y0] {
            assert!((coord - coord.round()).abs() < 1e-9);
        }
        assert!((first.x1 - next.x0).abs() < 1e-9);
        assert!((first.y1 - below.y0).abs() < 1e-9);
        let original = (canvas_to_device * page_to_canvas).transform_rect_bbox(key.rect());
        assert!((original.x0 - first.x0).abs() <= 0.5 + 1e-9);
        assert!((original.y1 - first.y1).abs() <= 0.5 + 1e-9);
    }
}

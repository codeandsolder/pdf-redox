//! Registered, viewport-bounded comparison of the actual composited PDF rasters.
use super::{RenderedPage, tile_image};
use crate::tiles::{EDGE, GUTTER, TileKey};
use std::collections::HashMap;
use yarugc_app::{
    kurbo::{Point, Rect},
    peniko::ImageBrush,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DifferenceStats {
    pub compared: usize,
    pub changed: usize,
    pub before_only: usize,
    pub after_only: usize,
    pub max_delta: u8,
}

#[derive(Debug)]
pub struct RenderedDifference {
    pub extent: Rect,
    pub tiles: Vec<(TileKey, ImageBrush)>,
    pub stats: DifferenceStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample {
    Outside,
    BeforeOnly,
    AfterOnly,
    Equal,
    Changed(u8),
}

impl DifferenceStats {
    fn record(&mut self, sample: Sample) {
        match sample {
            Sample::Outside => {}
            Sample::BeforeOnly => self.before_only += 1,
            Sample::AfterOnly => self.after_only += 1,
            Sample::Equal => self.compared += 1,
            Sample::Changed(delta) => {
                self.compared += 1;
                self.changed += 1;
                self.max_delta = self.max_delta.max(delta);
            }
        }
    }
}

fn pixel_difference(before: Option<&[u8; 4]>, after: Option<&[u8; 4]>) -> (Sample, [u8; 4]) {
    match (before, after) {
        (None, None) => (Sample::Outside, [0; 4]),
        (Some(_), None) => (Sample::BeforeOnly, [45, 115, 255, 255]),
        (None, Some(_)) => (Sample::AfterOnly, [255, 145, 30, 255]),
        (Some(before), Some(after)) => {
            // Both inputs are rendered onto an opaque white background.
            let delta = before[..3]
                .iter()
                .zip(&after[..3])
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or_default();
            if delta == 0 {
                let gray = 192 + (before[0] / 12 + before[1] / 12 + before[2] / 12);
                (Sample::Equal, [gray, gray, gray, 255])
            } else {
                // Even a one-code-value difference remains visible.
                let shade = 255 - delta.max(72);
                (Sample::Changed(delta), [255, shade, shade, 255])
            }
        }
    }
}

const DIMENSION: usize = (EDGE + 2 * GUTTER) as usize;
const BORDER: usize = GUTTER as usize;
const CORE: usize = EDGE as usize;

fn sample(
    pixels: Option<&[[u8; 4]]>,
    extent: Rect,
    point: Point,
    offset: usize,
) -> Result<Option<&[u8; 4]>, String> {
    if !extent.contains(point) {
        return Ok(None);
    }
    pixels
        .and_then(|pixels| pixels.get(offset))
        .map(Some)
        .ok_or_else(|| "Missing comparison raster for a covered page pixel".to_owned())
}

fn compare_tile(
    key: TileKey,
    extents: [Rect; 2],
    images: [Option<&ImageBrush>; 2],
    stats: &mut DifferenceStats,
) -> Result<ImageBrush, String> {
    let pixels = images.map(|image| image.map(|image| image.image.data.data().as_chunks::<4>().0));
    let mut output = vec![[0; 4]; DIMENSION * DIMENSION];
    let rect = key.rect();
    let density = key.density();
    for y in 0..EDGE {
        let py = rect.y0 + (f64::from(y) + 0.5) / density;
        let row = (usize::from(y) + BORDER) * DIMENSION + BORDER;
        for x in 0..EDGE {
            let px = rect.x0 + (f64::from(x) + 0.5) / density;
            let offset = row + usize::from(x);
            let point = Point::new(px, py);
            let (kind, color) = pixel_difference(
                sample(pixels[0], extents[0], point, offset)?,
                sample(pixels[1], extents[1], point, offset)?,
            );
            output[offset] = color;
            stats.record(kind);
        }
    }
    // Gutters are presentation padding, not independent samples. Replicate
    // the core border so filtering never invents a second comparison region.
    for row in output
        .as_chunks_mut::<DIMENSION>()
        .0
        .iter_mut()
        .skip(BORDER)
        .take(CORE)
    {
        let first = row[BORDER];
        let last = row[BORDER + CORE - 1];
        row[..BORDER].fill(first);
        row[BORDER + CORE..].fill(last);
    }
    for y in 0..BORDER {
        output.copy_within(BORDER * DIMENSION..(BORDER + 1) * DIMENSION, y * DIMENSION);
    }
    for y in BORDER + CORE..DIMENSION {
        output.copy_within(
            (BORDER + CORE - 1) * DIMENSION..(BORDER + CORE) * DIMENSION,
            y * DIMENSION,
        );
    }
    Ok(tile_image(output.into_flattened()))
}

pub fn build(before: &RenderedPage, after: &RenderedPage) -> Result<RenderedDifference, String> {
    let extents = [before.inspection.extent, after.inspection.extent];
    let before_tiles: HashMap<_, _> = before
        .tiles
        .iter()
        .map(|(key, image)| (*key, image))
        .collect();
    let after_tiles: HashMap<_, _> = after
        .tiles
        .iter()
        .map(|(key, image)| (*key, image))
        .collect();
    let keys = before.tiles.iter().map(|(key, _)| *key).chain(
        after
            .tiles
            .iter()
            .map(|(key, _)| *key)
            .filter(|key| !before_tiles.contains_key(key)),
    );
    let mut stats = DifferenceStats::default();
    let tiles = keys
        .map(|key| {
            let images = [
                before_tiles.get(&key).copied(),
                after_tiles.get(&key).copied(),
            ];
            compare_tile(key, extents, images, &mut stats).map(|image| (key, image))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RenderedDifference {
        extent: extents[0].union(extents[1]),
        tiles,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(color: [u8; 4]) -> ImageBrush {
        tile_image(color.repeat(DIMENSION * DIMENSION))
    }

    #[test]
    fn raster_comparison_counts_only_covered_core_pixels_and_keeps_extent_changes_separate()
    -> Result<(), String> {
        let key = TileKey::at(0, 1.0, Point::ORIGIN);
        let before = image([100, 100, 100, 255]);
        let after = image([100, 101, 100, 255]);
        let mut stats = DifferenceStats::default();
        let tile = compare_tile(
            key,
            [Rect::new(0.0, 0.0, 4.0, 3.0), Rect::new(0.0, 0.0, 3.0, 4.0)],
            [Some(&before), Some(&after)],
            &mut stats,
        )?;
        assert_eq!(
            stats,
            DifferenceStats {
                compared: 9,
                changed: 9,
                before_only: 3,
                after_only: 3,
                max_delta: 1
            }
        );
        let pixels = tile.image.data.data().as_chunks::<4>().0;
        assert_eq!(
            pixels[(BORDER + 1) * DIMENSION + BORDER + 1],
            [255, 183, 183, 255]
        );
        assert_eq!(pixels[BORDER * DIMENSION + BORDER + 3], [45, 115, 255, 255]);
        assert_eq!(
            pixels[(BORDER + 3) * DIMENSION + BORDER],
            [255, 145, 30, 255]
        );
        assert_eq!(pixels[(BORDER + 3) * DIMENSION + BORDER + 3], [0; 4]);
        Ok(())
    }

    #[test]
    fn identical_rasters_and_nonoverlapping_tile_are_not_changes() -> Result<(), String> {
        let key = TileKey::at(0, 1.0, Point::ORIGIN);
        let before = image([0, 0, 0, 255]);
        let extent = Rect::new(0.0, 0.0, 10.0, 10.0);
        let mut stats = DifferenceStats::default();
        compare_tile(
            key,
            [extent, extent],
            [Some(&before), Some(&before)],
            &mut stats,
        )?;
        assert_eq!(stats.compared, 100);
        assert_eq!(stats.changed, 0);
        assert_eq!(stats.max_delta, 0);
        let exclusive = TileKey::at(0, 1.0, Point::new(512.0, 0.0));
        let mut stats = DifferenceStats::default();
        compare_tile(
            exclusive,
            [Rect::new(0.0, 0.0, 514.0, 10.0), extent],
            [Some(&before), None],
            &mut stats,
        )?;
        assert_eq!(stats.before_only, 20);
        assert_eq!(stats.compared, 0);
        assert!(compare_tile(key, [extent, extent], [Some(&before), None], &mut stats).is_err());
        Ok(())
    }
}

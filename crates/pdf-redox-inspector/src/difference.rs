//! Registered, viewport-bounded comparison of the actual composited PDF rasters.
use super::{RenderedPage, tile_image};
use crate::tiles::{EDGE, GUTTER, TileKey};
use std::collections::HashMap;
use yarugc_app::{
    kurbo::{Point, Rect},
    peniko::ImageBrush,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    fn accumulate(&mut self, tile: Self) {
        self.compared += tile.compared;
        self.changed += tile.changed;
        self.before_only += tile.before_only;
        self.after_only += tile.after_only;
        self.max_delta = self.max_delta.max(tile.max_delta);
    }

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

// A 516×516 RGBA tile occupies about 1 MiB. Keep a bounded comparison
// working set independently of the two source-raster caches.
const CACHE_TILES: usize = 48;

#[derive(Clone, Copy, PartialEq)]
struct TileInputs {
    extents: [Rect; 2],
    images: [Option<u64>; 2],
}

struct CachedDifference {
    inputs: TileInputs,
    used: u64,
    image: ImageBrush,
    stats: DifferenceStats,
}

/// A comparison is reusable only for the same immutable raster identities
/// and sample-coverage extents. LOD and page identity are in the tile key.
#[derive(Default)]
pub struct DifferenceCache {
    tiles: HashMap<TileKey, CachedDifference>,
    clock: u64,
}

impl DifferenceCache {
    pub fn clear(&mut self) {
        self.tiles.clear();
        self.clock = 0;
    }

    fn tile(
        &mut self,
        key: TileKey,
        extents: [Rect; 2],
        images: [Option<&ImageBrush>; 2],
    ) -> Result<(ImageBrush, DifferenceStats), String> {
        let inputs = TileInputs {
            extents,
            images: images.map(|image| image.map(|brush| brush.image.data.id())),
        };
        self.clock = self.clock.wrapping_add(1);
        if let Some(cached) = self.tiles.get_mut(&key)
            && cached.inputs == inputs
        {
            cached.used = self.clock;
            return Ok((cached.image.clone(), cached.stats));
        }
        let mut stats = DifferenceStats::default();
        let image = compare_tile(key, extents, images, &mut stats)?;
        self.tiles.insert(
            key,
            CachedDifference {
                inputs,
                used: self.clock,
                image: image.clone(),
                stats,
            },
        );
        Ok((image, stats))
    }

    fn trim(&mut self) {
        let excess = self.tiles.len().saturating_sub(CACHE_TILES);
        if excess != 0 {
            let mut ages = self
                .tiles
                .values()
                .map(|tile| tile.used)
                .collect::<Vec<_>>();
            let (_, cutoff, _) = ages.select_nth_unstable(excess - 1);
            let cutoff = *cutoff;
            self.tiles.retain(|_, tile| tile.used > cutoff);
        }
    }

    pub fn build(
        &mut self,
        before: &RenderedPage,
        after: &RenderedPage,
        mut current: impl FnMut() -> bool,
    ) -> Result<Option<RenderedDifference>, String> {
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
        let result = (|| {
            let mut stats = DifferenceStats::default();
            let mut tiles = Vec::new();
            for key in keys {
                if !current() {
                    return Ok(None);
                }
                let images = [
                    before_tiles.get(&key).copied(),
                    after_tiles.get(&key).copied(),
                ];
                let (image, tile_stats) = self.tile(key, extents, images)?;
                stats.accumulate(tile_stats);
                tiles.push((key, image));
            }
            Ok(current().then_some(RenderedDifference {
                extent: extents[0].union(extents[1]),
                tiles,
                stats,
            }))
        })();
        self.trim();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(color: [u8; 4]) -> ImageBrush {
        tile_image(color.repeat(DIMENSION * DIMENSION))
    }

    fn page(extent: Rect, tiles: Vec<(TileKey, ImageBrush)>) -> RenderedPage {
        RenderedPage {
            inspection: std::sync::Arc::new(pdf_redox::inspection::PageInspection {
                extent,
                page_object: None,
                nodes: Vec::new(),
                contents: Vec::new(),
            }),
            sampling_extent: extent,
            tiles,
        }
    }

    #[test]
    fn comparison_reuses_overlap_but_invalidates_changed_rasters_and_extents() -> Result<(), String>
    {
        let left = TileKey::at(0, 1.0, Point::ORIGIN);
        let right = TileKey::at(0, 1.0, Point::new(512.0, 0.0));
        let extent = Rect::new(0.0, 0.0, 1024.0, 2.0);
        let black = image([0, 0, 0, 255]);
        let red = image([255, 0, 0, 255]);
        let before = page(extent, vec![(left, black.clone()), (right, black.clone())]);
        let after = page(extent, vec![(left, black.clone()), (right, red.clone())]);
        let mut cache = DifferenceCache::default();
        let first = cache
            .build(&before, &after, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(
            first.stats,
            DifferenceStats {
                compared: 2048,
                changed: 1024,
                before_only: 0,
                after_only: 0,
                max_delta: 255,
            }
        );
        let warm = cache
            .build(&before, &after, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(warm.stats, first.stats);
        let ids = |result: &RenderedDifference| {
            result
                .tiles
                .iter()
                .map(|(_, image)| image.image.data.id())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&warm), ids(&first));
        let before_pan = page(extent, vec![(right, black.clone())]);
        let after_pan = page(extent, vec![(right, red)]);
        let panned = cache
            .build(&before_pan, &after_pan, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(panned.stats.compared, 1024);
        assert_eq!(panned.stats.changed, 1024);
        assert_eq!(ids(&panned), [first.tiles[1].1.image.data.id()]);

        let replaced = page(extent, vec![(right, black.clone())]);
        let equal = cache
            .build(&before_pan, &replaced, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(equal.stats.changed, 0);
        assert_eq!(equal.stats.max_delta, 0);
        assert_ne!(ids(&equal), ids(&panned));
        let shortened = page(Rect::new(0.0, 0.0, 700.0, 2.0), vec![(right, black)]);
        let resized = cache
            .build(&before_pan, &shortened, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(
            resized.stats,
            DifferenceStats {
                compared: 376,
                changed: 0,
                before_only: 648,
                after_only: 0,
                max_delta: 0,
            }
        );
        assert_ne!(ids(&resized), ids(&equal));
        cache.clear();
        let rebuilt = cache
            .build(&before_pan, &shortened, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(rebuilt.stats, resized.stats);
        assert_ne!(ids(&rebuilt), ids(&resized));
        assert_eq!(
            rebuilt.tiles[0].1.image.data.data(),
            resized.tiles[0].1.image.data.data()
        );
        Ok(())
    }

    #[test]
    fn cancelled_comparison_reuses_completed_tile_without_counting_cancelled_history()
    -> Result<(), String> {
        let left = TileKey::at(0, 1.0, Point::ORIGIN);
        let right = TileKey::at(0, 1.0, Point::new(512.0, 0.0));
        let extent = Rect::new(0.0, 0.0, 1024.0, 2.0);
        let black = image([0, 0, 0, 255]);
        let red = image([255, 0, 0, 255]);
        let before = page(extent, vec![(left, black.clone()), (right, black.clone())]);
        let after = page(extent, vec![(left, black), (right, red)]);
        let mut cache = DifferenceCache::default();
        let mut calls = 0;
        assert!(
            cache
                .build(&before, &after, || {
                    calls += 1;
                    calls == 1
                })?
                .is_none()
        );
        let cached = cache
            .tiles
            .get(&left)
            .ok_or("completed comparison lost")?
            .image
            .image
            .data
            .id();
        let resumed = cache
            .build(&before, &after, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(resumed.tiles[0].1.image.data.id(), cached);
        assert_eq!(resumed.stats.compared, 2048);
        assert_eq!(resumed.stats.changed, 1024);
        let reference = DifferenceCache::default()
            .build(&before, &after, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(resumed.stats, reference.stats);
        for ((_, actual), (_, expected)) in resumed.tiles.iter().zip(&reference.tiles) {
            assert_eq!(actual.image.data.data(), expected.image.data.data());
        }
        Ok(())
    }

    #[test]
    fn comparison_cache_evicts_old_pages_without_evicting_recently_revisited_pages()
    -> Result<(), String> {
        let extent = Rect::new(0.0, 0.0, 2.0, 2.0);
        let raster = image([0, 0, 0, 255]);
        let page_at = |index| {
            page(
                extent,
                vec![(TileKey::at(index, 1.0, Point::ORIGIN), raster.clone())],
            )
        };
        let mut cache = DifferenceCache::default();
        let first = page_at(0);
        let second = page_at(1);
        let first_id = cache
            .build(&first, &first, || true)?
            .ok_or("comparison cancelled")?
            .tiles[0]
            .1
            .image
            .data
            .id();
        let second_id = cache
            .build(&second, &second, || true)?
            .ok_or("comparison cancelled")?
            .tiles[0]
            .1
            .image
            .data
            .id();
        for index in 2..CACHE_TILES {
            let current = page_at(index);
            cache
                .build(&current, &current, || true)?
                .ok_or("comparison cancelled")?;
        }
        assert_eq!(
            cache
                .build(&first, &first, || true)?
                .ok_or("comparison cancelled")?
                .tiles[0]
                .1
                .image
                .data
                .id(),
            first_id
        );
        let next = page_at(CACHE_TILES);
        cache
            .build(&next, &next, || true)?
            .ok_or("comparison cancelled")?;
        assert_eq!(cache.tiles.len(), CACHE_TILES);
        assert_eq!(
            cache
                .build(&first, &first, || true)?
                .ok_or("comparison cancelled")?
                .tiles[0]
                .1
                .image
                .data
                .id(),
            first_id
        );
        let rebuilt = cache
            .build(&second, &second, || true)?
            .ok_or("comparison cancelled")?;
        assert_ne!(rebuilt.tiles[0].1.image.data.id(), second_id);
        assert_eq!(rebuilt.stats.compared, 4);
        assert_eq!(rebuilt.stats.changed, 0);
        Ok(())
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

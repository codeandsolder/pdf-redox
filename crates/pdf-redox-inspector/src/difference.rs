//! Registered, viewport-bounded comparison of the actual composited PDF rasters.
use super::{RenderedPage, tile_image};
use crate::tiles::{EDGE, GUTTER, TileKey};
use std::collections::HashMap;
use yarugc_app::{kurbo::Rect, peniko::ImageBrush};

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

impl DifferenceStats {
    fn accumulate(&mut self, tile: Self) {
        self.compared += tile.compared;
        self.changed += tile.changed;
        self.before_only += tile.before_only;
        self.after_only += tile.after_only;
        self.max_delta = self.max_delta.max(tile.max_delta);
    }
}

const BEFORE_ONLY: [u8; 4] = [45, 115, 255, 255];
const AFTER_ONLY: [u8; 4] = [255, 145, 30, 255];

const fn unchanged_color(pixel: [u8; 4]) -> [u8; 4] {
    let gray = 192 + (pixel[0] / 12 + pixel[1] / 12 + pixel[2] / 12);
    [gray, gray, gray, 255]
}

const DIMENSION: usize = (EDGE + 2 * GUTTER) as usize;
const BORDER: usize = GUTTER as usize;
const CORE: usize = EDGE as usize;

/// Locate covered pixel centers with precisely the same arithmetic as the
/// raster coordinate system. Binary search avoids rounding a fractional edge
/// onto the wrong side of a half-open coverage interval.
fn coverage(origin: f64, density: f64, min: f64, max: f64) -> std::ops::Range<usize> {
    if min.partial_cmp(&max) != Some(std::cmp::Ordering::Less) {
        return 0..0;
    }
    let lower_bound = |edge| {
        let (mut lo, mut hi) = (0_u16, EDGE);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if origin + (f64::from(mid) + 0.5) / density < edge {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        usize::from(lo)
    };
    lower_bound(min)..lower_bound(max)
}

fn raster_pixels(image: Option<&ImageBrush>) -> Result<&[[u8; 4]], String> {
    image
        .map(|brush| brush.image.data.data())
        .filter(|bytes| bytes.len() == DIMENSION * DIMENSION * 4)
        .map(|bytes| bytes.as_chunks::<4>().0)
        .ok_or_else(|| "Missing or invalid comparison raster for a covered page pixel".to_owned())
}

/// Compare contiguous overlap. Entire equal rows (including independently
/// rendered identical rasters) need no per-channel delta calculation.
fn compare_overlap(
    before: &[[u8; 4]],
    after: &[[u8; 4]],
    output: &mut [[u8; 4]],
    stats: &mut DifferenceStats,
) {
    stats.compared += output.len();
    if before == after {
        for (pixel, dest) in before.iter().zip(output) {
            *dest = unchanged_color(*pixel);
        }
    } else {
        for ((a, b), dest) in before.iter().zip(after).zip(output) {
            let delta = a[0]
                .abs_diff(b[0])
                .max(a[1].abs_diff(b[1]))
                .max(a[2].abs_diff(b[2]));
            *dest = if delta == 0 {
                unchanged_color(*a)
            } else {
                stats.changed += 1;
                stats.max_delta = stats.max_delta.max(delta);
                let shade = 255 - delta.max(72);
                [255, shade, shade, 255]
            };
        }
    }
}

fn compare_tile(
    key: TileKey,
    extents: [Rect; 2],
    images: [Option<&ImageBrush>; 2],
    stats: &mut DifferenceStats,
) -> Result<ImageBrush, String> {
    let mut output = vec![[0; 4]; DIMENSION * DIMENSION];
    let rect = key.rect();
    let density = key.density();
    let x = extents.map(|extent| coverage(rect.x0, density, extent.x0, extent.x1));
    let y = extents.map(|extent| coverage(rect.y0, density, extent.y0, extent.y1));
    // No raster is necessary when a rectangle covers no sample centers.
    let mut pixels = [&[][..]; 2];
    for side in 0..2 {
        if !x[side].is_empty() && !y[side].is_empty() {
            pixels[side] = raster_pixels(images[side])?;
        }
    }
    for row in 0..CORE {
        let ranges = std::array::from_fn::<_, 2, _>(|side| {
            if y[side].contains(&row) {
                x[side].clone()
            } else {
                0..0
            }
        });
        let mut edges = [
            ranges[0].start,
            ranges[0].end,
            ranges[1].start,
            ranges[1].end,
        ];
        edges.sort_unstable();
        let base = (row + BORDER) * DIMENSION + BORDER;
        for pair in edges.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            if start == end {
                continue;
            }
            let offsets = base + start..base + end;
            match (ranges[0].contains(&start), ranges[1].contains(&start)) {
                (true, true) => compare_overlap(
                    &pixels[0][offsets.clone()],
                    &pixels[1][offsets.clone()],
                    &mut output[offsets],
                    stats,
                ),
                (true, false) => {
                    stats.before_only += end - start;
                    output[offsets].fill(BEFORE_ONLY);
                }
                (false, true) => {
                    stats.after_only += end - start;
                    output[offsets].fill(AFTER_ONLY);
                }
                (false, false) => {}
            }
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
    use yarugc_app::kurbo::Point;

    fn image(color: [u8; 4]) -> ImageBrush {
        tile_image(color.repeat(DIMENSION * DIMENSION))
    }

    fn page(extent: Rect, tiles: Vec<(TileKey, ImageBrush)>) -> RenderedPage {
        RenderedPage {
            inspection: std::sync::Arc::new(crate::source_paints::IndexedPage::new(
                pdf_redox::inspection::PageInspection {
                    extent,
                    page_object: None,
                    nodes: Vec::new(),
                    contents: Vec::new(),
                },
            )),
            sampling_extent: extent,
            tiles,
        }
    }

    fn check_sample_center_oracle(
        key: TileKey,
        extents: [Rect; 2],
        rasters: [&[[u8; 4]]; 2],
        pixels: &[[u8; 4]],
    ) -> Result<DifferenceStats, String> {
        let tile = key.rect();
        let density = key.density();
        let mut expected = DifferenceStats::default();
        // Independently sample every output pixel, including padded
        // gutters which must replicate the nearest core pixel.
        for (offset, actual) in pixels.iter().enumerate() {
            let pixel_x = (offset % DIMENSION).clamp(BORDER, BORDER + CORE - 1);
            let pixel_y = (offset / DIMENSION).clamp(BORDER, BORDER + CORE - 1);
            let core = pixel_x + pixel_y * DIMENSION;
            let pixel_x = u16::try_from(pixel_x - BORDER).map_err(|e| e.to_string())?;
            let pixel_y = u16::try_from(pixel_y - BORDER).map_err(|e| e.to_string())?;
            let point = Point::new(
                tile.x0 + (f64::from(pixel_x) + 0.5) / density,
                tile.y0 + (f64::from(pixel_y) + 0.5) / density,
            );
            let count = core == offset;
            let color = match extents.map(|extent| extent.contains(point)) {
                [false, false] => [0; 4],
                [true, false] => {
                    expected.before_only += usize::from(count);
                    [45, 115, 255, 255]
                }
                [false, true] => {
                    expected.after_only += usize::from(count);
                    [255, 145, 30, 255]
                }
                [true, true] => {
                    expected.compared += usize::from(count);
                    let [before, after] = rasters.map(|raster| raster[core]);
                    let delta = before[..3]
                        .iter()
                        .zip(&after[..3])
                        .map(|(&a, &b)| a.abs_diff(b))
                        .max()
                        .unwrap_or_default();
                    if delta == 0 {
                        let gray = 192 + (before[0] / 12 + before[1] / 12 + before[2] / 12);
                        [gray, gray, gray, 255]
                    } else {
                        if count {
                            expected.changed += 1;
                            expected.max_delta = expected.max_delta.max(delta);
                        }
                        let shade = 255 - delta.max(72);
                        [255, shade, shade, 255]
                    }
                }
            };
            assert_eq!(
                *actual, color,
                "pixel {offset}, key {key:?}, extents {extents:?}"
            );
        }
        Ok(expected)
    }

    #[test]
    fn row_spans_match_sample_center_oracle_across_fractional_and_translated_edges()
    -> Result<(), String> {
        // Distinct rasters with equal RGB in many pixels, changed RGB and
        // alpha-only differences. Alpha is not part of the heatmap delta.
        let mut before_bytes = Vec::with_capacity(DIMENSION * DIMENSION * 4);
        let mut after_bytes = Vec::with_capacity(DIMENSION * DIMENSION * 4);
        for index in 0..DIMENSION * DIMENSION {
            let v = index.to_le_bytes()[0];
            before_bytes.extend_from_slice(&[v, v / 2, 255 - v, 255]);
            after_bytes.extend_from_slice(&[
                v,
                v / 2,
                if index % 17 == 0 { v } else { 255 - v },
                if index % 3 == 0 { 127 } else { 255 },
            ]);
        }
        let before = tile_image(before_bytes);
        let after = tile_image(after_bytes);
        let rasters = [
            before.image.data.data().as_chunks::<4>().0,
            after.image.data.data().as_chunks::<4>().0,
        ];
        for (scale, center) in [
            (1.0, Point::ORIGIN),
            (1.2, Point::new(-900.0, -300.0)),
            (7.0, Point::new(8000.0, 1000.0)),
        ] {
            let key = TileKey::at(0, scale, center);
            let tile = key.rect();
            let density = key.density();
            let rect = |x0: f64, y0: f64, x1: f64, y1: f64| {
                Rect::new(
                    tile.x0 + x0 / density,
                    tile.y0 + y0 / density,
                    tile.x0 + x1 / density,
                    tile.y0 + y1 / density,
                )
            };
            for extents in [
                [rect(0.0, 0.0, 512.0, 512.0); 2],
                [
                    rect(0.5, 2.5, 256.5, 511.5),
                    rect(123.4, -10.0, 600.0, 350.2),
                ],
                [rect(4.0, 8.0, 12.0, 16.0), rect(300.0, 0.0, 400.0, 512.0)],
                [rect(0.0, 0.0, 0.0, 512.0), rect(5.5, 3.5, 5.7, 4.5)],
                [rect(-10.0, -10.0, -2.0, -2.0); 2],
            ] {
                let mut actual_stats = DifferenceStats::default();
                let actual = compare_tile(
                    key,
                    extents,
                    [Some(&before), Some(&after)],
                    &mut actual_stats,
                )?;
                let expected = check_sample_center_oracle(
                    key,
                    extents,
                    rasters,
                    actual.image.data.data().as_chunks::<4>().0,
                )?;
                assert_eq!(actual_stats, expected);
            }
        }
        Ok(())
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

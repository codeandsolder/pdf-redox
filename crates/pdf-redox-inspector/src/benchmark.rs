//! Reproducible renderer-side benchmark of the interactive workload.
use super::{
    Document, DocumentInfo, EDGE, GUTTER, InteractionTicket, PickRequest, RenderedPage, Side,
    TileKey, open, pick, pick_with, render, render_tile, tile_image,
};
use crate::tiles;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Instant};
use yarugc_app::{
    kurbo::{Point, Rect, Vec2},
    peniko::ImageBrush,
};

fn timed<T>(operation: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let result = operation();
    (result, start.elapsed().as_secs_f64() * 1000.0)
}

#[derive(Default)]
struct PixelDifference {
    pixels: usize,
    compared: usize,
    max_channel: u8,
}

impl PixelDifference {
    fn compare(&mut self, expected: &ImageBrush, actual: &ImageBrush) {
        let expected = expected.image.data.data();
        let actual = actual.image.data.data();
        let side = usize::from(EDGE + 2 * GUTTER);
        let gutter = usize::from(GUTTER);
        let edge = usize::from(EDGE);
        for y in gutter..gutter + edge {
            let start = (y * side + gutter) * 4;
            let end = start + edge * 4;
            for (a, b) in expected[start..end]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(actual[start..end].as_chunks::<4>().0.iter())
            {
                self.pixels += usize::from(a != b);
                self.compared += 1;
                for (&a, &b) in a.iter().zip(b) {
                    self.max_channel = self.max_channel.max(a.abs_diff(b));
                }
            }
        }
    }
}

fn standalone(document: &Document, index: usize, keys: &[TileKey]) -> Vec<ImageBrush> {
    let page = &document.source.syntax().pages()[index];
    let cache = hayro::RenderCache::new();
    keys.iter()
        .map(|&key| {
            tile_image(
                render_tile(page, &cache, key, None)
                    .data_as_u8_slice()
                    .to_vec(),
            )
        })
        .collect()
}

fn pick_samples(
    document: &mut Document,
    index: usize,
    extent: Rect,
    scale: f64,
) -> Result<Value, String> {
    let mut cutout = Vec::new();
    let mut full = Vec::new();
    for point in [
        extent.center(),
        extent.center() + Vec2::new(15.0, 10.0),
        extent.center() + Vec2::new(-15.0, -10.0),
    ] {
        let request = PickRequest {
            ticket: InteractionTicket::default(),
            side: Side::Before,
            tile: TileKey::at(index, scale, point),
            sampling_extent: extent,
            point,
            previous: None,
        };
        let (selected, ms) = timed(|| pick(document, &request));
        let selected = selected?;
        cutout.push((ms, selected));
        let (reference, ms) = timed(|| pick_with(document, &request, false));
        let reference = reference?;
        full.push((ms, reference));
        if selected != reference {
            return Err(format!(
                "Pick cutout mismatch at {point:?}: {selected:?} != {reference:?}"
            ));
        }
    }
    Ok(json!({"cutout_ms":cutout,"full_ms":full}))
}

fn sample(
    document: &mut Document,
    index: usize,
    extent: Rect,
    scale: f64,
) -> Result<Value, String> {
    let viewport = Rect::from_center_size(extent.center(), (1536.0 / scale, 1024.0 / scale));
    let keys = tiles::visible(index, scale, viewport, extent);
    let mut baseline = Vec::new();
    let mut grouped = Vec::new();
    let mut cached = Vec::new();
    let mut differences = PixelDifference::default();
    for _ in 0..3 {
        let (reference, ms) = timed(|| standalone(document, index, &keys));
        baseline.push(ms);
        document.tiles.clear();
        let (actual, ms) = timed(|| render(document, index, &keys, None, || true));
        let actual = actual?.ok_or("No page")?;
        grouped.push(ms);
        for (reference, (_, actual)) in reference.iter().zip(&actual.tiles) {
            differences.compare(reference, actual);
        }
        let (warm, ms) = timed(|| render(document, index, &keys, None, || true));
        std::hint::black_box(warm?);
        cached.push(ms);
    }
    let original = render(document, index, &keys, None, || true)?.ok_or("No page")?;
    let mut comparison_cache = super::difference::DifferenceCache::default();
    let (cold, difference_cold_ms) =
        timed(|| comparison_cache.build(&original, &original, || true));
    let (warm, difference_cached_ms) =
        timed(|| comparison_cache.build(&original, &original, || true));
    let cold = cold?.ok_or("comparison cancelled")?;
    let warm = warm?.ok_or("comparison cancelled")?;
    if cold.stats != warm.stats {
        return Err("Cached comparison changed sample statistics".to_owned());
    }
    std::hint::black_box((cold, warm));

    let pan = viewport + Vec2::new(512.0 / scale, 0.0);
    let pan_keys = tiles::visible(index, scale, pan, extent);
    let pan_new: Vec<_> = pan_keys
        .iter()
        .copied()
        .filter(|key| !keys.contains(key))
        .collect();
    let (reference, baseline_pan_ms) = timed(|| standalone(document, index, &pan_new));
    std::hint::black_box(reference);
    let (panned, pan_ms) = timed(|| render(document, index, &pan_keys, None, || true));
    let panned = panned?.ok_or("No panned page")?;
    let (uncached, difference_uncached_pan_ms) =
        timed(|| super::difference::DifferenceCache::default().build(&panned, &panned, || true));
    let (reused, difference_pan_ms) = timed(|| comparison_cache.build(&panned, &panned, || true));
    let uncached = uncached?.ok_or("comparison cancelled")?;
    let reused = reused?.ok_or("comparison cancelled")?;
    if uncached.stats != reused.stats {
        return Err("Panned comparison changed sample statistics".to_owned());
    }
    std::hint::black_box((uncached, reused));
    Ok(
        json!({"density":scale,"tiles":keys.len(),"standalone_ms":baseline,"group_ms":grouped,"cached_ms":cached,
        "baseline_pan_ms":baseline_pan_ms,"pan_ms":pan_ms,"pan_new_tiles":pan_new.len(),
        "difference_cold_ms":difference_cold_ms,"difference_cached_ms":difference_cached_ms,
        "difference_uncached_pan_ms":difference_uncached_pan_ms,"difference_pan_ms":difference_pan_ms,
        "picks":pick_samples(document,index,extent,scale)?,"different_pixels":differences.pixels,
        "compared_pixels":differences.compared,"max_channel_delta":differences.max_channel}),
    )
}

fn page_argument(argument: &str) -> Result<(&str, usize), String> {
    let (path, number) = argument
        .rsplit_once(':')
        .and_then(|(path, index)| index.parse::<usize>().ok().map(|n| (path, n)))
        .unwrap_or((argument, 1));
    Ok((path, number.checked_sub(1).ok_or("Pages are one-based")?))
}

pub fn run(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    let first = arguments
        .next()
        .ok_or("Supply at least one PDF path[:page]")?;
    for argument in std::iter::once(first).chain(arguments) {
        let argument = argument.to_string_lossy();
        let (path, index) = page_argument(&argument)?;
        let number = index + 1;
        let (opened, open_ms) = timed(|| {
            let document = open(PathBuf::from(path))?;
            let info = DocumentInfo::new(&document);
            Ok::<_, String>((document, info))
        });
        let (mut document, info) = opened?;
        let (inspection, inspection_ms) = timed(|| document.inspect(index));
        let inspection = inspection?;
        let mut samples = Vec::new();
        for scale in [1.0, 4.0, 16.0] {
            samples.push(sample(&mut document, index, inspection.extent, scale)?);
        }
        println!(
            "{}",
            json!({"path":path,"page":number,"bytes":info.bytes,"objects":info.objects.len(),"paints":inspection.nodes.len(),"open_ms":open_ms,"inspection_ms":inspection_ms,"samples":samples})
        );
    }
    Ok(())
}

/// Render independently decoded before/after pages on the registered grid,
/// including partially overlapping edge tiles, exactly as the live inspector.
fn paired_frame(
    documents: &mut [Document; 2],
    page: usize,
    scale: f64,
    viewport: Rect,
    extents: [Rect; 2],
) -> Result<[RenderedPage; 2], String> {
    let [before_keys, after_keys] =
        tiles::registered_visible(page, scale, viewport, extents.map(Some));
    let union = extents[0].union(extents[1]);
    let [before, after] = documents;
    Ok([
        render(before, page, &before_keys, Some(union), || true)?.ok_or("Missing before page")?,
        render(after, page, &after_keys, Some(union), || true)?.ok_or("Missing after page")?,
    ])
}

fn pair_sample(
    documents: &mut [Document; 2],
    page: usize,
    scale: f64,
    extents: [Rect; 2],
) -> Result<Value, String> {
    let viewport = Rect::from_center_size(
        extents[0].union(extents[1]).center(),
        (1536.0 / scale, 1024.0 / scale),
    );
    let (frame, render_ms) = timed(|| paired_frame(documents, page, scale, viewport, extents));
    let [before, after] = frame?;
    let (pan_frame, pan_ms) = timed(|| {
        paired_frame(
            documents,
            page,
            scale,
            viewport + Vec2::new(512.0 / scale, 0.0),
            extents,
        )
    });
    let [pan_before, pan_after] = pan_frame?;
    let mut cold_ms = Vec::new();
    let mut warm_ms = Vec::new();
    let mut pan_cold_ms = Vec::new();
    let mut pan_warm_ms = Vec::new();
    let mut stats = None;
    for _ in 0..3 {
        let mut cache = super::difference::DifferenceCache::default();
        let (cold, ms) = timed(|| cache.build(&before, &after, || true));
        cold_ms.push(ms);
        let cold = cold?.ok_or("comparison cancelled")?;
        let (warm, ms) = timed(|| cache.build(&before, &after, || true));
        warm_ms.push(ms);
        let warm = warm?.ok_or("comparison cancelled")?;
        if cold.stats != warm.stats || stats.is_some_and(|expected| expected != cold.stats) {
            return Err("Comparison statistics changed across cache states".to_owned());
        }
        stats = Some(cold.stats);
        let (pan_cold, ms) = timed(|| {
            super::difference::DifferenceCache::default().build(&pan_before, &pan_after, || true)
        });
        pan_cold_ms.push(ms);
        let (pan_warm, ms) = timed(|| cache.build(&pan_before, &pan_after, || true));
        pan_warm_ms.push(ms);
        let pan_cold = pan_cold?.ok_or("comparison cancelled")?;
        let pan_warm = pan_warm?.ok_or("comparison cancelled")?;
        if pan_cold.stats != pan_warm.stats {
            return Err("Panned comparison statistics changed across cache states".to_owned());
        }
        std::hint::black_box((cold, warm, pan_cold, pan_warm));
    }
    let stats = stats.ok_or("No comparison samples")?;
    Ok(json!({
        "density": scale,
        "tiles": [before.tiles.len(), after.tiles.len()],
        "render_ms": render_ms,
        "pan_render_ms": pan_ms,
        "difference_cold_ms": cold_ms,
        "difference_cached_ms": warm_ms,
        "difference_uncached_pan_ms": pan_cold_ms,
        "difference_pan_ms": pan_warm_ms,
        "compared_pixels": stats.compared,
        "changed_pixels": stats.changed,
        "before_only_pixels": stats.before_only,
        "after_only_pixels": stats.after_only,
        "max_channel_delta": stats.max_delta,
    }))
}

pub fn run_pair(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    let before = PathBuf::from(arguments.next().ok_or("Supply a before and after PDF")?);
    let after = PathBuf::from(arguments.next().ok_or("Supply an after PDF")?);
    let number = arguments.next().map_or(Ok(1), |value| {
        value
            .to_str()
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or("Invalid page number")
    })?;
    if arguments.next().is_some() {
        return Err("Usage: --benchmark-pair before.pdf after.pdf [page]".to_owned());
    }
    let page = number.checked_sub(1).ok_or("Pages are one-based")?;
    let (documents, open_ms) =
        timed(|| Ok::<_, String>([open(before.clone())?, open(after.clone())?]));
    let mut documents = documents?;
    let (extents, inspection_ms) = timed(|| {
        let [before, after] = &mut documents;
        Ok::<_, String>([before.inspect(page)?.extent, after.inspect(page)?.extent])
    });
    let extents = extents?;
    let mut samples = Vec::new();
    for scale in [1.0, 4.0, 16.0] {
        samples.push(pair_sample(&mut documents, page, scale, extents)?);
    }
    println!(
        "{}",
        json!({
            "before":before.to_string_lossy(),"after":after.to_string_lossy(),"page":number,"open_ms":open_ms,
            "inspection_ms":inspection_ms,"samples":samples
        })
    );
    Ok(())
}

/// Reproducible source-to-paint benchmark, without rasterizing pages.
/// The scalar reference is the original scan, extended to return every
/// occurrence rather than stopping at the first one.
pub fn run_source(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    let first = arguments
        .next()
        .ok_or("Supply at least one PDF path[:page]")?;
    for argument in std::iter::once(first).chain(arguments) {
        let argument = argument.to_string_lossy();
        let (path, page) = page_argument(&argument)?;
        let document = open(PathBuf::from(path))?;
        let (inspection, inspection_ms) = timed(|| document.source.inspect_page(page));
        let inspection = inspection.map_err(|error| error.to_string())?;
        let (indexed, index_ms) = timed(|| crate::source_paints::IndexedPage::new(inspection));
        let queries = sample_source_ranges(&indexed);
        let timings = source_query_timings(&indexed, &queries)?;
        let picking = spatial_query_timings(&indexed)?;
        let overlays = overlay_query_timings(&indexed)?;
        println!(
            "{}",
            json!({
                "path":path, "page":page+1, "paint_nodes":indexed.nodes.len(),
                "streams":indexed.contents.len(), "queries":queries.len(),
                "inspection_ms":inspection_ms, "index_ms":index_ms, "lookup":timings, "picking":picking, "overlays":overlays,
            })
        );
    }
    Ok(())
}

type SourceQuery = (usize, std::ops::Range<usize>);

fn sample_source_ranges(page: &crate::source_paints::IndexedPage) -> Vec<SourceQuery> {
    // Stratified by interpreter encounter order, with up to 256 distinct
    // actual operator spans, including the enclosing invocation positions.
    let stride = page.nodes.len().div_ceil(256).max(1);
    let mut queries = page
        .nodes
        .iter()
        .step_by(stride)
        .flat_map(|node| {
            node.positions.iter().filter_map(|position| {
                position
                    .operator
                    .as_ref()
                    .map(|operator| (position.stream, operator.span.clone()))
            })
        })
        .collect::<Vec<_>>();
    queries.sort_unstable_by_key(|(stream, span)| (*stream, span.start, span.end));
    queries.dedup();
    if queries.len() > 256 {
        let step = queries.len().div_ceil(256);
        queries = queries.into_iter().step_by(step).collect();
    }
    queries
}

fn linear_source_matches<'a>(
    page: &'a crate::source_paints::IndexedPage,
    (stream, span): &'a SourceQuery,
) -> impl Iterator<Item = usize> + 'a {
    page.nodes.iter().enumerate().filter_map(move |(id, node)| {
        (!node.kind.is_scope()
            && node.positions.iter().any(|position| {
                position.stream == *stream
                    && position
                        .operator
                        .as_ref()
                        .is_some_and(|op| op.span.start.max(span.start) < op.span.end.min(span.end))
            }))
        .then_some(id)
    })
}

fn source_query_timings(
    page: &crate::source_paints::IndexedPage,
    queries: &[SourceQuery],
) -> Result<Value, String> {
    let mut linear_all_ms = Vec::new();
    let mut linear_first_ms = Vec::new();
    let mut indexed_ms = Vec::new();
    let mut occurrences = 0;
    for query in queries {
        let expected = linear_source_matches(page, query).collect::<Vec<_>>();
        let actual = page.matching_paints(query.0, &query.1);
        if expected != actual {
            return Err(format!(
                "Source index differs from linear reference at {query:?}"
            ));
        }
        occurrences += actual.len();
    }
    for _ in 0..5 {
        let ((), first_ms) = timed(|| {
            for query in queries {
                std::hint::black_box(linear_source_matches(page, query).next());
            }
        });
        let ((), all_ms) = timed(|| {
            for query in queries {
                std::hint::black_box(linear_source_matches(page, query).collect::<Vec<_>>());
            }
        });
        let ((), lookup_ms) = timed(|| {
            for (stream, span) in queries {
                std::hint::black_box(page.matching_paints(*stream, span));
            }
        });
        linear_first_ms.push(first_ms);
        linear_all_ms.push(all_ms);
        indexed_ms.push(lookup_ms);
    }
    Ok(json!({
        "linear_first_ms":linear_first_ms, "linear_all_ms":linear_all_ms,
        "indexed_all_ms":indexed_ms, "occurrences":occurrences,
    }))
}

fn linear_visible_candidates(
    page: &crate::source_paints::IndexedPage,
    point: Point,
    radius: f64,
) -> Vec<usize> {
    page.nodes
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(id, node)| {
            (node.address.is_some()
                && node.kind != pdf_redox::inspection::PaintKind::InvisibleText
                && node
                    .bounds
                    .is_none_or(|bounds| bounds.inflate(radius, radius).contains(point)))
            .then_some(id)
        })
        .collect()
}

fn sample_picking_points(page: &crate::source_paints::IndexedPage) -> Vec<Point> {
    // Stratified empty and occupied page locations, plus actual paint
    // centers (including dense, overlapping geometry).
    let mut points = Vec::new();
    for x in 0..16 {
        for y in 0..16 {
            points.push(Point::new(
                page.extent.x0 + (f64::from(x) + 0.5) * page.extent.width() / 16.0,
                page.extent.y0 + (f64::from(y) + 0.5) * page.extent.height() / 16.0,
            ));
        }
    }
    let stride = page.nodes.len().div_ceil(256).max(1);
    points.extend(
        page.nodes
            .iter()
            .step_by(stride)
            .filter_map(|node| node.bounds.map(|bounds| bounds.center()))
            .filter(|point| point.is_finite() && page.extent.contains(*point)),
    );
    points
}

fn spatial_query_timings(page: &crate::source_paints::IndexedPage) -> Result<Value, String> {
    let points = sample_picking_points(page);
    let radius = 0.5;
    let mut candidates = 0;
    for &point in &points {
        let expected = linear_visible_candidates(page, point, radius);
        let actual = page.visible_candidates(point, radius);
        if expected != actual {
            return Err(format!("Spatial candidate mismatch at {point:?}"));
        }
        candidates += actual.len();
        if pdf_redox::inspection::PageInspection::hit_test(page, point, true)
            != page.hit_test(point, true)
        {
            return Err(format!("Spatial geometry mismatch at {point:?}"));
        }
    }
    let mut linear_ms = Vec::new();
    let mut indexed_ms = Vec::new();
    let mut geometry_linear_ms = Vec::new();
    let mut geometry_indexed_ms = Vec::new();
    for _ in 0..5 {
        let ((), linear) = timed(|| {
            for &point in &points {
                std::hint::black_box(linear_visible_candidates(page, point, radius));
            }
        });
        let ((), indexed) = timed(|| {
            for &point in &points {
                std::hint::black_box(page.visible_candidates(point, radius));
            }
        });
        let ((), geometry_linear) = timed(|| {
            for &point in &points {
                std::hint::black_box(pdf_redox::inspection::PageInspection::hit_test(
                    page, point, true,
                ));
            }
        });
        let ((), geometry_indexed) = timed(|| {
            for &point in &points {
                std::hint::black_box(page.hit_test(point, true));
            }
        });
        linear_ms.push(linear);
        indexed_ms.push(indexed);
        geometry_linear_ms.push(geometry_linear);
        geometry_indexed_ms.push(geometry_indexed);
    }
    Ok(json!({
        "points":points.len(), "radius":radius, "candidates":candidates,
        "linear_ms":linear_ms, "indexed_ms":indexed_ms,
        "geometry_linear_ms":geometry_linear_ms, "geometry_indexed_ms":geometry_indexed_ms,
    }))
}

fn overlay_query_timings(page: &crate::source_paints::IndexedPage) -> Result<Value, String> {
    let points = sample_picking_points(page);
    let extent = page.extent.size();
    let mut samples = Vec::new();
    for zoom in [1.0, 4.0, 16.0] {
        let viewports = points
            .iter()
            .map(|&point| {
                Rect::from_center_size(point, (extent.width / zoom, extent.height / zoom))
            })
            .collect::<Vec<_>>();
        for include_scopes in [false, true] {
            let scalar = |viewport: &Rect| {
                page.nodes
                    .iter()
                    .enumerate()
                    .filter_map(|(id, node)| {
                        (node.bounds.is_none_or(|bounds| bounds.overlaps(*viewport))
                            && (include_scopes || !node.kind.is_scope()))
                        .then_some(id)
                    })
                    .collect::<Vec<_>>()
            };
            let indexed = |viewport: &Rect| page.overlay_nodes(*viewport, include_scopes, &[]);
            let sample = compare_queries(&viewports, scalar, indexed)?;
            samples.push(json!({"zoom":zoom, "scopes":include_scopes, "query":sample}));
        }
    }
    let mut objects = page
        .nodes
        .iter()
        .step_by(page.nodes.len().div_ceil(256).max(1))
        .flat_map(|node| {
            node.source
                .into_iter()
                .chain(node.resources.iter().copied())
        })
        .collect::<Vec<_>>();
    objects.sort_unstable();
    objects.dedup();
    let object_queries = compare_queries(
        &objects,
        |&object| {
            page.nodes
                .iter()
                .enumerate()
                .filter_map(|(id, node)| {
                    (node.source == Some(object)
                        || node.resources.contains(&object)
                        || node
                            .origins
                            .iter()
                            .any(|origin| origin.object == Some(object))
                        || node
                            .invocation
                            .iter()
                            .any(|frame| frame.source.object.map(Into::into) == Some(object)))
                    .then_some(id)
                })
                .collect::<Vec<_>>()
        },
        |&object| page.object_nodes(object).to_vec(),
    )?;
    Ok(json!({"viewports":samples, "objects":object_queries}))
}

fn compare_queries<Q: std::fmt::Debug>(
    queries: &[Q],
    scalar: impl Fn(&Q) -> Vec<usize>,
    indexed: impl Fn(&Q) -> Vec<usize>,
) -> Result<Value, String> {
    let mut matches = 0;
    for query in queries {
        let expected = scalar(query);
        if indexed(query) != expected {
            return Err(format!("Indexed overlay differs at {query:?}"));
        }
        matches += expected.len();
    }
    let measure = |lookup: &dyn Fn(&Q) -> Vec<usize>| {
        timed(|| {
            for query in queries {
                std::hint::black_box(lookup(query));
            }
        })
        .1
    };
    let mut scalar_ms = Vec::new();
    let mut indexed_ms = Vec::new();
    for _ in 0..5 {
        scalar_ms.push(measure(&scalar));
        indexed_ms.push(measure(&indexed));
    }
    Ok(
        json!({"queries":queries.len(), "matches":matches, "scalar_ms":scalar_ms, "indexed_ms":indexed_ms}),
    )
}

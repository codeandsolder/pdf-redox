//! Reverse navigation from exact decoded source ranges to paint occurrences.
use crate::{overlay_bounds::OverlayBounds, spatial_paints::PaintBoundsIndex};
use pdf_redox::{
    ObjectId,
    inspection::{PageInspection, PaintKind},
};
use std::{
    collections::BTreeMap,
    ops::{Deref, Range},
};
use yarugc_app::kurbo::{Point, Rect};

#[derive(Debug, Clone, Copy)]
struct Entry {
    start: usize,
    end: usize,
    paint: usize,
    prefix_end: usize,
}

/// One immutable page inspection with its reverse provenance index.
/// Constructed on the worker, cached with the inspection, and shared by
/// all raster frames. Paint IDs are the original encounter-order indices.
#[derive(Debug)]
pub struct IndexedPage {
    page: PageInspection,
    streams: Vec<Vec<Entry>>,
    bounds: PaintBoundsIndex,
    overlays: OverlayBounds,
    objects: BTreeMap<ObjectId, Vec<usize>>,
}

impl Deref for IndexedPage {
    type Target = PageInspection;

    fn deref(&self) -> &Self::Target {
        &self.page
    }
}

impl IndexedPage {
    pub fn new(page: PageInspection) -> Self {
        let mut streams = vec![Vec::new(); page.contents.len()];
        for (paint, node) in page.nodes.iter().enumerate() {
            if node.kind.is_scope() {
                continue;
            }
            for position in &node.positions {
                if let Some(operator) = &position.operator
                    && !operator.span.is_empty()
                    && let Some(entries) = streams.get_mut(position.stream)
                {
                    entries.push(Entry {
                        start: operator.span.start,
                        end: operator.span.end,
                        paint,
                        prefix_end: 0,
                    });
                }
            }
        }
        for entries in &mut streams {
            entries.sort_unstable_by_key(|entry| (entry.start, entry.end, entry.paint));
            entries.dedup_by_key(|entry| (entry.start, entry.end, entry.paint));
            let mut end = 0;
            for entry in entries {
                end = end.max(entry.end);
                entry.prefix_end = end;
            }
        }
        let bounds = PaintBoundsIndex::new(&page);
        let objects = index_objects(&page);
        let overlays = OverlayBounds::new(&page);
        Self {
            page,
            streams,
            bounds,
            overlays,
            objects,
        }
    }

    /// Exact geometry selection, using the core predicate after broadphase.
    pub fn hit_test(&self, point: Point, include_invisible: bool) -> Vec<usize> {
        self.bounds
            .candidates(point, 0.0, false)
            .into_iter()
            .filter(|&id| self.page.paint_contains(id, point, include_invisible))
            .collect()
    }

    /// Conservative candidates for the renderer's visible contribution test.
    /// Preserve unknown bounds and the antialias margin; do not test outlines
    /// or opacity here.
    pub fn visible_candidates(&self, point: Point, radius: f64) -> Vec<usize> {
        self.bounds
            .candidates(point, radius, true)
            .into_iter()
            .filter(|&id| {
                let node = &self.page.nodes[id];
                node.address.is_some() && node.kind != PaintKind::InvisibleText
            })
            .collect()
    }

    /// Nodes with geometry potentially visible in this viewport, preserving
    /// original painter order, including clip and other scope nodes.
    pub fn overlay_nodes(
        &self,
        viewport: Rect,
        include_scopes: bool,
        selected: &[usize],
    ) -> Vec<usize> {
        self.overlays
            .overlapping(viewport, include_scopes, selected)
    }

    /// Every node whose source, resource, source span or enclosing invocation
    /// refers to this COS object, in encounter order and without duplicates.
    pub fn object_nodes(&self, object: ObjectId) -> &[usize] {
        self.objects.get(&object).map_or(&[], Vec::as_slice)
    }

    /// Find every distinct paint whose direct or enclosing invocation
    /// overlaps this half-open decoded byte range. Prefix maxima also
    /// handle nested/overlapping spans without assuming disjoint operators.
    pub fn matching_paints(&self, stream: usize, span: &Range<usize>) -> Vec<usize> {
        let Some(entries) = self.streams.get(stream).filter(|_| !span.is_empty()) else {
            return Vec::new();
        };
        let start = entries.partition_point(|entry| entry.prefix_end <= span.start);
        let end = entries.partition_point(|entry| entry.start < span.end);
        let mut matches = entries[start.min(end)..end]
            .iter()
            .filter(|entry| entry.end > span.start)
            .map(|entry| entry.paint)
            .collect::<Vec<_>>();
        matches.sort_unstable();
        matches.dedup();
        matches
    }
}

fn index_objects(page: &PageInspection) -> BTreeMap<ObjectId, Vec<usize>> {
    let mut objects: BTreeMap<ObjectId, Vec<usize>> = BTreeMap::new();
    for (id, node) in page.nodes.iter().enumerate() {
        let references = node
            .source
            .into_iter()
            .chain(node.resources.iter().copied())
            .chain(node.origins.iter().filter_map(|origin| origin.object))
            .chain(
                node.invocation
                    .iter()
                    .filter_map(|frame| frame.source.object.map(Into::into)),
            );
        for object in references {
            let ids = objects.entry(object).or_default();
            if ids.last() != Some(&id) {
                ids.push(id);
            }
        }
    }
    objects
}

/// Independent exhaustive reference for the benchmark and real-document
/// provenance tests. Matches the original selection-highlighting predicate.
pub fn linear_object_nodes(page: &PageInspection, object: ObjectId) -> Vec<usize> {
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
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_redox::SourcePdf;

    #[test]
    fn spatial_index_matches_geometry_and_renderer_broadphase_on_real_paints()
    -> Result<(), Box<dyn std::error::Error>> {
        for fixture in [
            crate::worker::tests::fixture()?,
            crate::worker::tests::repeated_form_fixture()?,
            crate::worker::tests::hidden_inline_fixture()?,
        ] {
            let source = SourcePdf::from_bytes(fixture)?;
            let page = IndexedPage::new(source.inspect_page(0)?);
            for x in (-5..=105).step_by(5) {
                for y in (-5..=105).step_by(5) {
                    let point = Point::new(f64::from(x), f64::from(y));
                    for invisible in [false, true] {
                        assert_eq!(
                            page.hit_test(point, invisible),
                            page.page.hit_test(point, invisible)
                        );
                    }
                    for radius in [0.125, 2.0, 20.0] {
                        let expected = page
                            .nodes
                            .iter()
                            .enumerate()
                            .rev()
                            .filter_map(|(id, node)| {
                                (node.address.is_some()
                                    && node.kind != PaintKind::InvisibleText
                                    && node.bounds.is_none_or(|bounds| {
                                        bounds.inflate(radius, radius).contains(point)
                                    }))
                                .then_some(id)
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(page.visible_candidates(point, radius), expected);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn overlay_index_preserves_painter_order_and_cos_provenance()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(crate::worker::tests::repeated_form_fixture()?)?;
        let page = IndexedPage::new(source.inspect_page(0)?);
        for x in (-5..=105).step_by(5) {
            for y in (-5..=105).step_by(5) {
                let viewport = Rect::from_origin_size((f64::from(x), f64::from(y)), (15.0, 20.0));
                let expected = page
                    .nodes
                    .iter()
                    .enumerate()
                    .filter_map(|(id, node)| {
                        node.bounds
                            .is_none_or(|bounds| bounds.overlaps(viewport))
                            .then_some(id)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(page.overlay_nodes(viewport, true, &[]), expected);
            }
        }
        for number in 1..=8 {
            let object = ObjectId::new(number, 0);
            let expected = linear_object_nodes(&page, object);
            assert_eq!(page.object_nodes(object), expected);
        }
        // The inner Form has four distinct rendered vector occurrences.
        let inner = page.object_nodes(ObjectId::new(6, 0));
        assert_eq!(
            inner
                .iter()
                .filter(|&&id| page.nodes[id].kind == PaintKind::Vector)
                .count(),
            4
        );
        Ok(())
    }

    #[test]
    fn reverse_index_matches_every_source_byte_and_repeated_invocation()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(crate::worker::tests::repeated_form_fixture()?)?;
        let page = IndexedPage::new(source.inspect_page(0)?);
        let inner = page
            .contents
            .iter()
            .position(|content| {
                content.source.object.map(ObjectId::from) == Some(ObjectId::new(6, 0))
            })
            .ok_or("missing inner form")?;
        let vectors = page
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(id, node)| (node.kind == PaintKind::Vector).then_some(id))
            .collect::<Vec<_>>();
        assert_eq!(vectors.len(), 4);
        let bytes = page.contents[inner].bytes();
        let start = bytes.len() - 1;
        assert_eq!(&bytes[start..], b"f");
        assert_eq!(page.matching_paints(inner, &(start..start + 1)), vectors);
        // Exhaustive range queries on real interpreted nested forms, including
        // whitespace, boundaries, caller instructions and multiple operators.
        for (stream, content) in page.contents.iter().enumerate() {
            for start in 0..=content.bytes().len() {
                for end in start..=content.bytes().len() {
                    let span = start..end;
                    let expected = page
                        .nodes
                        .iter()
                        .enumerate()
                        .filter_map(|(id, node)| {
                            (!span.is_empty()
                                && !node.kind.is_scope()
                                && node.positions.iter().any(|position| {
                                    position.stream == stream
                                        && position.operator.as_ref().is_some_and(|op| {
                                            op.span.start.max(start) < op.span.end.min(end)
                                        })
                                }))
                            .then_some(id)
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        page.matching_paints(stream, &span),
                        expected,
                        "stream {stream}, bytes {span:?}"
                    );
                }
            }
        }
        assert_eq!(page.matching_paints(usize::MAX, &(0..1)), [] as [usize; 0]);
        Ok(())
    }
}

//! Reverse navigation from exact decoded source ranges to paint occurrences.
use crate::spatial_paints::PaintBoundsIndex;
use pdf_redox::inspection::{PageInspection, PaintKind};
use std::ops::{Deref, Range};
use yarugc_app::kurbo::Point;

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
        Self {
            page,
            streams,
            bounds,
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

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_redox::{ObjectId, SourcePdf};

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

//! Painter-ordered viewport culling. Unlike point picking, a viewport can
//! include most of a page and many enclosing scopes. Keep compact ordered
//! bounds blocks so a dense result never requires spatial sorting.
use pdf_redox::inspection::PageInspection;
use yarugc_app::kurbo::Rect;

const BLOCK_SIZE: usize = 32;

#[derive(Debug, Clone, Copy)]
struct Entry {
    id: usize,
    bounds: Option<Rect>,
}

#[derive(Debug)]
struct OrderedBounds {
    entries: Vec<Entry>,
    envelopes: Vec<Option<Rect>>,
}

impl OrderedBounds {
    fn new(entries: Vec<Entry>) -> Self {
        let envelopes = entries
            .chunks(BLOCK_SIZE)
            .map(|block| {
                block
                    .iter()
                    .filter_map(|entry| entry.bounds.map(|bounds| bounds.abs()))
                    .reduce(|a, b| a.union(b))
            })
            .collect();
        Self { entries, envelopes }
    }

    fn overlapping(&self, viewport: Rect) -> Vec<usize> {
        let mut result = Vec::new();
        for (block, envelope) in self.entries.chunks(BLOCK_SIZE).zip(&self.envelopes) {
            if envelope.is_none_or(|bounds| viewport.contains_rect(bounds)) {
                result.extend(block.iter().map(|entry| entry.id));
            } else if envelope.is_some_and(|bounds| !bounds.overlaps(viewport)) {
                result.extend(
                    block
                        .iter()
                        .filter_map(|entry| entry.bounds.is_none().then_some(entry.id)),
                );
            } else {
                result.extend(block.iter().filter_map(|entry| {
                    entry
                        .bounds
                        .is_none_or(|bounds| bounds.overlaps(viewport))
                        .then_some(entry.id)
                }));
            }
        }
        result
    }
}

#[derive(Debug)]
pub struct OverlayBounds {
    paints: OrderedBounds,
    scopes: OrderedBounds,
}

impl OverlayBounds {
    pub fn new(page: &PageInspection) -> Self {
        Self::from_bounds(
            page.nodes
                .iter()
                .enumerate()
                .map(|(id, node)| (id, node.kind.is_scope(), node.bounds)),
        )
    }

    fn from_bounds(bounds: impl IntoIterator<Item = (usize, bool, Option<Rect>)>) -> Self {
        let mut paints = Vec::new();
        let mut scopes = Vec::new();
        for (id, scope, bounds) in bounds {
            // NaN endpoints fail the exact overlap predicate. Unknown bounds
            // are different: they must remain eligible, even off-page.
            if bounds.is_some_and(|rect| {
                [rect.x0, rect.x1, rect.y0, rect.y1]
                    .iter()
                    .any(|v| v.is_nan())
            }) {
                continue;
            }
            if scope { &mut scopes } else { &mut paints }.push(Entry { id, bounds });
        }
        Self {
            paints: OrderedBounds::new(paints),
            scopes: OrderedBounds::new(scopes),
        }
    }

    /// Bounds overlays include all scopes. Color/geometry overlays only
    /// include paints plus explicitly selected scopes. Both preserve the
    /// original painter order and the exact inclusive overlap predicate.
    pub fn overlapping(
        &self,
        viewport: Rect,
        include_scopes: bool,
        selected: &[usize],
    ) -> Vec<usize> {
        let paints = self.paints.overlapping(viewport);
        let scopes = if include_scopes {
            self.scopes.overlapping(viewport)
        } else {
            selected
                .iter()
                .filter_map(|&id| {
                    let index = self
                        .scopes
                        .entries
                        .binary_search_by_key(&id, |entry| entry.id)
                        .ok()?;
                    self.scopes.entries[index]
                        .bounds
                        .is_none_or(|bounds| bounds.overlaps(viewport))
                        .then_some(id)
                })
                .collect()
        };
        merge_ordered(paints, scopes)
    }
}

/// Both inputs contain distinct IDs and refer to disjoint node classes.
fn merge_ordered(paints: Vec<usize>, scopes: Vec<usize>) -> Vec<usize> {
    if scopes.is_empty() {
        return paints;
    }
    if paints.is_empty() {
        return scopes;
    }
    let mut result = Vec::with_capacity(paints.len() + scopes.len());
    let mut paint = 0;
    for scope in scopes {
        let end = paint + paints[paint..].partition_point(|&id| id < scope);
        result.extend_from_slice(&paints[paint..end]);
        result.push(scope);
        paint = end;
    }
    result.extend_from_slice(&paints[paint..]);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_blocks_preserve_order_scope_selection_and_exact_overlap() {
        let mut boxes = (0..256)
            .map(|id| {
                let x = f64::from(id % 16) * 7.0;
                let y = f64::from(id / 16) * 9.0;
                (id % 3 == 0, Some(Rect::new(x, y, x + 5.0, y + 6.0)))
            })
            .collect::<Vec<_>>();
        boxes.extend([
            (true, None),
            (false, None),
            (true, Some(Rect::new(0.0, 0.0, 0.0, 0.0))),
            (false, Some(Rect::new(2.0, 3.0, 1.0, 2.0))),
            (
                true,
                Some(Rect::new(f64::NEG_INFINITY, -10.0, f64::INFINITY, 10.0)),
            ),
            (false, Some(Rect::new(f64::NAN, 0.0, 10.0, 10.0))),
        ]);
        let index = OverlayBounds::from_bounds(
            boxes
                .iter()
                .copied()
                .enumerate()
                .map(|(id, (scope, bounds))| (id, scope, bounds)),
        );
        let selected = [0, 3, 5, 120, 255, 256, 258, 260];
        for x in (-5..120).step_by(5) {
            for y in (-5..150).step_by(5) {
                for size in [(0.0, 0.0), (7.0, 9.0), (35.0, 50.0), (200.0, 200.0)] {
                    let viewport = Rect::from_origin_size((f64::from(x), f64::from(y)), size);
                    for include_scopes in [false, true] {
                        let expected = boxes
                            .iter()
                            .enumerate()
                            .filter_map(|(id, (scope, bounds))| {
                                (bounds.is_none_or(|bounds| bounds.overlaps(viewport))
                                    && (!scope || include_scopes || selected.contains(&id)))
                                .then_some(id)
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(
                            index.overlapping(viewport, include_scopes, &selected),
                            expected
                        );
                    }
                }
            }
        }
    }
}

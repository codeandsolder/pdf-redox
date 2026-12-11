//! Bounding-volume hierarchy for paint candidates, independent of exact
//! outline/clipping tests and renderer-verified visible contribution.
use pdf_redox::inspection::PageInspection;
use std::{cmp::Reverse, ops::Range};
use yarugc_app::kurbo::{Point, Rect};

const LEAF_SIZE: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Entry {
    paint: usize,
    bounds: Rect,
}

#[derive(Debug)]
enum Children {
    Leaf(Range<usize>),
    Branch([usize; 2]),
}

#[derive(Debug)]
struct Branch {
    bounds: Rect,
    children: Children,
}

#[derive(Debug)]
pub struct PaintBoundsIndex {
    entries: Vec<Entry>,
    branches: Vec<Branch>,
    unbounded: Vec<usize>,
    root: Option<usize>,
}

impl PaintBoundsIndex {
    pub fn new(page: &PageInspection) -> Self {
        Self::from_bounds(
            page.nodes
                .iter()
                .enumerate()
                .map(|(id, node)| (id, node.bounds)),
        )
    }

    fn from_bounds(bounds: impl IntoIterator<Item = (usize, Option<Rect>)>) -> Self {
        let mut entries = Vec::new();
        let mut unbounded = Vec::new();
        for (paint, bounds) in bounds {
            if let Some(bounds) = bounds {
                // A NaN coordinate can never contain a point, even when
                // inflated. Keep infinite, zero-size and inverted bounds:
                // the visible-pick radius can make a degenerate box relevant.
                if ![bounds.x0, bounds.y0, bounds.x1, bounds.y1]
                    .iter()
                    .any(|v| v.is_nan())
                {
                    entries.push(Entry { paint, bounds });
                }
            } else {
                unbounded.push(paint);
            }
        }
        let mut branches = Vec::new();
        let root = (!entries.is_empty()).then(|| build(&mut entries, 0, &mut branches));
        Self {
            entries,
            branches,
            unbounded,
            root,
        }
    }

    /// The same half-open inflated rectangle predicate as the linear scan.
    /// Return encounter-order paint IDs, topmost first. Unknown geometry is
    /// eligible only when requested by renderer-verified picking.
    pub fn candidates(&self, point: Point, radius: f64, include_unbounded: bool) -> Vec<usize> {
        let mut result = Vec::new();
        if include_unbounded {
            result.extend_from_slice(&self.unbounded);
        }
        if let Some(root) = self.root {
            self.collect(
                root,
                &|bounds| bounds.inflate(radius, radius).contains(point),
                &mut result,
            );
        }
        result.sort_unstable_by_key(|&id| Reverse(id));
        result
    }

    /// Overlay culling includes scopes, degenerate rectangles touching the
    /// viewport, and unknown bounds, in original painter order.
    pub fn overlapping(&self, viewport: Rect) -> Vec<usize> {
        let mut result = self.unbounded.clone();
        if let Some(root) = self.root {
            self.collect(root, &|bounds| bounds.overlaps(viewport), &mut result);
        }
        result.sort_unstable();
        result
    }

    fn collect(&self, index: usize, intersects: &impl Fn(Rect) -> bool, result: &mut Vec<usize>) {
        let branch = &self.branches[index];
        if !intersects(branch.bounds) {
            return;
        }
        match &branch.children {
            Children::Leaf(range) => {
                result.extend(
                    self.entries[range.clone()]
                        .iter()
                        .filter(|entry| intersects(entry.bounds))
                        .map(|entry| entry.paint),
                );
            }
            Children::Branch(children) => {
                for &child in children {
                    self.collect(child, intersects, result);
                }
            }
        }
    }
}

fn build(entries: &mut [Entry], offset: usize, branches: &mut Vec<Branch>) -> usize {
    let bounds = entries
        .iter()
        .skip(1)
        .fold(entries[0].bounds, |bounds, entry| {
            bounds.union(entry.bounds)
        });
    let children = if entries.len() <= LEAF_SIZE {
        Children::Leaf(offset..offset + entries.len())
    } else {
        let x_axis = bounds.width() >= bounds.height();
        let coordinate = |entry: &Entry| {
            let center = entry.bounds.center();
            if x_axis { center.x } else { center.y }
        };
        let middle = entries.len() / 2;
        entries.select_nth_unstable_by(middle, |a, b| {
            coordinate(a)
                .total_cmp(&coordinate(b))
                .then(a.paint.cmp(&b.paint))
        });
        let (left, right) = entries.split_at_mut(middle);
        Children::Branch([
            build(left, offset, branches),
            build(right, offset + middle, branches),
        ])
    };
    let index = branches.len();
    branches.push(Branch { bounds, children });
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_candidates_preserve_half_open_inflated_and_unknown_bounds() {
        let mut boxes = (0..100)
            .map(|id| {
                let x = f64::from(id % 10) * 7.0;
                let y = f64::from(id / 10) * 9.0;
                Some(Rect::new(x, y, x + 5.0, y + 6.0))
            })
            .collect::<Vec<_>>();
        boxes.extend([
            None,
            Some(Rect::new(0.0, 0.0, 0.0, 0.0)),
            Some(Rect::new(2.0, 3.0, 1.0, 2.0)),
            Some(Rect::new(f64::NEG_INFINITY, -10.0, f64::INFINITY, 10.0)),
            Some(Rect::new(f64::NAN, 0.0, 10.0, 10.0)),
        ]);
        let index = PaintBoundsIndex::from_bounds(boxes.iter().copied().enumerate());
        for x in -2..76 {
            for y in -2..88 {
                let point = Point::new(f64::from(x), f64::from(y));
                let viewport = Rect::from_origin_size(point, (7.0, 9.0));
                let overlays = boxes
                    .iter()
                    .enumerate()
                    .filter_map(|(id, bounds)| {
                        bounds
                            .is_none_or(|bounds| bounds.overlaps(viewport))
                            .then_some(id)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(index.overlapping(viewport), overlays);
                for radius in [0.0, 0.5, 2.0, 16.0] {
                    for include_unbounded in [false, true] {
                        let expected = boxes
                            .iter()
                            .enumerate()
                            .rev()
                            .filter_map(|(id, bounds)| {
                                bounds
                                    .map_or(include_unbounded, |bounds| {
                                        bounds.inflate(radius, radius).contains(point)
                                    })
                                    .then_some(id)
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(index.candidates(point, radius, include_unbounded), expected);
                    }
                }
            }
        }
    }
}

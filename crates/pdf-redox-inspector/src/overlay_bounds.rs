//! Painter-ordered viewport culling. Unlike point picking, a viewport can
//! include most of a page and many enclosing scopes. Compact fixed-size
//! blocks preserve encounter order without sorting or merging dense results.
use pdf_redox::inspection::PageInspection;
use yarugc_app::kurbo::Rect;

const BLOCK_SIZE: usize = u32::BITS as usize;

#[derive(Debug, Default)]
struct Block {
    known: u32,
    unknown: u32,
    paints: u32,
    all_envelope: Option<Rect>,
    paint_envelope: Option<Rect>,
}

impl Block {
    fn insert(&mut self, bit: u32, scope: bool, bounds: Option<Rect>) {
        if !scope {
            self.paints |= bit;
        }
        let Some(bounds) = bounds else {
            self.unknown |= bit;
            return;
        };
        // NaN endpoints fail the exact overlap predicate. Unknown bounds
        // are different: they remain eligible even outside the viewport.
        if [bounds.x0, bounds.x1, bounds.y0, bounds.y1]
            .iter()
            .any(|v| v.is_nan())
        {
            return;
        }
        self.known |= bit;
        // The envelope includes both endpoints even for inverted rectangles,
        // so wholesale admission is valid for their exact overlap predicate.
        let bounds = bounds.abs();
        self.all_envelope = Some(self.all_envelope.map_or(bounds, |old| old.union(bounds)));
        if !scope {
            self.paint_envelope = Some(self.paint_envelope.map_or(bounds, |old| old.union(bounds)));
        }
    }

    const fn overlapping(
        &self,
        bounds: &[Rect],
        viewport: Rect,
        include_scopes: bool,
        selected: u32,
    ) -> u32 {
        let eligible = if include_scopes {
            u32::MAX
        } else {
            self.paints | selected
        };
        let mut known = self.known & eligible;
        let unknown = self.unknown & eligible;
        if known == 0 {
            return unknown;
        }
        let envelope = if include_scopes || selected & !self.paints != 0 {
            self.all_envelope
        } else {
            self.paint_envelope
        };
        if let Some(envelope) = envelope {
            if viewport.contains_rect(envelope) {
                return unknown | known;
            }
            if !envelope.overlaps(viewport) {
                return unknown;
            }
        }
        let mut matches = unknown;
        while known != 0 {
            let bit = known.trailing_zeros();
            let mask = 1u32 << bit;
            known &= !mask;
            if bounds[bit as usize].overlaps(viewport) {
                matches |= mask;
            }
        }
        matches
    }
}

#[derive(Debug)]
pub struct OverlayBounds {
    bounds: Vec<Rect>,
    blocks: Vec<Block>,
}

impl OverlayBounds {
    pub fn new(page: &PageInspection) -> Self {
        Self::from_bounds(
            page.nodes
                .iter()
                .map(|node| (node.kind.is_scope(), node.bounds)),
        )
    }

    fn from_bounds(bounds: impl IntoIterator<Item = (bool, Option<Rect>)>) -> Self {
        let mut rectangles = Vec::new();
        let mut blocks = Vec::new();
        let mut block = Block::default();
        for (scope, bounds) in bounds {
            let bit = 1u32 << (rectangles.len() % BLOCK_SIZE);
            block.insert(bit, scope, bounds);
            rectangles.push(bounds.unwrap_or(Rect::ZERO));
            if rectangles.len().is_multiple_of(BLOCK_SIZE) {
                blocks.push(std::mem::take(&mut block));
            }
        }
        if !rectangles.len().is_multiple_of(BLOCK_SIZE) {
            blocks.push(block);
        }
        Self {
            bounds: rectangles,
            blocks,
        }
    }

    /// Bounds overlays include all scopes. Color/geometry overlays include
    /// paints plus explicitly selected scopes. Unknown bounds are retained.
    /// Selection IDs are sorted in encounter order, like the result.
    pub fn overlapping(
        &self,
        viewport: Rect,
        include_scopes: bool,
        mut selected: &[usize],
    ) -> Vec<usize> {
        let mut result = Vec::new();
        for (index, (block, bounds)) in self
            .blocks
            .iter()
            .zip(self.bounds.chunks(BLOCK_SIZE))
            .enumerate()
        {
            let first = index * BLOCK_SIZE;
            let mut selected_mask = 0;
            if !include_scopes && !selected.is_empty() {
                let end = selected.partition_point(|&id| id < first + bounds.len());
                for &id in &selected[..end] {
                    selected_mask |= 1u32 << (id - first);
                }
                selected = &selected[end..];
            }
            let mut matches = block.overlapping(bounds, viewport, include_scopes, selected_mask);
            // Dense coverage is common for full-page and unknown scope
            // overlays. Copy an entire contiguous block without bit walking.
            if matches == u32::MAX {
                result.extend(first..first + BLOCK_SIZE);
            } else {
                while matches != 0 {
                    let bit = matches.trailing_zeros();
                    result.push(first + bit as usize);
                    matches &= matches - 1;
                }
            }
        }
        result
    }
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
        let index = OverlayBounds::from_bounds(boxes.iter().copied());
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

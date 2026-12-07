//! Page paint inspection, using the same interpreter as the PDF renderer.
//!
//! Coordinates are rotated/cropped page points, with the origin at the top
//! left. Node indices are local to one interpreted page and one PDF revision.
use crate::{Error, ObjectId, Result, SourcePdf};
pub use hayro_interpret::FillRule as PaintFillRule;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, FillRule, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, Paint, SoftMask, StrokeProps, TransformExt,
    font::{Glyph, GlyphRun},
    interpret_page,
    kurbo::{Affine, BezPath, Point, Rect, Shape, Stroke, StrokeOpts, stroke},
};
use hayro_syntax::object::Dict;

/// Kind of interpreted paint or structural scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintKind {
    /// Ordinary vector fill or stroke.
    Vector,
    /// Vector paint using a pattern or shading.
    Pattern,
    /// Positioned glyph run.
    Text,
    /// Invisible or clipping-only text.
    InvisibleText,
    /// Raster image.
    Image,
    /// Stencil image.
    Stencil,
    /// Clipping scope.
    Clip,
    /// Transparency scope.
    Transparency,
    /// Marked-content scope.
    MarkedContent,
    /// Type 3 glyph program.
    Type3,
}

impl PaintKind {
    /// Whether this node represents a structural scope instead of a paint.
    #[must_use = "the classification distinguishes paint from scope nodes"]
    pub const fn is_scope(self) -> bool {
        matches!(
            self,
            Self::Clip | Self::Transparency | Self::MarkedContent | Self::Type3
        )
    }
}

/// One filled shape, already transformed into page coordinates.
#[derive(Debug, Clone)]
pub struct PaintShape {
    /// Outline in display-page coordinates.
    pub path: BezPath,
    /// Fill rule used for hit testing.
    pub rule: FillRule,
}

impl PaintShape {
    fn contains(&self, point: Point) -> bool {
        let winding = self.path.winding(point);
        match self.rule {
            FillRule::NonZero => winding != 0,
            FillRule::EvenOdd => winding % 2 != 0,
        }
    }
}

/// One interpreted paint or scope, in encounter order.
#[derive(Debug, Clone)]
pub struct PaintNode {
    /// Parent scope index, if any.
    pub parent: Option<usize>,
    /// Node classification.
    pub kind: PaintKind,
    /// Human-readable description.
    pub label: String,
    /// Direct source object identity, when exposed by the interpreter.
    pub source: Option<ObjectId>,
    /// Unclipped outline geometry or clip outline.
    pub shapes: Vec<PaintShape>,
    /// Page-space bounding rectangle, conservatively intersected with clips.
    pub bounds: Option<Rect>,
    clips: Vec<usize>,
}

impl PaintNode {
    /// Indices of active clipping scopes in the same page.
    #[must_use = "the indices identify clipping scopes applied to the paint"]
    pub fn clip_indices(&self) -> &[usize] {
        &self.clips
    }
}

/// Interpreted paint tree of one page.
#[derive(Debug, Clone)]
pub struct PageInspection {
    /// Page extent in display coordinates.
    pub extent: Rect,
    /// Indirect page dictionary, when present.
    pub page_object: Option<ObjectId>,
    /// Paint and scope nodes in interpreter encounter order.
    pub nodes: Vec<PaintNode>,
}

impl PageInspection {
    /// Returns paint indices under a point, topmost first. This tests outlines
    /// and clipping paths, not final composited opacity or image alpha samples.
    #[must_use = "the result identifies the paint nodes under the point"]
    pub fn hit_test(&self, point: Point, include_invisible: bool) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(id, node)| {
                if node.kind.is_scope()
                    || (!include_invisible && node.kind == PaintKind::InvisibleText)
                    || !node.bounds.is_some_and(|bounds| bounds.contains(point))
                    || !node.shapes.iter().any(|shape| shape.contains(point))
                    || !node.clips.iter().all(|clip| {
                        self.nodes[*clip]
                            .shapes
                            .iter()
                            .any(|shape| shape.contains(point))
                    })
                {
                    None
                } else {
                    Some(id)
                }
            })
            .collect()
    }
}

impl SourcePdf {
    /// Interpret a page for inspection without decoding image payloads.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested page is absent or has an invalid extent.
    pub fn inspect_page(&self, index: usize) -> Result<PageInspection> {
        let page = self
            .syntax()
            .pages()
            .get(index)
            .ok_or_else(|| Error::Invalid(format!("page {index} is absent")))?;
        let (width, height) = page.render_dimensions();
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return Err(Error::Invalid("invalid display page dimensions".to_owned()));
        }
        let extent = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            extent,
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut device = Inspector {
            page: PageInspection {
                extent,
                page_object: page.raw().obj_id().map(Into::into),
                nodes: Vec::new(),
            },
            scopes: Vec::new(),
        };
        interpret_page(page, &mut context, &mut device);
        Ok(device.page)
    }
}

struct Inspector {
    page: PageInspection,
    scopes: Vec<usize>,
}

impl Inspector {
    fn add(
        &mut self,
        kind: PaintKind,
        label: String,
        source: Option<ObjectId>,
        shapes: Vec<PaintShape>,
    ) -> usize {
        let clips: Vec<_> = self
            .scopes
            .iter()
            .copied()
            .filter(|id| self.page.nodes[*id].kind == PaintKind::Clip)
            .collect();
        let mut bounds = shapes
            .iter()
            .filter(|shape| !shape.path.is_empty())
            .map(|shape| shape.path.bounding_box())
            .filter(Rect::is_finite)
            .reduce(|left, right| left.union(right))
            .map(|bounds| bounds.intersect(self.page.extent));
        for clip in &clips {
            bounds = bounds
                .zip(self.page.nodes[*clip].bounds)
                .map(|(a, b)| a.intersect(b));
        }
        let id = self.page.nodes.len();
        self.page.nodes.push(PaintNode {
            parent: self.scopes.last().copied(),
            kind,
            label,
            source,
            shapes,
            bounds,
            clips,
        });
        if kind.is_scope() {
            self.scopes.push(id);
        }
        id
    }

    fn end(&mut self, kind: PaintKind) {
        if let Some(position) = self
            .scopes
            .iter()
            .rposition(|id| self.page.nodes[*id].kind == kind)
        {
            self.scopes.remove(position);
        }
    }
}

fn shapes(path: &BezPath, transform: Affine, mode: &DrawMode) -> Vec<PaintShape> {
    let fill = |rule| PaintShape {
        path: transform * path.clone(),
        rule,
    };
    let outline = |props: &StrokeProps| {
        // PDF hairlines have device-dependent width; use a one-point selection
        // outline instead of losing them completely at nominal resolution.
        let width = if props.line_width > 0.0 {
            f64::from(props.line_width)
        } else {
            1.0
        };
        let style = Stroke {
            width,
            join: props.line_join,
            miter_limit: f64::from(props.miter_limit),
            start_cap: props.line_cap,
            end_cap: props.line_cap,
            dash_pattern: props.dash_array.iter().copied().map(f64::from).collect(),
            dash_offset: f64::from(props.dash_offset),
        };
        PaintShape {
            path: transform * stroke(path.iter(), &style, &StrokeOpts::default(), 0.1),
            rule: FillRule::NonZero,
        }
    };
    match mode {
        DrawMode::Fill(rule) => vec![fill(*rule)],
        DrawMode::Stroke(props) => vec![outline(props)],
        DrawMode::FillAndStroke(rule, props) => vec![fill(*rule), outline(props)],
        DrawMode::Invisible => vec![fill(FillRule::NonZero)],
    }
}

impl<'a> Device<'a> for Inspector {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        let kind = if matches!(props.paint, Paint::Pattern(_)) {
            PaintKind::Pattern
        } else {
            PaintKind::Vector
        };
        self.add(
            kind,
            format!("{mode:?} · {} segments", path.elements().len()),
            None,
            shapes(path, props.transform, mode),
        );
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let (kind, source) = match &image {
            Image::Raster(image) => (PaintKind::Image, image.stream().dict().obj_id()),
            Image::Stencil(image) => (PaintKind::Stencil, image.stream().dict().obj_id()),
        };
        let (width, height) = (image.width(), image.height());
        let rect = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        self.add(
            kind,
            format!("{width} × {height} px"),
            source.map(Into::into),
            shapes(
                &rect.to_path(0.1),
                props.transform,
                &DrawMode::Fill(FillRule::NonZero),
            ),
        );
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        let kind = if matches!(mode, DrawMode::Invisible) {
            PaintKind::InvisibleText
        } else {
            PaintKind::Text
        };
        let mut outlines = Vec::new();
        for glyph in run.glyphs() {
            if let Glyph::Outline(outline) = &**glyph {
                let path = glyph.transform() * outline.outline();
                outlines.extend(shapes(&path, props.transform, mode));
            }
        }
        self.add(
            kind,
            format!("{} glyphs · {mode:?}", run.glyphs().len()),
            None,
            outlines,
        );
        if !matches!(mode, DrawMode::Invisible) {
            for glyph in run.glyphs() {
                if let Glyph::Type3(g) = &**glyph {
                    self.add(
                        PaintKind::Type3,
                        format!("Type 3 glyph {}", glyph.char_code()),
                        None,
                        Vec::new(),
                    );
                    g.interpret(self, props.transform, glyph.transform(), &props.paint);
                    self.end(PaintKind::Type3);
                }
            }
        }
    }

    fn push_clip_path(&mut self, clip: &ClipPath) {
        self.add(
            PaintKind::Clip,
            "Clip path".to_owned(),
            None,
            vec![PaintShape {
                path: clip.path.clone(),
                rule: clip.fill,
            }],
        );
    }

    fn pop_clip(&mut self) {
        self.end(PaintKind::Clip);
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        _: Option<SoftMask<'a>>,
        mode: BlendMode,
        isolated: bool,
        knockout: bool,
    ) {
        self.add(
            PaintKind::Transparency,
            format!("{mode:?} · opacity {opacity:.3} · isolated {isolated} · knockout {knockout}"),
            None,
            Vec::new(),
        );
    }

    fn pop_transparency_group(&mut self) {
        self.end(PaintKind::Transparency);
    }

    fn begin_marked_content(&mut self, tag: &[u8], properties: Option<&Dict<'_>>) {
        self.add(
            PaintKind::MarkedContent,
            format!("/{}", String::from_utf8_lossy(tag)),
            properties.and_then(Dict::obj_id).map(Into::into),
            Vec::new(),
        );
    }

    fn end_marked_content(&mut self) {
        self.end(PaintKind::MarkedContent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ClassicPdfBuilder;

    #[test]
    fn paint_order_and_clip_geometry() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>",
        )?;
        pdf.stream(
            4,
            b"",
            b"0 0 100 100 re f q 0 0 40 40 re W n 0 0 80 80 re f Q",
        )?;
        let source = SourcePdf::from_bytes(pdf.finish(1)?)?;
        let page = source.inspect_page(0)?;
        assert_eq!(page.extent, Rect::new(0.0, 0.0, 100.0, 100.0));
        let inside = page.hit_test(Point::new(20.0, 80.0), false);
        assert_eq!(inside.len(), 2);
        assert_eq!(page.nodes[inside[0]].kind, PaintKind::Vector);
        assert!(page.nodes[inside[0]].parent.is_some());
        assert_eq!(page.hit_test(Point::new(60.0, 80.0), false).len(), 1);
        assert!(source.inspect_page(1).is_err());
        Ok(())
    }
}

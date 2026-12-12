//! Page paint inspection, using the same interpreter as the PDF renderer.
//!
//! Coordinates are rotated/cropped page points, with the origin at the top
//! left. Node indices are local to one interpreted page and one PDF revision.
use crate::{Error, ObjectId, Result, SourcePdf};
pub use hayro_interpret::FillRule as PaintFillRule;
use hayro_interpret::{
    BlendMode, ClipPath, ContentFrame, ContentKind, ContentSource, ContentTrace, Context, Device,
    DrawMode, DrawProps, FillRule, Image, ImageDrawProps, InterpreterCache, InterpreterSettings,
    OperatorLocation, Paint, PaintAddress, SoftMask, StrokeProps, TransformExt,
    font::{Glyph, GlyphRun},
    interpret_page,
    kurbo::{Affine, BezPath, Point, Rect, Shape, Stroke, StrokeOpts, stroke},
};
use hayro_syntax::{content::UntypedIter, object::Dict, page::PageContentSegment};
use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, OnceLock},
};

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
    /// A page, nested form, annotation or other content invocation.
    Content,
}

impl PaintKind {
    /// Whether this node represents a structural scope instead of a paint.
    #[must_use = "the classification distinguishes paint from scope nodes"]
    pub const fn is_scope(self) -> bool {
        matches!(
            self,
            Self::Clip | Self::Transparency | Self::MarkedContent | Self::Type3 | Self::Content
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

/// Decoded bytes of a paint's originating instruction or its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpan {
    /// Indirect stream identity if available.
    pub object: Option<ObjectId>,
    /// Original Contents array index for page content.
    pub content_index: Option<usize>,
    /// Decoded stream byte range.
    pub bytes: Range<usize>,
    /// Nesting level of this source.
    pub depth: usize,
}

/// Exact decoded bytes of an interpreted content stream.
#[derive(Debug, Clone)]
pub struct InspectionContent {
    /// Kind and indirect identity of this stream.
    pub source: ContentSource,
    /// Unmodified decoded bytes, including whitespace and inline image data.
    bytes: Arc<[u8]>,
    instructions: Arc<OnceLock<Arc<InstructionIndex>>>,
}

impl InspectionContent {
    fn new(source: ContentSource, bytes: &[u8]) -> Self {
        Self {
            source,
            bytes: Arc::from(bytes),
            instructions: Arc::new(OnceLock::new()),
        }
    }

    /// Immutable decoded byte snapshot shared with the instruction index.
    #[must_use = "these bytes are the source of all indexed ranges"]
    pub const fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    /// The already-built index, without parsing or waiting.
    #[must_use = "the index is shared across cloned content snapshots"]
    pub fn cached_instruction_index(&self) -> Option<Arc<InstructionIndex>> {
        self.instructions.get().cloned()
    }

    /// Build or reuse the immutable instruction index. The caller can stop
    /// between complete instructions, in which case no partial index is published.
    #[must_use = "None indicates cancellation rather than an empty stream"]
    pub fn instruction_index(
        &self,
        current: impl FnMut() -> bool,
    ) -> Option<Arc<InstructionIndex>> {
        if let Some(index) = self.cached_instruction_index() {
            return Some(index);
        }
        let index = Arc::new(InstructionIndex::build(&self.bytes, current)?);
        Some(self.instructions.get_or_init(|| index).clone())
    }
}

/// Exact untyped instruction spans in decoded content, including inline
/// images and instructions which the renderer does not interpret.
#[derive(Debug)]
pub struct InstructionIndex {
    spans: Vec<Range<usize>>,
    // The number of preceding non-inline instructions at each BI. This is
    // monotone even for consecutive inline images.
    inline_positions: Vec<usize>,
}

impl InstructionIndex {
    /// Index the complete parseable instruction prefix, stopping cooperatively
    /// if the caller no longer needs it.
    #[must_use = "None indicates cancellation"]
    pub fn build(bytes: &[u8], mut current: impl FnMut() -> bool) -> Option<Self> {
        let mut iter = UntypedIter::new(bytes);
        let mut spans = Vec::new();
        let mut inline_positions = Vec::new();
        while current() {
            let Some(instruction) = iter.next() else {
                return Some(Self {
                    spans,
                    inline_positions,
                });
            };
            if &instruction.operator[..] == b"BI" {
                inline_positions.push(spans.len() - inline_positions.len());
            }
            spans.push(instruction.span());
        }
        None
    }

    /// Byte ranges ordered by the original untyped instruction ordinal.
    #[must_use = "the ranges index the original decoded bytes"]
    pub const fn spans(&self) -> &[Range<usize>] {
        self.spans.as_slice()
    }

    /// Match the optimizer's hidden-text ordinal, which excludes BI.
    #[must_use = "the range identifies the original instruction bytes"]
    pub fn non_inline_span(&self, ordinal: usize) -> Option<Range<usize>> {
        let skipped = self
            .inline_positions
            .partition_point(|&position| position <= ordinal);
        self.spans.get(ordinal.checked_add(skipped)?).cloned()
    }
}

/// A location in an inspected content stream.
#[derive(Debug, Clone)]
pub struct ContentPosition {
    /// Index into the page's content streams.
    pub stream: usize,
    /// Operator and byte range, if an instruction is active.
    pub operator: Option<OperatorLocation>,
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
    /// Resource object or originating content object.
    pub source: Option<ObjectId>,
    /// Exact invocation path, including instruction ordinals and decoded offsets.
    pub invocation: Vec<ContentFrame>,
    /// Source-stream ranges, outermost caller first.
    pub origins: Vec<SourceSpan>,
    /// Decoded stream locations, outermost caller first.
    pub positions: Vec<ContentPosition>,
    /// Other resources referenced by this paint.
    pub resources: Vec<ObjectId>,
    /// Address usable with the renderer to isolate a paint callback.
    pub address: Option<PaintAddress>,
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
    /// Decoded streams reached during interpretation.
    pub contents: Vec<InspectionContent>,
}

impl PageInspection {
    /// Returns paint indices under a point, topmost first. This tests outlines
    /// and clipping paths, not final composited opacity or image alpha samples.
    #[must_use = "the result identifies the paint nodes under the point"]
    pub fn hit_test(&self, point: Point, include_invisible: bool) -> Vec<usize> {
        (0..self.nodes.len())
            .rev()
            .filter(|&id| self.paint_contains(id, point, include_invisible))
            .collect()
    }

    /// Exact outline and clipping test for a single paint candidate. This
    /// does not test final composited opacity or image alpha samples.
    #[must_use = "the result determines whether this paint contains the point"]
    pub fn paint_contains(&self, id: usize, point: Point, include_invisible: bool) -> bool {
        self.nodes.get(id).is_some_and(|node| {
            !node.kind.is_scope()
                && (include_invisible || node.kind != PaintKind::InvisibleText)
                && node.bounds.is_some_and(|bounds| bounds.contains(point))
                && node.shapes.iter().any(|shape| shape.contains(point))
                && node.clips.iter().all(|clip| {
                    self.nodes[*clip]
                        .shapes
                        .iter()
                        .any(|shape| shape.contains(point))
                })
        })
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
                contents: Vec::new(),
            },
            scopes: Vec::new(),
            content_stack: Vec::new(),
            content_lookup: HashMap::new(),
            trace: ContentTrace::default(),
            segments: page.page_content_segments(),
        };
        interpret_page(page, &mut context, &mut device);
        Ok(device.page)
    }
}

struct Inspector<'a> {
    page: PageInspection,
    scopes: Vec<usize>,
    trace: ContentTrace,
    segments: &'a [PageContentSegment],
    content_stack: Vec<Option<usize>>,
    content_lookup: HashMap<ContentSource, usize>,
}

impl Inspector<'_> {
    fn origins(&self) -> Vec<SourceSpan> {
        let mut origins = Vec::new();
        for (depth, frame) in self.trace.frames().iter().enumerate() {
            let Some(op) = &frame.operator else {
                continue;
            };
            if frame.source.kind == ContentKind::Page {
                for segment in self.segments {
                    let start = op.span.start.max(segment.range.start);
                    let end = op.span.end.min(segment.range.end);
                    if start < end {
                        origins.push(SourceSpan {
                            object: segment.object.map(Into::into),
                            content_index: Some(segment.index),
                            bytes: start - segment.range.start..end - segment.range.start,
                            depth,
                        });
                    }
                }
            } else {
                origins.push(SourceSpan {
                    object: frame.source.object.map(Into::into),
                    content_index: None,
                    bytes: op.span.clone(),
                    depth,
                });
            }
        }
        origins
    }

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
        let origins = self.origins();
        let source = source
            .or_else(|| origins.iter().rev().find_map(|span| span.object))
            .or_else(|| {
                self.trace
                    .frames()
                    .iter()
                    .rev()
                    .find_map(|frame| frame.source.object.map(Into::into))
            });
        let address = (!kind.is_scope()).then(|| self.trace.paint());
        self.page.nodes.push(PaintNode {
            parent: self.scopes.last().copied(),
            kind,
            label,
            source,
            invocation: self.trace.frames().to_vec(),
            origins,
            positions: self
                .trace
                .frames()
                .iter()
                .zip(&self.content_stack)
                .filter_map(|(frame, stream)| {
                    Some(ContentPosition {
                        stream: (*stream)?,
                        operator: frame.operator.clone(),
                    })
                })
                .collect(),
            resources: Vec::new(),
            address,
            shapes,
            bounds,
            clips,
        });
        if kind.is_scope() {
            self.scopes.push(id);
        }
        id
    }

    fn link_resources(
        &mut self,
        id: usize,
        paint: Option<&Paint<'_>>,
        mask: Option<&SoftMask<'_>>,
    ) {
        let pattern = paint.and_then(|paint| match paint {
            Paint::Pattern(pattern) => pattern.object_id(),
            Paint::Color(_) => None,
        });
        let resources = [
            pattern,
            mask.and_then(SoftMask::object_id),
            mask.and_then(SoftMask::group_object_id),
        ];
        self.page.nodes[id]
            .resources
            .extend(resources.into_iter().flatten().map(ObjectId::from));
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

impl<'a> Device<'a> for Inspector<'_> {
    fn begin_content(&mut self, source: ContentSource, decoded: Option<&[u8]>) {
        self.trace.begin(source);
        let stream = decoded.map(|bytes| {
            if source.object.is_some()
                && let Some(&id) = self.content_lookup.get(&source)
            {
                return id;
            }
            let id = self.page.contents.len();
            self.page
                .contents
                .push(InspectionContent::new(source, bytes));
            if source.object.is_some() {
                self.content_lookup.insert(source, id);
            }
            id
        });
        self.content_stack.push(stream);
        self.add(
            PaintKind::Content,
            format!("{:?} content", source.kind),
            source.object.map(Into::into),
            Vec::new(),
        );
    }

    fn content_operator(&mut self, location: OperatorLocation) {
        self.trace.operator(location);
    }

    fn end_content(&mut self) {
        // Malformed marked content must not leak its ancestry into the caller.
        if let Some(position) = self
            .scopes
            .iter()
            .rposition(|id| self.page.nodes[*id].kind == PaintKind::Content)
        {
            self.scopes.truncate(position);
        }
        self.content_stack.pop();
        self.trace.end();
    }

    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        let kind = if matches!(props.paint, Paint::Pattern(_)) {
            PaintKind::Pattern
        } else {
            PaintKind::Vector
        };
        let id = self.add(
            kind,
            format!("{mode:?} · {} segments", path.elements().len()),
            None,
            shapes(path, props.transform, mode),
        );
        self.link_resources(id, Some(&props.paint), props.soft_mask.as_ref());
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let (kind, source) = match &image {
            Image::Raster(image) => (PaintKind::Image, image.stream().dict().obj_id()),
            Image::Stencil(image) => (PaintKind::Stencil, image.stream().dict().obj_id()),
        };
        let (width, height) = (image.width(), image.height());
        let rect = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let id = self.add(
            kind,
            format!("{width} × {height} px"),
            source.map(Into::into),
            shapes(
                &rect.to_path(0.1),
                props.transform,
                &DrawMode::Fill(FillRule::NonZero),
            ),
        );
        self.link_resources(id, None, props.soft_mask.as_ref());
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
        let id = self.add(
            kind,
            format!("{} glyphs · {mode:?}", run.glyphs().len()),
            run.font_object().map(Into::into),
            outlines,
        );
        self.link_resources(id, Some(&props.paint), props.soft_mask.as_ref());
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
        mask: Option<SoftMask<'a>>,
        mode: BlendMode,
        isolated: bool,
        knockout: bool,
    ) {
        let id = self.add(
            PaintKind::Transparency,
            format!("{mode:?} · opacity {opacity:.3} · isolated {isolated} · knockout {knockout}"),
            None,
            Vec::new(),
        );
        self.link_resources(id, None, mask.as_ref());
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
    fn instruction_index_is_lazy_shared_and_preserves_optimizer_ordinals() -> Result<()> {
        let bytes = b"q BI /W 1 /H 1 /CS /G /BPC 8 ID x EI BI /W 1 /H 1 /CS /G /BPC 8 ID y EI (hi) Tj % comment\nQ";
        let stream = InspectionContent::new(
            ContentSource {
                kind: ContentKind::Page,
                object: None,
            },
            bytes,
        );
        let clone = stream.clone();
        let mut calls = 0;
        assert!(
            stream
                .instruction_index(|| {
                    calls += 1;
                    calls < 3
                })
                .is_none()
        );
        assert!(clone.cached_instruction_index().is_none());
        let index = clone
            .instruction_index(|| true)
            .ok_or_else(|| Error::Invalid("index unexpectedly cancelled".to_owned()))?;
        assert_eq!(index.spans().len(), 5);
        assert_eq!(&bytes[index.spans()[0].clone()], b"q");
        assert!(bytes[index.spans()[1].clone()].starts_with(b"BI "));
        assert!(bytes[index.spans()[2].clone()].starts_with(b"BI "));
        let non_inline = (0..3)
            .map(|ordinal| index.non_inline_span(ordinal).map(|span| &bytes[span]))
            .collect::<Vec<_>>();
        assert_eq!(
            non_inline,
            [Some(&b"q"[..]), Some(&b"(hi) Tj"[..]), Some(&b"Q"[..])]
        );
        assert!(index.non_inline_span(3).is_none());
        assert!(index.non_inline_span(usize::MAX).is_none());
        let shared = stream
            .cached_instruction_index()
            .ok_or_else(|| Error::Invalid("shared index missing".to_owned()))?;
        assert!(Arc::ptr_eq(&index, &shared));
        Ok(())
    }

    #[test]
    fn provenance_resolves_split_streams_and_repeated_forms() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents [4 0 R 5 0 R] /Resources << /Font << /F1 7 0 R >> /XObject << /Fm 6 0 R >> >> >>")?;
        let first = b"BT /F1 12 Tf 10 10 Td (Hi)";
        let second = b"Tj ET /Fm Do /Fm Do";
        let form = b"1 0 0 rg 0 0 10 10 re f";
        pdf.stream(4, b"", first)?;
        pdf.stream(5, b"", second)?;
        pdf.stream(6, b"/Type /XObject /Subtype /Form /BBox [0 0 10 10]", form)?;
        pdf.object(7, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")?;
        let source = SourcePdf::from_bytes(pdf.finish(1)?)?;
        let page = source.inspect_page(0)?;
        let text = page
            .nodes
            .iter()
            .find(|node| node.kind == PaintKind::Text)
            .ok_or_else(|| Error::Invalid("missing glyph run".to_owned()))?;
        assert_eq!(text.source, Some(ObjectId::new(7, 0)));
        assert_eq!(text.origins.len(), 2);
        assert_eq!(text.origins[0].object, Some(ObjectId::new(4, 0)));
        assert_eq!(&first[text.origins[0].bytes.clone()], b"(Hi)");
        assert_eq!(text.origins[1].object, Some(ObjectId::new(5, 0)));
        assert_eq!(&second[text.origins[1].bytes.clone()], b"Tj");
        let vectors = page
            .nodes
            .iter()
            .filter(|node| node.kind == PaintKind::Vector)
            .collect::<Vec<_>>();
        assert_eq!(vectors.len(), 2);
        assert_ne!(vectors[0].address, vectors[1].address);
        for vector in &vectors {
            let position = vector
                .positions
                .last()
                .ok_or_else(|| Error::Invalid("missing form position".to_owned()))?;
            assert_eq!(page.contents[position.stream].bytes().as_ref(), form);
            assert_eq!(
                vector
                    .origins
                    .last()
                    .ok_or_else(|| Error::Invalid("missing form origin".to_owned()))?
                    .object,
                Some(ObjectId::new(6, 0))
            );
            assert_eq!(
                &form[position
                    .operator
                    .as_ref()
                    .ok_or_else(|| Error::Invalid("missing paint operator".to_owned()))?
                    .span
                    .clone()],
                b"f"
            );
        }
        assert_eq!(
            vectors[0].positions.last().map(|pos| pos.stream),
            vectors[1].positions.last().map(|pos| pos.stream)
        );
        Ok(())
    }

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

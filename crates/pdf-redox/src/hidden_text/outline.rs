//! Renderer-derived glyph geometry for the current editable font graph.

use super::{
    TextState,
    font::{Direction, FontInfo, TextRun},
};
use crate::{
    EditDocument, ObjectHandle, ObjectId, OwnedDictionary, OwnedObject, Result, SourcePdf,
    content::resolved_dictionary,
    geometry::{Matrix, Rect},
    source::CurrentValue,
};
use hayro_cmap::BfString;
use hayro_font::kurbo::{Affine, BezPath, Shape, Vec2};
use hayro_font::{
    CMapResolverFn, Font, FontCache, FontGlyph, FontQuery, FontResolverFn, OutlineGlyph,
};
use hayro_syntax::object::Dict;
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// The syntax backing store must outlive the borrowed renderer fonts. Untouched
/// indirect font graphs can use the original PDF; changed or direct bindings
/// share one isolated snapshot of their current COS dependencies.
pub struct FontSources<'doc> {
    document: &'doc EditDocument,
    original: BTreeMap<Vec<u8>, ObjectId>,
    changed: OwnedObject,
    snapshot: OnceCell<Option<SourcePdf>>,
}

impl<'doc> FontSources<'doc> {
    pub fn new(document: &'doc EditDocument, resources: &OwnedDictionary) -> Result<Self> {
        let mut original = BTreeMap::new();
        let mut changed = OwnedDictionary::new();
        if let Some(fonts) = resolved_dictionary(document, resources.get(b"Font".as_slice()))? {
            for (name, value) in fonts {
                if let Some(id) = unchanged_source_font(document, &value)? {
                    original.insert(name, id);
                } else {
                    changed.insert(name, value);
                }
            }
        }
        Ok(Self {
            document,
            original,
            changed: OwnedObject::Dictionary(changed),
            snapshot: OnceCell::new(),
        })
    }

    fn snapshot(&self) -> Option<&SourcePdf> {
        self.snapshot
            .get_or_init(|| {
                // Diagnostics may still use the independently parsed COS metrics if
                // the renderer cannot load this graph.
                if self.changed.as_dictionary()?.is_empty() {
                    return None;
                }
                crate::writer::write_value_snapshot(
                    self.document,
                    CurrentValue::Owned(&self.changed),
                )
                .and_then(SourcePdf::from_bytes)
                .ok()
            })
            .as_ref()
    }

    pub(super) fn load(&self) -> OutlineFonts<'_> {
        OutlineFonts {
            sources: self,
            resolver: Arc::new(|query| match query {
                // Use the renderer's standard font programs. Unsupported
                // general fallback queries retain COS metric estimates.
                // Hayro may itself select a standard substitute for Type1.
                FontQuery::Standard(font) => Some(font.get_font_data()),
                FontQuery::Fallback(_) => None,
            }),
            cmaps: Arc::new(super::font::cmap_source),
            source_cache: FontCache::new(),
            snapshot_cache: FontCache::new(),
            fonts: RefCell::new(BTreeMap::new()),
        }
    }
}

/// Lazy font loading and outline caching for one scan. Separate syntax
/// caches avoid collisions between original and remapped object identifiers.
pub(super) struct OutlineFonts<'a> {
    sources: &'a FontSources<'a>,
    resolver: FontResolverFn,
    cmaps: CMapResolverFn,
    source_cache: FontCache<'a>,
    snapshot_cache: FontCache<'a>,
    fonts: RefCell<BTreeMap<Vec<u8>, Option<OutlineFont<'a>>>>,
}

impl<'a> OutlineFonts<'a> {
    fn font(&self, name: &[u8]) -> Option<OutlineFont<'a>> {
        let font = if let Some(id) = self.sources.original.get(name) {
            let dict = self
                .sources
                .document
                .source()
                .syntax()
                .xref()
                .get::<Dict<'_>>((*id).into())?;
            self.source_cache.font(&dict, &self.resolver, &self.cmaps)?
        } else {
            let xref = self.sources.snapshot()?.syntax().xref();
            let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
            let fonts = catalog.get::<Dict<'_>>(b"Snapshot")?;
            let dict = fonts.get::<Dict<'_>>(name)?;
            self.snapshot_cache
                .font(&dict, &self.resolver, &self.cmaps)?
        };
        Some(OutlineFont::new(font))
    }

    pub(super) fn measure(
        &self,
        metrics: &FontInfo,
        strings: &[Vec<u8>],
        adjustments: &[f64],
        text: &TextState,
        page_transform: Matrix,
        need_bounds: bool,
    ) -> Option<TextRun> {
        let mut fonts = self.fonts.borrow_mut();
        let font = fonts
            .entry(text.font.clone())
            .or_insert_with(|| self.font(&text.font))
            .as_ref()?;
        font.measure(
            metrics,
            strings,
            adjustments,
            text,
            page_transform,
            need_bounds,
        )
    }
}

fn unchanged_source_font(document: &EditDocument, value: &OwnedObject) -> Result<Option<ObjectId>> {
    let OwnedObject::Reference(handle) = value else {
        return Ok(None);
    };
    let Some((ObjectHandle::Existing(id), CurrentValue::Source(..))) =
        document.resolve_current_handle(*handle)?
    else {
        return Ok(None);
    };
    if document.overlay().is_empty()
        || document.reachable_from([ObjectHandle::Existing(id)]).is_ok_and(|handles| {
            handles.into_iter().all(|handle| matches!(handle, ObjectHandle::Existing(id) if document.overlay().change(id).is_none()))
        })
    {
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

#[derive(Clone, Copy)]
struct LinearBounds {
    key: [u64; 4],
    bounds: Option<Rect>,
}

struct GlyphGeometry {
    outline: Option<OutlineGlyph>,
    path: OnceCell<BezPath>,
    linear_bounds: Cell<Option<LinearBounds>>,
    advance: Vec2,
    origin: Vec2,
    stretch: f64,
    unicode: Option<BfString>,
}

impl GlyphGeometry {
    // Translation does not change glyph extent. Keep just the last linear
    // transform per character, so ordinary repeated text is cheap while
    // pathological transform sequences cannot grow an unbounded cache.
    fn transformed_bounds(&self, matrix: Matrix) -> std::result::Result<Option<Rect>, ()> {
        if !matrix.is_finite() {
            return Err(());
        }
        let key = [matrix.a, matrix.b, matrix.c, matrix.d].map(f64::to_bits);
        let bounds = if let Some(cached) =
            self.linear_bounds.get().filter(|cached| cached.key == key)
        {
            cached.bounds
        } else {
            let Some(outline) = &self.outline else {
                // A Type3 glyph program has no ordinary font outline.
                return Ok(None);
            };
            let path = self.path.get_or_init(|| outline.outline());
            if !path.is_finite() {
                return Err(());
            }
            let affine = Affine::new([matrix.a, matrix.b, matrix.c, matrix.d, 0.0, 0.0]);
            let mut bounds: Option<Rect> = None;
            // Bound actual transformed Bezier segments, never the corners of
            // an already axis-aligned glyph box.
            for segment in path.segments() {
                let rect = (affine * segment).bounding_box();
                let rect = Rect::try_from_corners(rect.x0, rect.y0, rect.x1, rect.y1).ok_or(())?;
                bounds = Some(bounds.map_or(rect, |old| old.union(rect)));
            }
            self.linear_bounds.set(Some(LinearBounds { key, bounds }));
            bounds
        };
        match bounds {
            Some(rect) => Ok(Some(
                Rect::try_from_corners(
                    rect.x0 + matrix.e,
                    rect.y0 + matrix.f,
                    rect.x1 + matrix.e,
                    rect.y1 + matrix.f,
                )
                .ok_or(())?,
            )),
            None => Ok(None),
        }
    }
}

pub(super) struct OutlineFont<'a> {
    font: Font<'a>,
    glyphs: RefCell<HashMap<u32, Option<GlyphGeometry>>>,
}

impl<'a> OutlineFont<'a> {
    fn new(font: Font<'a>) -> Self {
        Self {
            font,
            glyphs: RefCell::new(HashMap::new()),
        }
    }

    fn direction(&self) -> Direction {
        if self.font.is_horizontal() {
            Direction::Horizontal
        } else {
            Direction::Vertical
        }
    }

    fn glyph(&self, code: u32) -> Option<GlyphGeometry> {
        let id = self.font.map_code(code);
        let (outline, unicode) = match self.font.glyph(id, code) {
            FontGlyph::Outline(glyph) => {
                let unicode = glyph.as_unicode();
                (Some(glyph), unicode)
            }
            FontGlyph::Type3(glyph) => (None, glyph.as_unicode()),
        };
        let advance = self.font.code_advance(code);
        let origin = self.font.origin_displacement(code);
        let stretch = self.font.glyph_stretch(id, code);
        if ![advance.x, advance.y, origin.x, origin.y, stretch]
            .into_iter()
            .all(f64::is_finite)
        {
            return None;
        }
        Some(GlyphGeometry {
            unicode,
            outline,
            path: OnceCell::new(),
            linear_bounds: Cell::new(None),
            advance,
            origin,
            stretch,
        })
    }

    /// The entire run must use the same encoding and direction as the current
    /// COS interpretation. A disagreement falls back to metric diagnostics
    /// rather than mixing incompatible character boundaries or advances.
    pub(super) fn measure(
        &self,
        metrics: &FontInfo,
        strings: &[Vec<u8>],
        adjustments: &[f64],
        text: &TextState,
        page_transform: Matrix,
        need_bounds: bool,
    ) -> Option<TextRun> {
        let direction = self.direction();
        if metrics.direction()? != direction || !page_transform.is_finite() {
            return None;
        }
        let mut run = TextRun::default();
        let mut glyphs = self.glyphs.borrow_mut();
        for (index, bytes) in strings.iter().enumerate() {
            let mut offset = 0;
            while offset < bytes.len() {
                let (code, len) = self.font.read_code(bytes, offset);
                if metrics.renderer_code(&bytes[offset..])? != (code, len) {
                    return None;
                }
                let glyph = glyphs
                    .entry(code)
                    .or_insert_with(|| self.glyph(code))
                    .as_ref()?;
                append_glyph(
                    &mut run,
                    glyph,
                    (code, len),
                    text,
                    page_transform,
                    direction,
                    need_bounds,
                )?;
                if glyph.unicode.is_none() {
                    metrics.decode_mapped(&bytes[offset..], &mut run.decoded);
                }
                offset += len;
            }
            if let Some(&adjustment) = adjustments.get(index) {
                run.adjust(adjustment);
            }
            if !run.complete {
                return None;
            }
        }
        Some(run)
    }
}

fn append_glyph(
    run: &mut TextRun,
    glyph: &GlyphGeometry,
    (code, len): (u32, usize),
    text: &TextState,
    mut page_transform: Matrix,
    direction: Direction,
    need_bounds: bool,
) -> Option<()> {
    let scale = text.font_size / 1000.0;
    if need_bounds {
        let (x, y) = direction.displacement(run.advance);
        page_transform.translate(x, y);
        page_transform.translate(0.0, text.rise);
        page_transform.scale(scale * text.horizontal_scale / 100.0, scale);
        page_transform.translate(glyph.origin.x, glyph.origin.y);
        page_transform.scale(glyph.stretch, 1.0);
        if let Some(bounds) = glyph.transformed_bounds(page_transform).ok()? {
            run.bounds = Some(run.bounds.map_or(bounds, |old| old.union(bounds)));
        }
    }
    match &glyph.unicode {
        Some(BfString::Char(ch)) => run.decoded.push(*ch),
        Some(BfString::String(string)) => run.decoded.push_str(string),
        None => {}
    }
    let word_spacing = if len == 1 && code == 32 {
        text.word_spacing
    } else {
        0.0
    };
    let width = match direction {
        Direction::Horizontal => glyph.advance.x,
        Direction::Vertical => glyph.advance.y,
    };
    let advance =
        width.mul_add(scale, text.char_spacing + word_spacing) * direction.advance_scale(text);
    run.adjust(advance);
    run.complete.then_some(())
}

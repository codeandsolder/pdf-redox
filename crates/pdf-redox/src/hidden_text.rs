use crate::config::HiddenTextPolicy;
use crate::content::{
    PageRewriteResult, effective_page_resources, page_box_numbers, page_content,
    replace_page_content, verified_page_content,
};
use crate::content_stream::{ContentEdit, apply_content_edits};
use crate::ext_gstate::{ExtGStateSemantics, PaintAlpha, StrokeGeometry, ext_gstate_semantics};
use crate::geometry::{Matrix, Rect, Rectangle};
use crate::report::{
    HiddenTextAction, HiddenTextBoundsKind, HiddenTextCategory, HiddenTextFinding,
    HiddenTextMechanism, PageRect,
};
use crate::{EditDocument, ObjectHandle as CowObjectHandle, OwnedDictionary, OwnedObject, Result};
use hayro_syntax::object::{MaybeRef as HayroMaybeRef, Object as HayroObject};
use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet, HashMap};

mod font;
mod outline;
use font::{Direction, FontInfo, FontPaint, TextRun, build_fonts};
pub use outline::FontSources;
use outline::OutlineFonts;

const COVERAGE_THRESHOLD: f64 = 0.97;

type ObjectKey = (u32, i32);

const fn content_object_key(reference: ObjectRef) -> ObjectKey {
    (reference.number, reference.generation)
}

const fn cow_object_key(handle: CowObjectHandle) -> Option<ObjectKey> {
    match handle {
        CowObjectHandle::Existing(id) => Some((id.number(), id.generation())),
        CowObjectHandle::New(_) => None,
    }
}

const fn rect_to_public(rect: Rect) -> PageRect {
    PageRect {
        x0: rect.x0,
        y0: rect.y0,
        x1: rect.x1,
        y1: rect.y1,
    }
}

#[derive(Debug, Clone, Copy)]
enum PaintKind {
    FillRect { dark: bool },
    Image,
}

#[derive(Debug, Clone, Copy)]
struct PaintEvent {
    order: usize,
    bounds: Rect,
    kind: PaintKind,
}

#[derive(Debug, Clone, Copy)]
struct ImagePaintCandidate {
    order: usize,
    bounds: Rect,
    handle: CowObjectHandle,
}

#[derive(Debug, Clone, Copy)]
enum Color {
    Gray(f64),
    Rgb(f64, f64, f64),
    Cmyk(f64, f64, f64, f64),
    Unknown,
}

impl Color {
    fn is_dark(self) -> bool {
        let luminance = match self {
            Self::Gray(gray) => gray,
            Self::Rgb(red, green, blue) => {
                0.0722_f64.mul_add(blue, 0.7152_f64.mul_add(green, 0.2126 * red))
            }
            Self::Cmyk(cyan, magenta, yellow, key) => {
                let red = 1.0 - cyan.mul_add(1.0 - key, key);
                let green = 1.0 - magenta.mul_add(1.0 - key, key);
                let blue = 1.0 - yellow.mul_add(1.0 - key, key);
                0.0722_f64.mul_add(blue, 0.7152_f64.mul_add(green, 0.2126 * red))
            }
            Self::Unknown => return false,
        };
        luminance <= 0.18
    }
}

#[derive(Debug, Clone)]
struct Resources {
    fonts: BTreeMap<Vec<u8>, FontInfo>,
    ext_gstates: BTreeMap<Vec<u8>, ExtGStateSemantics>,
    images: BTreeMap<Vec<u8>, CowObjectHandle>,
    properties: BTreeMap<Vec<u8>, Option<ObjectKey>>,
}

#[derive(Debug, Clone, Copy)]
struct GraphicsState {
    ctm: Matrix,
    fill_alpha: PaintAlpha,
    stroke_alpha: PaintAlpha,
    stroke: StrokeGeometry,
    fill_color: Color,
    compositing: CompositingProof,
    clip: Option<Rect>,
    clip_exact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaintEffects {
    Known,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct CompositingProof {
    normal_blend: bool,
    no_soft_mask: bool,
    fill_overprint_disabled: bool,
    effects: PaintEffects,
}

impl Default for CompositingProof {
    fn default() -> Self {
        Self {
            normal_blend: true,
            no_soft_mask: true,
            fill_overprint_disabled: true,
            effects: PaintEffects::Known,
        }
    }
}

impl CompositingProof {
    fn apply(&mut self, patch: ExtGStateSemantics) {
        if let Some(value) = patch.normal_blend {
            self.normal_blend = value;
        }
        if let Some(value) = patch.no_soft_mask {
            self.no_soft_mask = value;
        }
        if let Some(value) = patch
            .fill_overprint_disabled
            .or(patch.stroke_overprint_disabled)
        {
            self.fill_overprint_disabled = value;
        }
        if !patch.stencil_raster_supported {
            self.effects = PaintEffects::Unknown;
        }
    }

    const fn invalidate(&mut self) {
        self.normal_blend = false;
        self.no_soft_mask = false;
        self.fill_overprint_disabled = false;
        self.effects = PaintEffects::Unknown;
    }

    const fn effects_known(self) -> bool {
        matches!(self.effects, PaintEffects::Known)
    }

    const fn opaque(self) -> bool {
        self.normal_blend
            && self.no_soft_mask
            && self.fill_overprint_disabled
            && self.effects_known()
    }
}

impl GraphicsState {
    fn apply_ext_gstate(&mut self, patch: ExtGStateSemantics) {
        if let Some(value) = patch.fill_alpha {
            self.fill_alpha = value;
        }
        if let Some(value) = patch.stroke_alpha {
            self.stroke_alpha = value;
        }
        self.stroke.apply(patch.stroke);
        self.compositing.apply(patch);
    }

    const fn invalidate_ext_gstate(&mut self) {
        self.fill_alpha = PaintAlpha::Other;
        self.stroke_alpha = PaintAlpha::Other;
        self.stroke.invalidate();
        self.compositing.invalidate();
    }

    const fn zero_text_alpha(self, mode: i64) -> bool {
        match mode {
            0 | 4 => matches!(self.fill_alpha, PaintAlpha::Zero),
            1 | 5 => matches!(self.stroke_alpha, PaintAlpha::Zero),
            2 | 6 => {
                matches!(self.fill_alpha, PaintAlpha::Zero)
                    && matches!(self.stroke_alpha, PaintAlpha::Zero)
            }
            _ => false,
        }
    }
}

fn axis_aligned(ctm: Matrix) -> bool {
    ctm.is_finite() && ((ctm.b == 0.0 && ctm.c == 0.0) || (ctm.a == 0.0 && ctm.d == 0.0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PositionEvidence {
    Renderer,
    Estimated,
    Unknown,
}

impl PositionEvidence {
    const fn known(self) -> bool {
        !matches!(self, Self::Unknown)
    }

    const fn mark_estimated(&mut self) {
        if self.known() {
            *self = Self::Estimated;
        }
    }
}

#[derive(Debug, Clone)]
struct TextState {
    font: Vec<u8>,
    font_size: f64,
    char_spacing: f64,
    word_spacing: f64,
    horizontal_scale: f64,
    leading: f64,
    render_mode: i64,
    rise: f64,
    matrix: Matrix,
    line_matrix: Matrix,
    position: PositionEvidence,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            font: Vec::new(),
            font_size: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scale: 100.0,
            leading: 0.0,
            render_mode: 0,
            rise: 0.0,
            matrix: Matrix::default(),
            line_matrix: Matrix::default(),
            position: PositionEvidence::Renderer,
        }
    }
}

#[derive(Debug, Clone)]
struct MarkedState {
    optional_content: bool,
    optional_hidden: bool,
    actual_text: Option<String>,
    artifact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ObjectRef {
    number: u32,
    generation: i32,
}

#[derive(Debug, Clone)]
enum OperandObject {
    Null,
    Integer(i64),
    Real(f64),
    Name(Vec<u8>),
    String(Vec<u8>),
    Array(Vec<Self>),
    Dictionary(BTreeMap<Vec<u8>, Self>),
    Reference(ObjectRef),
}

impl OperandObject {
    const fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    fn number(&self) -> Option<f64> {
        match self {
            Self::Integer(value) => crate::source::exact_i64_to_f64(*value),
            Self::Real(value) => Some(*value),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&[u8]> {
        match self {
            Self::Name(value) => Some(value),
            _ => None,
        }
    }

    fn as_string(&self) -> Option<&[u8]> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(value) => Some(value),
            _ => None,
        }
    }

    const fn as_dictionary(&self) -> Option<&BTreeMap<Vec<u8>, Self>> {
        match self {
            Self::Dictionary(value) => Some(value),
            _ => None,
        }
    }

    const fn object_ref(&self) -> Option<ObjectRef> {
        match self {
            Self::Reference(value) => Some(*value),
            _ => None,
        }
    }

    fn get_key(&self, key: &[u8]) -> Option<&Self> {
        let key = key.strip_prefix(b"/").unwrap_or(key);
        self.as_dictionary()?.get(key)
    }
}

fn operand_from_maybe_ref(value: HayroMaybeRef<HayroObject<'_>>) -> OperandObject {
    match value {
        HayroMaybeRef::Ref(reference) => OperandObject::Reference(ObjectRef {
            number: reference.obj_number,
            generation: reference.gen_number,
        }),
        HayroMaybeRef::NotRef(value) => operand_from_source(&value),
    }
}

fn operand_from_source(object: &HayroObject<'_>) -> OperandObject {
    match object {
        HayroObject::Null(_) | HayroObject::Boolean(_) | HayroObject::Stream(_) => {
            OperandObject::Null
        }
        HayroObject::Number(number) => number.as_integer().map_or_else(
            || OperandObject::Real(number.as_f64()),
            OperandObject::Integer,
        ),
        HayroObject::String(value) => OperandObject::String(value.as_bytes().to_vec()),
        HayroObject::Name(value) => OperandObject::Name(value.as_ref().to_vec()),
        HayroObject::Array(value) => {
            OperandObject::Array(value.raw_iter().map(operand_from_maybe_ref).collect())
        }
        HayroObject::Dict(value) => OperandObject::Dictionary(
            value
                .entries()
                .map(|(key, value)| (key.as_ref().to_vec(), operand_from_maybe_ref(value)))
                .collect(),
        ),
    }
}

fn read_instruction_operands(
    instruction: &hayro_syntax::content::Instruction<'_, '_>,
    operands: &mut Vec<OperandSpan>,
) {
    operands.clear();
    operands.extend(instruction.operands().map(|object| OperandSpan {
        object: operand_from_source(object),
    }));
}

#[derive(Debug, Clone)]
struct OperandSpan {
    object: OperandObject,
}

#[derive(Debug, Clone, Copy)]
struct DiagonalTextPaint {
    object_start: usize,
    strong: bool,
    repeat_eligible: bool,
}

#[derive(Debug, Clone)]
struct TextEvent {
    id: String,
    page_number: usize,
    operator_index: usize,
    order: usize,
    span_start: usize,
    raw: Vec<u8>,
    text: String,
    bounds: Option<Rect>,
    bounds_kind: Option<HiddenTextBoundsKind>,
    visibility_bounds: Option<Rect>,
    initial_mechanism: Option<HiddenTextMechanism>,
    ordinary_show: bool,
    automatic_removal_allowed: bool,
    diagonal: Option<DiagonalTextPaint>,
    actual_text: Option<String>,
    artifact: bool,
}

impl TextEvent {
    fn covered_by(&self, cover: Rect) -> bool {
        self.visibility_bounds.is_some_and(|bounds| {
            if self.bounds_kind == Some(HiddenTextBoundsKind::StrokeEnvelope) {
                // Coverage fractions of a conservative envelope are not
                // fractions of ink. Require full containment of the envelope.
                cover.contains(bounds, 0.0)
            } else {
                cover.coverage_of(bounds) >= COVERAGE_THRESHOLD
            }
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum PathState {
    #[default]
    Empty,
    Rect(Rect),
    Complex,
}

impl PathState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    const fn set_rect(&mut self, rect: Rect) {
        *self = match self {
            Self::Empty => Self::Rect(rect),
            Self::Rect(_) | Self::Complex => Self::Complex,
        };
    }

    const fn mark_complex(&mut self) {
        *self = Self::Complex;
    }
}

/// Text clipping paths are accumulated through the text object and applied
/// together at ET. An unknown contribution must not shrink the outer clip.
#[derive(Debug, Clone, Copy, Default)]
enum TextClip {
    #[default]
    Empty,
    Bounds {
        page: Rect,
        user: Rect,
    },
    // A recovered state transition can make a later clip uncertain, but
    // must not itself act like a clipping paint.
    UnreliableEmpty,
    Unknown,
}

impl TextClip {
    const fn include(&mut self, contribution: Self) {
        if matches!(contribution, Self::Empty) {
            return;
        }
        *self = match (*self, contribution) {
            (Self::Empty, next) => next,
            (Self::UnreliableEmpty, Self::UnreliableEmpty) => Self::UnreliableEmpty,
            (
                Self::Bounds { page, user },
                Self::Bounds {
                    page: next_page,
                    user: next_user,
                },
            ) => Self::Bounds {
                page: page.union(next_page),
                user: user.union(next_user),
            },
            _ => Self::Unknown,
        };
    }

    const fn invalidate_geometry(&mut self) {
        self.include(Self::UnreliableEmpty);
    }

    fn apply(self, graphics: &mut GraphicsState) {
        match self {
            Self::Empty | Self::UnreliableEmpty => {}
            Self::Unknown => graphics.clip_exact = false,
            Self::Bounds { page, user } => {
                graphics.clip_exact = false;
                // Enclose both the path at the show transform and the
                // renderer's user-space accumulation transformed at ET.
                // Normally these coincide; cm inside BT can separate them.
                if let Some(end_bounds) = user.transformed_bounds(graphics.ctm) {
                    let outer = page.union(end_bounds);
                    if outer.area().is_finite() && outer.area() > 0.0 {
                        graphics.clip = graphics.clip.and_then(|clip| clip.intersection(outer));
                    }
                }
            }
        }
    }
}

struct SavedGraphics {
    graphics: GraphicsState,
    text: TextState,
    text_object: Option<usize>,
}

struct PageScanner<'a> {
    page_number: usize,
    crop: Rect,
    resources: Resources,
    outline_fonts: Option<OutlineFonts<'a>>,
    hidden_ocgs: &'a BTreeSet<ObjectKey>,
    base_ocg_off: bool,
    on_ocgs: &'a BTreeSet<ObjectKey>,
    graphics: GraphicsState,
    graphics_stack: Vec<SavedGraphics>,
    text: TextState,
    marked: Vec<MarkedState>,
    operands: Vec<OperandSpan>,
    operator_index: usize,
    path: PathState,
    pending_clip: bool,
    text_events: Vec<TextEvent>,
    paints: Vec<PaintEvent>,
    page_image_bounds: Vec<Rect>,
    image_candidates: Vec<ImagePaintCandidate>,
    automatic_removal_allowed: bool,
    purpose: ScanPurpose,
    text_object_start: Option<usize>,
    text_clip: TextClip,
}

impl<'a> PageScanner<'a> {
    fn new(
        page_number: usize,
        crop: Rect,
        resources: Resources,
        hidden_ocgs: &'a BTreeSet<ObjectKey>,
        base_ocg_off: bool,
        on_ocgs: &'a BTreeSet<ObjectKey>,
    ) -> Self {
        Self {
            page_number,
            crop,
            resources,
            outline_fonts: None,
            hidden_ocgs,
            base_ocg_off,
            on_ocgs,
            graphics: GraphicsState {
                ctm: Matrix::default(),
                fill_alpha: PaintAlpha::Opaque,
                stroke_alpha: PaintAlpha::Opaque,
                stroke: StrokeGeometry::default(),
                fill_color: Color::Gray(0.0),
                compositing: CompositingProof::default(),
                clip: Some(crop),
                clip_exact: true,
            },
            graphics_stack: Vec::new(),
            text: TextState::default(),
            marked: Vec::new(),
            operands: Vec::new(),
            operator_index: 0,
            path: PathState::default(),
            pending_clip: false,
            text_events: Vec::new(),
            paints: Vec::new(),
            page_image_bounds: Vec::new(),
            image_candidates: Vec::new(),
            automatic_removal_allowed: true,
            purpose: ScanPurpose::Diagnostic,
            text_object_start: None,
            text_clip: TextClip::Empty,
        }
    }

    fn numbers(&self) -> Option<SmallVec<[f64; 6]>> {
        let mut values = SmallVec::new();
        for operand in &self.operands {
            values.push(operand.object.number()?);
        }
        Some(values)
    }

    fn name_at(&self, index: usize) -> Option<&[u8]> {
        self.operands.get(index)?.object.as_name()
    }

    fn marked_actual_text(&self) -> Option<String> {
        self.marked
            .iter()
            .rev()
            .find_map(|state| state.actual_text.clone())
    }

    fn marked_artifact(&self) -> bool {
        self.marked.iter().any(|state| state.artifact)
    }

    fn optional_hidden(&self) -> bool {
        self.marked.iter().any(|state| state.optional_hidden)
    }

    fn font(&self) -> Option<&FontInfo> {
        self.resources.fonts.get(&self.text.font)
    }

    fn combined_text_matrix(&self) -> Matrix {
        let mut combined = self.graphics.ctm;
        combined.concat(self.text.matrix);
        combined
    }

    fn text_bounds(&self, run: &TextRun) -> Option<Rect> {
        if !self.text.position.known() || !run.complete {
            return None;
        }
        let rect = run
            .bounds?
            .transformed_bounds(self.combined_text_matrix())?;
        (rect.area().is_finite() && rect.area() > 1e-12).then_some(rect)
    }

    fn text_direction(&self) -> Option<Direction> {
        self.font()?.direction()
    }

    fn advance_text(&mut self, direction: Option<Direction>, advance: f64) {
        if let Some(direction) = direction.filter(|_| advance.is_finite()) {
            let (x, y) = direction.displacement(advance);
            self.text.matrix.translate(x, y);
        } else if advance != 0.0 {
            self.text.position = PositionEvidence::Unknown;
        }
    }

    fn diagonal_paint(&self, ordinary_show: bool) -> Option<DiagonalTextPaint> {
        if !matches!(self.purpose, ScanPurpose::Diagonal) {
            return None;
        }
        let object_start = self.text_object_start?;
        let mut paint = DiagonalTextPaint {
            object_start,
            strong: false,
            repeat_eligible: false,
        };
        if !ordinary_show
            || self.text.render_mode == 3
            || self.optional_hidden()
            || self.marked.iter().any(|state| state.actual_text.is_some())
        {
            return Some(paint);
        }
        let combined = self.combined_text_matrix();
        let size = self.text.font_size.abs();
        let effective_size = size * combined.c.hypot(combined.d);
        let (x, y) = match self.text_direction() {
            Some(Direction::Horizontal) => {
                let scale = self.text.horizontal_scale / 100.0;
                (combined.a * scale, combined.b * scale)
            }
            Some(Direction::Vertical) => (combined.c, combined.d),
            None => return Some(paint),
        };
        if !effective_size.is_finite() || !x.is_finite() || !y.is_finite() || x.hypot(y) <= 1.0e-12
        {
            return Some(paint);
        }
        let angle = y.atan2(x).to_degrees().rem_euclid(180.0);
        let horizontal_distance = angle.min(180.0 - angle);
        let axis_distance = horizontal_distance.min((90.0 - horizontal_distance).abs());
        let diagonal = axis_distance + LARGE_DIAGONAL_TEXT_ANGLE_EPSILON_DEGREES
            >= LARGE_DIAGONAL_TEXT_MIN_AXIS_ANGLE_DEGREES;
        paint.strong = diagonal
            && effective_size + LARGE_DIAGONAL_TEXT_SIZE_EPSILON_PT
                >= LARGE_DIAGONAL_TEXT_STRONG_MIN_EFFECTIVE_SIZE_PT;
        paint.repeat_eligible = diagonal
            && effective_size + LARGE_DIAGONAL_TEXT_SIZE_EPSILON_PT
                >= LARGE_DIAGONAL_TEXT_REPEAT_MIN_EFFECTIVE_SIZE_PT;
        Some(paint)
    }

    fn measure_text(
        &self,
        font: &FontInfo,
        strings: &[Vec<u8>],
        adjustments: &[f64],
        transform: Matrix,
        need_bounds: bool,
    ) -> (TextRun, bool) {
        if let Some(run) = self.outline_fonts.as_ref().and_then(|fonts| {
            fonts.measure(
                font,
                strings,
                adjustments,
                &self.text,
                transform,
                need_bounds,
            )
        }) {
            return (run, true);
        }
        let mut run = TextRun::default();
        for (index, bytes) in strings.iter().enumerate() {
            font.measure(bytes, &self.text, &mut run);
            if let Some(&adjustment) = adjustments.get(index) {
                run.adjust(adjustment);
            }
        }
        (run, false)
    }

    const fn active_text_stroke(&self) -> bool {
        matches!(self.text.render_mode, 1 | 2 | 5 | 6)
            && !matches!(self.graphics.stroke_alpha, PaintAlpha::Zero)
    }

    fn paint_geometry(
        &self,
        bounds: Option<Rect>,
        kind: Option<HiddenTextBoundsKind>,
    ) -> (Option<Rect>, Option<HiddenTextBoundsKind>, Option<Rect>) {
        if self.active_text_stroke() {
            if kind == Some(HiddenTextBoundsKind::GlyphOutline)
                && let Some(bounds) = bounds
                && let Some(envelope) = self.graphics.stroke.envelope(bounds, self.graphics.ctm)
                && envelope.area().is_finite()
                && envelope.area() > 0.0
            {
                return (
                    Some(envelope),
                    Some(HiddenTextBoundsKind::StrokeEnvelope),
                    Some(envelope),
                );
            }
            return (bounds, kind, None);
        }
        let visible = bounds.filter(|bounds| bounds.area().is_finite() && bounds.area() > 0.0);
        (visible, kind.filter(|_| visible.is_some()), visible)
    }

    fn text_clip_contribution(
        &self,
        font: &FontInfo,
        strings: &[Vec<u8>],
        adjustments: &[f64],
        page_run: &TextRun,
        from_renderer: bool,
    ) -> TextClip {
        if font.paint == FontPaint::Type3
            || !matches!(self.text.render_mode, 4..=7)
            || strings.iter().all(Vec::is_empty)
            || self.optional_hidden()
        {
            return TextClip::Empty;
        }
        if self.text_object_start.is_none()
            || self.marked.iter().any(|state| state.optional_content)
            || self.text.position != PositionEvidence::Renderer
            || !from_renderer
        {
            return TextClip::Unknown;
        }
        let Some(page) = page_run.bounds else {
            // Empty glyph outlines, such as a space, add no path.
            return TextClip::Empty;
        };
        if self.graphics.ctm == Matrix::default() {
            return TextClip::Bounds { page, user: page };
        }
        let Some(user) = self
            .outline_fonts
            .as_ref()
            .and_then(|fonts| {
                fonts.measure(
                    font,
                    strings,
                    adjustments,
                    &self.text,
                    self.text.matrix,
                    true,
                )
            })
            .and_then(|run| run.bounds)
        else {
            return TextClip::Unknown;
        };
        TextClip::Bounds { page, user }
    }

    fn finish_text_object(&mut self) {
        std::mem::take(&mut self.text_clip).apply(&mut self.graphics);
        self.text_object_start = None;
    }

    fn text_mechanism(
        &self,
        transform: Matrix,
        visibility_bounds: Option<Rect>,
        font_paint: FontPaint,
    ) -> Option<HiddenTextMechanism> {
        let degenerate = transform.is_finite()
            && (transform
                .a
                .mul_add(transform.d, -(transform.b * transform.c))
                == 0.0
                || self.text.font_size == 0.0
                || self.text.horizontal_scale == 0.0);
        if self.text.render_mode == 3 {
            Some(HiddenTextMechanism::RenderingModeInvisible)
        } else if self.text.render_mode == 7 && font_paint != FontPaint::Type3 {
            Some(HiddenTextMechanism::ClipOnlyRenderingMode)
        } else if font_paint != FontPaint::Type3
            && self.graphics.zero_text_alpha(self.text.render_mode)
        {
            Some(HiddenTextMechanism::ZeroOpacity)
        } else if self.optional_hidden() {
            Some(HiddenTextMechanism::OptionalContentHidden)
        } else if degenerate && !self.active_text_stroke() && font_paint == FontPaint::Outline {
            Some(HiddenTextMechanism::DegenerateTransform)
        } else if visibility_bounds.is_some_and(|rect| self.crop.intersection(rect).is_none()) {
            Some(HiddenTextMechanism::OutsideCropBox)
        } else if visibility_bounds.is_some_and(|rect| {
            self.graphics
                .clip
                .and_then(|clip| clip.intersection(rect))
                .is_none()
        }) {
            Some(HiddenTextMechanism::ClippedOut)
        } else {
            None
        }
    }

    fn show_text(&mut self, strings: &[Vec<u8>], tj_adjustments: &[f64], span_start: usize) {
        let fallback_font = FontInfo::default();
        let font = self.font().unwrap_or(&fallback_font);
        let direction = font.direction();
        let raw: Vec<u8> = strings.iter().flatten().copied().collect();
        let has_codes = !raw.is_empty();
        let need_bounds = matches!(self.purpose, ScanPurpose::Diagnostic)
            || self.graphics.zero_text_alpha(self.text.render_mode)
            || matches!(self.text.render_mode, 4..=7);
        let transform = self.combined_text_matrix();
        let (run, from_renderer) =
            self.measure_text(font, strings, tj_adjustments, transform, need_bounds);
        let clip = self.text_clip_contribution(font, strings, tj_adjustments, &run, from_renderer);
        let ordinary_show =
            font.paint == FontPaint::Outline && matches!(self.text.render_mode, 0..=3);
        let automatic_removal_allowed = self.automatic_removal_allowed
            && self.graphics.compositing.effects_known()
            && self.text.position.known()
            && run.complete
            && font.metrics_known()
            && !self.marked.iter().any(|state| state.optional_content);
        let bounds = if font.paint == FontPaint::Type3 {
            None
        } else if from_renderer {
            run.bounds
                .filter(|bounds| self.text.position.known() && bounds.area().is_finite())
        } else if need_bounds {
            self.text_bounds(&run)
        } else {
            None
        };
        let bounds_kind = bounds.map(|_| {
            if from_renderer && self.text.position == PositionEvidence::Renderer {
                HiddenTextBoundsKind::GlyphOutline
            } else {
                HiddenTextBoundsKind::MetricEstimate
            }
        });
        let (bounds, bounds_kind, visibility_bounds) = self.paint_geometry(bounds, bounds_kind);
        let initial_mechanism = self.text_mechanism(transform, visibility_bounds, font.paint);

        let id = format!("p{}-o{}", self.page_number, self.operator_index);
        self.text_events.push(TextEvent {
            id,
            page_number: self.page_number,
            operator_index: self.operator_index,
            order: self.operator_index,
            span_start,
            raw,
            text: run.decoded,
            bounds,
            bounds_kind,
            visibility_bounds,
            initial_mechanism,
            ordinary_show,
            automatic_removal_allowed,
            diagonal: self.diagonal_paint(ordinary_show && run.complete),
            actual_text: self.marked_actual_text(),
            artifact: self.marked_artifact(),
        });

        if !from_renderer && has_codes {
            self.text.position.mark_estimated();
        }
        if run.complete {
            self.advance_text(direction, run.advance);
        } else {
            self.text.position = PositionEvidence::Unknown;
        }
        self.text_clip.include(clip);
        if self.text_object_start.is_none() {
            self.finish_text_object();
        }
    }

    fn show_single(&mut self, bytes: Vec<u8>, span_start: usize) {
        self.show_text(&[bytes], &[], span_start);
    }

    fn show_tj_array(&mut self, array: &[OperandObject], span_start: usize) {
        let mut strings = Vec::new();
        let mut adjustments = Vec::new();
        let direction = self.text_direction();
        let scale = direction.map_or(1.0, |direction| direction.advance_scale(&self.text));
        let mut pending_adjustment = 0.0;
        for item in array {
            if let Some(bytes) = item.as_string() {
                if strings.is_empty() {
                    self.advance_text(direction, pending_adjustment);
                } else {
                    adjustments.push(pending_adjustment);
                }
                pending_adjustment = 0.0;
                strings.push(bytes.to_vec());
            } else if let Some(value) = item.number() {
                pending_adjustment =
                    ((-value / 1000.0) * self.text.font_size).mul_add(scale, pending_adjustment);
            }
        }
        if strings.is_empty() {
            self.advance_text(direction, pending_adjustment);
        } else {
            adjustments.push(pending_adjustment);
            self.show_text(&strings, &adjustments, span_start);
        }
    }

    fn new_line(&mut self) {
        self.text.line_matrix.translate(0.0, -self.text.leading);
        self.text.matrix = self.text.line_matrix;
        self.text.position = PositionEvidence::Renderer;
    }

    fn property_hidden(&self, name: &[u8]) -> bool {
        self.resources
            .properties
            .get(name)
            .is_some_and(|object_ref| {
                object_ref.is_some_and(|object_ref| {
                    if self.base_ocg_off {
                        !self.on_ocgs.contains(&object_ref)
                    } else {
                        self.hidden_ocgs.contains(&object_ref)
                    }
                })
            })
    }

    fn begin_marked_content(&mut self, with_properties: bool) {
        let tag = self.name_at(0).unwrap_or_default();
        let artifact = tag == b"Artifact";
        let mut optional_hidden = false;
        let mut actual_text = None;
        if with_properties && let Some(properties) = self.operands.get(1).map(|o| &o.object) {
            if let Some(name) = properties.as_name() {
                if tag == b"OC" {
                    optional_hidden = self.property_hidden(name);
                }
            } else if properties.as_dictionary().is_some() {
                if tag == b"OC"
                    && let Some(object_ref) = properties.object_ref()
                {
                    optional_hidden = if self.base_ocg_off {
                        !self.on_ocgs.contains(&content_object_key(object_ref))
                    } else {
                        self.hidden_ocgs.contains(&content_object_key(object_ref))
                    };
                }
                if let Some(value) = properties.get_key(b"/ActualText")
                    && let Some(bytes) = value.as_string()
                {
                    actual_text = Some(decode_pdf_text_string(bytes));
                }
            }
        }
        self.marked.push(MarkedState {
            optional_content: tag == b"OC",
            optional_hidden,
            actual_text,
            artifact,
        });
    }

    fn opaque_cover_bounds(&self, bounds: Rect) -> Option<Rect> {
        if !self.graphics.fill_alpha.is_opaque()
            || !self.graphics.compositing.opaque()
            || !self.graphics.clip_exact
            || self.marked.iter().any(|state| state.optional_content)
        {
            return None;
        }
        self.graphics.clip?.intersection(bounds)
    }

    fn finish_path(&mut self, fill: bool) {
        if self.pending_clip {
            match self.path {
                PathState::Rect(rect) => {
                    self.graphics.clip =
                        self.graphics.clip.and_then(|clip| clip.intersection(rect));
                }
                PathState::Empty => self.graphics.clip = None,
                PathState::Complex => self.graphics.clip_exact = false,
            }
            self.pending_clip = false;
        }
        if fill
            && !matches!(self.graphics.fill_color, Color::Unknown)
            && let PathState::Rect(bounds) = self.path
            && let Some(bounds) = self.opaque_cover_bounds(bounds)
        {
            self.paints.push(PaintEvent {
                order: self.operator_index,
                bounds,
                kind: PaintKind::FillRect {
                    dark: self.graphics.fill_color.is_dark(),
                },
            });
        }
        self.path.reset();
    }

    fn draw_image(&mut self) {
        let Some(handle) = self
            .name_at(0)
            .and_then(|name| self.resources.images.get(name))
            .copied()
        else {
            return;
        };
        let Some(bounds) = Rect::from_ctm(self.graphics.ctm) else {
            return;
        };
        // Image presence is not an opacity claim. Preserve possible OCR
        // layers even when a page image is masked or cannot be decoded.
        if let Some(bounds) = self.crop.intersection(bounds)
            && self.crop.area() > 0.0
            && bounds.area() / self.crop.area() >= 0.45
        {
            self.page_image_bounds.push(bounds);
        }
        if axis_aligned(self.graphics.ctm)
            && let Some(bounds) = self.opaque_cover_bounds(bounds)
        {
            self.image_candidates.push(ImagePaintCandidate {
                order: self.operator_index,
                bounds,
                handle,
            });
        }
    }

    fn verify_image_paints(&mut self, document: &EditDocument) -> Result<()> {
        let mut opacity = HashMap::new();
        // Decode only actual candidates for a previously painted visible
        // text event. Physical zero-alpha pruning needs no image decode.
        for paint in self.image_candidates.drain(..) {
            let handle = paint.handle;
            let relevant = self.text_events.iter().any(|text| {
                text.initial_mechanism.is_none()
                    && paint.order > text.order
                    && text.covered_by(paint.bounds)
            });
            if !relevant {
                continue;
            }
            let opaque = match opacity.entry(handle) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                    crate::raster_layout::verified_opaque_image(document, handle)?,
                ),
            };
            if opaque {
                self.paints.push(PaintEvent {
                    order: paint.order,
                    bounds: paint.bounds,
                    kind: PaintKind::Image,
                });
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "PDF text and graphics operator state transitions must remain ordered and co-located for auditability"
    )]
    fn apply_operator(&mut self, operator: &[u8], span_start: usize) {
        match operator {
            b"q" => {
                // Pending text clip outlines have not yet been applied at ET.
                // Do not infer exclusion if a renderer restores that pending
                // path differently from the accumulated clipping semantics.
                if self.text_object_start.is_some() {
                    self.text_clip.invalidate_geometry();
                }
                self.graphics_stack.push(SavedGraphics {
                    graphics: self.graphics,
                    text: self.text.clone(),
                    text_object: self.text_object_start,
                });
            }
            b"Q" => {
                if self.text_object_start.is_some() {
                    self.text_clip.invalidate_geometry();
                }
                if let Some(saved) = self.graphics_stack.pop() {
                    self.graphics = saved.graphics;
                    self.text = saved.text;
                    // ISO 32000-2:2020, 9.4.1 (approved erratum):
                    // within a text object, q/Q also save/restore Tm and Tlm.
                    // A frame crossing an open text object is malformed and
                    // cannot establish a subsequent exact glyph position.
                    if self.text_object_start != saved.text_object {
                        self.text.position = PositionEvidence::Unknown;
                    }
                } else {
                    self.text.position = PositionEvidence::Unknown;
                }
            }
            b"cm" => {
                if let Some(v) = self
                    .numbers()
                    .filter(|v| v.len() == 6 && v.iter().all(|v| v.is_finite()))
                {
                    self.graphics
                        .ctm
                        .concat(Matrix::new(v[0], v[1], v[2], v[3], v[4], v[5]));
                } else {
                    self.graphics.clip_exact = false;
                    if self.text_object_start.is_some() {
                        self.text_clip.invalidate_geometry();
                    }
                }
            }
            b"BT" => {
                if self.text_object_start.is_some() {
                    self.text_clip.invalidate_geometry();
                } else {
                    self.text_clip = TextClip::Empty;
                }
                self.text.matrix = Matrix::default();
                self.text.line_matrix = Matrix::default();
                self.text.position = PositionEvidence::Renderer;
                self.text_object_start = Some(span_start);
            }
            b"ET" => self.finish_text_object(),
            b"Tf" => {
                if self.operands.len() == 2
                    && let Some(font) = self.name_at(0)
                    && let Some(size) = self.operands[1]
                        .object
                        .number()
                        .filter(|size| size.is_finite())
                {
                    self.text.font = font.to_vec();
                    self.text.font_size = size;
                } else {
                    self.text.font.clear();
                }
            }
            b"Tc" => {
                self.text.char_spacing = self
                    .numbers()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(self.text.char_spacing);
            }
            b"Tw" => {
                self.text.word_spacing = self
                    .numbers()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(self.text.word_spacing);
            }
            b"Tz" => {
                self.text.horizontal_scale = self
                    .numbers()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(self.text.horizontal_scale);
            }
            b"TL" => {
                self.text.leading = self
                    .numbers()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(self.text.leading);
            }
            b"Tr" => {
                self.text.render_mode = self
                    .operands
                    .first()
                    .filter(|_| self.operands.len() == 1)
                    .and_then(|o| o.object.as_integer())
                    .filter(|mode| matches!(mode, 0..=7))
                    .unwrap_or(-1);
            }
            b"Ts" => {
                self.text.rise = self
                    .numbers()
                    .and_then(|v| v.first().copied())
                    .unwrap_or(self.text.rise);
            }
            b"Tm" => {
                if let Some(v) = self.numbers().filter(|v| v.len() >= 6) {
                    let matrix = Matrix::new(v[0], v[1], v[2], v[3], v[4], v[5]);
                    self.text.matrix = matrix;
                    self.text.line_matrix = matrix;
                    self.text.position = PositionEvidence::Renderer;
                }
            }
            b"Td" => {
                if let Some(v) = self.numbers().filter(|v| v.len() >= 2) {
                    self.text.line_matrix.translate(v[0], v[1]);
                    self.text.matrix = self.text.line_matrix;
                    self.text.position = PositionEvidence::Renderer;
                }
            }
            b"TD" => {
                if let Some(v) = self.numbers().filter(|v| v.len() >= 2) {
                    self.text.leading = -v[1];
                    self.text.line_matrix.translate(v[0], v[1]);
                    self.text.matrix = self.text.line_matrix;
                    self.text.position = PositionEvidence::Renderer;
                }
            }
            b"T*" => self.new_line(),
            b"Tj" => {
                if let Some(bytes) = self.operands.first().and_then(|o| o.object.as_string()) {
                    self.show_single(bytes.to_vec(), span_start);
                }
            }
            b"TJ" => {
                if let Some(array) = self.operands.first().and_then(|o| o.object.as_array()) {
                    let array = array.to_vec();
                    self.show_tj_array(&array, span_start);
                }
            }
            b"'" => {
                self.new_line();
                if let Some(bytes) = self.operands.first().and_then(|o| o.object.as_string()) {
                    self.show_single(bytes.to_vec(), span_start);
                }
            }
            b"\"" => {
                if self.operands.len() >= 3 {
                    if let Some(value) = self.operands[0].object.number() {
                        self.text.word_spacing = value;
                    }
                    if let Some(value) = self.operands[1].object.number() {
                        self.text.char_spacing = value;
                    }
                    self.new_line();
                    if let Some(bytes) = self.operands[2].object.as_string() {
                        self.show_single(bytes.to_vec(), span_start);
                    }
                }
            }
            b"g" => {
                if let Some(v) = self.numbers().and_then(|v| v.first().copied()) {
                    self.graphics.fill_color = Color::Gray(v);
                }
            }
            b"rg" => {
                if let Some(v) = self.numbers().filter(|v| v.len() >= 3) {
                    self.graphics.fill_color = Color::Rgb(v[0], v[1], v[2]);
                }
            }
            b"k" => {
                if let Some(v) = self.numbers().filter(|v| v.len() >= 4) {
                    self.graphics.fill_color = Color::Cmyk(v[0], v[1], v[2], v[3]);
                }
            }
            b"cs" | b"sc" | b"scn" => self.graphics.fill_color = Color::Unknown,
            b"w" | b"M" | b"J" | b"j" => {
                let value = self
                    .operands
                    .first()
                    .filter(|_| self.operands.len() == 1)
                    .and_then(|operand| operand.object.number());
                self.graphics.stroke.apply_operator(operator, value);
            }
            b"gs" => {
                if let Some(info) = self
                    .name_at(0)
                    .and_then(|name| self.resources.ext_gstates.get(name))
                    .copied()
                {
                    self.graphics.apply_ext_gstate(info);
                    if info.font_override {
                        self.text.font.clear();
                    }
                } else {
                    self.graphics.invalidate_ext_gstate();
                    self.text.font.clear();
                }
            }
            b"re" => {
                if let Some(v) = self.numbers().filter(|v| v.len() == 4)
                    && axis_aligned(self.graphics.ctm)
                {
                    let rect = Rectangle::new(v[0], v[1], v[0] + v[2], v[1] + v[3]);
                    if let Some(bounds) = self.graphics.ctm.transform_rectangle(rect) {
                        self.path.set_rect(bounds);
                    } else {
                        self.path.mark_complex();
                    }
                } else {
                    self.path.mark_complex();
                }
            }
            b"m" | b"l" | b"c" | b"v" | b"y" | b"h" => self.path.mark_complex(),
            b"W" | b"W*" => self.pending_clip = true,
            b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" => self.finish_path(true),
            b"S" | b"s" | b"n" => self.finish_path(false),
            b"Do" if !matches!(self.purpose, ScanPurpose::Diagonal) => self.draw_image(),
            b"BMC" => self.begin_marked_content(false),
            b"BDC" => self.begin_marked_content(true),
            b"EMC" => {
                self.marked.pop();
            }
            _ => {}
        }
    }

    fn finish(self) -> PageScan {
        let page_area = self.crop.area();
        let page_images = self.page_image_bounds;
        let explicit_invisible_count = self
            .text_events
            .iter()
            .filter(|text| {
                !text.raw.is_empty()
                    && matches!(
                        text.initial_mechanism,
                        Some(
                            HiddenTextMechanism::RenderingModeInvisible
                                | HiddenTextMechanism::ZeroOpacity
                        )
                    )
            })
            .count();

        let mut findings = Vec::new();
        for text in self.text_events {
            if text.raw.is_empty() && text.actual_text.is_none() {
                continue;
            }
            let mut mechanism = text.initial_mechanism;
            let mut covering_paint = None;
            if mechanism.is_none() && text.visibility_bounds.is_some() {
                covering_paint = self
                    .paints
                    .iter()
                    .filter(|paint| paint.order > text.order)
                    .filter(|paint| text.covered_by(paint.bounds))
                    .min_by_key(|paint| paint.order)
                    .copied();
                if let Some(paint) = covering_paint {
                    mechanism = Some(match paint.kind {
                        PaintKind::FillRect { .. } => HiddenTextMechanism::CoveredByOpaqueFill,
                        PaintKind::Image => HiddenTextMechanism::CoveredByImage,
                    });
                }
            }
            let Some(mechanism) = mechanism else {
                continue;
            };

            let has_page_image = text.bounds.is_some_and(|bounds| {
                page_images
                    .iter()
                    .any(|image| image.coverage_of(bounds) >= COVERAGE_THRESHOLD)
            }) || (text.bounds_kind
                != Some(HiddenTextBoundsKind::GlyphOutline)
                && !page_images.is_empty());
            let (category, suggested_action, confidence) = classify_hidden_text(
                &text,
                mechanism,
                covering_paint,
                has_page_image,
                explicit_invisible_count,
                page_area,
            );
            let display_text = text
                .actual_text
                .clone()
                .unwrap_or_else(|| text.text.clone());
            findings.push(InternalFinding {
                public: HiddenTextFinding {
                    id: text.id,
                    page_number: text.page_number,
                    operator_index: text.operator_index,
                    mechanism,
                    category,
                    suggested_action,
                    text: display_text,
                    raw_hex: hex(&text.raw),
                    bounds: text.bounds.map(rect_to_public),
                    bounds_kind: text.bounds_kind,
                    confidence,
                    artifact: text.artifact,
                },
                span_start: text.span_start,
                ordinary_show: text.ordinary_show,
                automatic_removal_allowed: text.automatic_removal_allowed,
            });
        }
        PageScan { findings }
    }
}

fn classify_hidden_text(
    text: &TextEvent,
    mechanism: HiddenTextMechanism,
    covering_paint: Option<PaintEvent>,
    has_page_image: bool,
    explicit_invisible_count: usize,
    page_area: f64,
) -> (HiddenTextCategory, HiddenTextAction, f32) {
    if text.actual_text.is_some() {
        (
            HiddenTextCategory::Accessibility,
            HiddenTextAction::Keep,
            0.9,
        )
    } else if mechanism == HiddenTextMechanism::OptionalContentHidden {
        (
            HiddenTextCategory::HiddenLayer,
            HiddenTextAction::Keep,
            0.95,
        )
    } else if mechanism == HiddenTextMechanism::OutsideCropBox {
        (
            HiddenTextCategory::OutsidePage,
            HiddenTextAction::Keep,
            0.95,
        )
    } else if matches!(
        mechanism,
        HiddenTextMechanism::RenderingModeInvisible
            | HiddenTextMechanism::ZeroOpacity
            | HiddenTextMechanism::CoveredByImage
    ) && has_page_image
        && explicit_invisible_count >= 3
    {
        (HiddenTextCategory::OcrOverlay, HiddenTextAction::Keep, 0.92)
    } else if let Some(PaintEvent {
        kind: PaintKind::FillRect { dark: true },
        bounds,
        ..
    }) = covering_paint
    {
        if page_area > 0.0 && bounds.area() / page_area <= 0.4 {
            (
                HiddenTextCategory::LikelyRedactionLeak,
                HiddenTextAction::Remove,
                0.94,
            )
        } else {
            (
                HiddenTextCategory::OtherInvisible,
                HiddenTextAction::Keep,
                0.65,
            )
        }
    } else {
        (
            HiddenTextCategory::OtherInvisible,
            HiddenTextAction::Keep,
            0.7,
        )
    }
}

impl PageScanner<'_> {
    fn instruction(&mut self, instruction: &hayro_syntax::content::Instruction<'_, '_>) {
        if &instruction.operator[..] == b"BI" {
            return;
        }
        read_instruction_operands(instruction, &mut self.operands);
        let span = instruction.span();
        self.apply_operator(&instruction.operator[..], span.start);
        self.operands.clear();
        self.operator_index = self.operator_index.saturating_add(1);
    }

    fn scan(&mut self, input: &[u8]) -> Result<bool> {
        crate::content_stream::visit_instructions(input, |instruction| {
            self.instruction(instruction);
            Ok(())
        })
    }
}

#[derive(Debug, Clone)]
struct InternalFinding {
    public: HiddenTextFinding,
    span_start: usize,
    ordinary_show: bool,
    automatic_removal_allowed: bool,
}

#[derive(Debug, Clone)]
struct PageScan {
    findings: Vec<InternalFinding>,
}

#[derive(Debug, Clone)]
struct ScannedPage {
    complete: bool,
    content: std::sync::Arc<Vec<u8>>,
    scan: PageScan,
}

#[derive(Debug, Default)]
pub struct HiddenTextApplyStats {
    pub removed: usize,
}

const LARGE_DIAGONAL_TEXT_STRONG_MIN_EFFECTIVE_SIZE_PT: f64 = 24.0;
const LARGE_DIAGONAL_TEXT_REPEAT_MIN_EFFECTIVE_SIZE_PT: f64 = 20.0;
const LARGE_DIAGONAL_TEXT_MIN_AXIS_ANGLE_DEGREES: f64 = 15.0;
const LARGE_DIAGONAL_TEXT_REPEAT_MIN_OCCURRENCES: usize = 3;
const LARGE_DIAGONAL_TEXT_DENSE_PAGE_MIN_OCCURRENCES: usize = 8;
const LARGE_DIAGONAL_TEXT_SIZE_EPSILON_PT: f64 = 0.01;
const LARGE_DIAGONAL_TEXT_ANGLE_EPSILON_DEGREES: f64 = 0.01;

struct DiagonalCandidate<'a> {
    object_start: usize,
    shows: Vec<&'a TextEvent>,
    payload: Vec<&'a [u8]>,
    strong: bool,
    repeat_eligible: bool,
}

fn diagonal_text_selection(events: &[TextEvent]) -> BTreeMap<usize, usize> {
    let mut objects = BTreeMap::<usize, Vec<&TextEvent>>::new();
    for event in events {
        if let Some(paint) = event.diagonal
            && !event.raw.is_empty()
        {
            objects.entry(paint.object_start).or_default().push(event);
        }
    }
    let candidates: Vec<_> = objects
        .into_iter()
        .filter_map(|(object_start, shows)| {
            let strong = shows
                .iter()
                .all(|event| event.diagonal.is_some_and(|paint| paint.strong));
            let repeat_eligible = shows
                .iter()
                .all(|event| event.diagonal.is_some_and(|paint| paint.repeat_eligible));
            (strong || repeat_eligible).then(|| DiagonalCandidate {
                object_start,
                payload: shows.iter().map(|event| event.raw.as_slice()).collect(),
                shows,
                strong,
                repeat_eligible,
            })
        })
        .collect();
    let mut repeated = HashMap::<&[&[u8]], usize>::new();
    let mut medium_count = 0usize;
    for candidate in &candidates {
        if candidate.repeat_eligible {
            medium_count = medium_count.saturating_add(1);
            let count = repeated.entry(candidate.payload.as_slice()).or_default();
            *count = count.saturating_add(1);
        }
    }
    candidates
        .iter()
        .filter(|candidate| {
            candidate.strong
                || (candidate.repeat_eligible
                    && (medium_count >= LARGE_DIAGONAL_TEXT_DENSE_PAGE_MIN_OCCURRENCES
                        || repeated
                            .get(candidate.payload.as_slice())
                            .copied()
                            .unwrap_or_default()
                            >= LARGE_DIAGONAL_TEXT_REPEAT_MIN_OCCURRENCES))
        })
        .flat_map(|candidate| {
            candidate
                .shows
                .iter()
                .map(move |event| (event.span_start, candidate.object_start))
        })
        .collect()
}

struct OptionalContentState {
    off: BTreeSet<ObjectKey>,
    on: BTreeSet<ObjectKey>,
    base_off: bool,
}

pub fn analyze_hidden_text(document: &EditDocument) -> Result<Vec<HiddenTextFinding>> {
    let ocg = optional_content_state(document)?;
    let pages = document.page_handles()?;
    let mut findings = Vec::new();
    for (index, page) in pages.into_iter().enumerate() {
        let content = page_content(document, page)?;
        let scanned = scan_page(
            document,
            page,
            index + 1,
            &ocg,
            content,
            ScanPurpose::Diagnostic,
        )?;
        findings.extend(
            scanned
                .scan
                .findings
                .into_iter()
                .map(|finding| finding.public),
        );
    }
    Ok(findings)
}

pub fn apply_hidden_text_policy(
    document: &mut EditDocument,
    pages: &[CowObjectHandle],
    policy: &HiddenTextPolicy,
) -> Result<HiddenTextApplyStats> {
    if policy.remove_categories.is_empty() && policy.overrides.is_empty() {
        return Ok(HiddenTextApplyStats::default());
    }
    let ocg = optional_content_state(document)?;
    let mut stats = HiddenTextApplyStats::default();
    for (index, &page) in pages.iter().enumerate() {
        let Some(content) = verified_page_content(document, page)? else {
            continue;
        };
        let ScannedPage {
            complete,
            content: decoded,
            scan,
        } = scan_page(
            document,
            page,
            index + 1,
            &ocg,
            content,
            ScanPurpose::Diagnostic,
        )?;
        if !complete {
            continue;
        }
        let edits = selected_text_edits(&decoded, scan, |finding| {
            policy.action_for(&finding.public) == HiddenTextAction::Remove
        })?;
        if edits.is_empty() {
            continue;
        }
        stats.removed = stats.removed.saturating_add(edits.len());
        replace_page_content(document, page, apply_content_edits(&decoded, edits)?)?;
    }
    Ok(stats)
}

const fn pdf_token_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        0 | b'\t'
            | b'\n'
            | 0x0c
            | b'\r'
            | b' '
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

fn previous_pdf_number(input: &[u8], mut end: usize) -> Option<(f64, usize)> {
    while end > 0 && matches!(input[end - 1], 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ') {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    // Anything other than plain whitespace between an operator and its matrix
    // operands is deliberately treated as ambiguous by the fast prefilter.
    if pdf_token_delimiter(input[end - 1]) && !matches!(input[end - 1], b'+' | b'-' | b'.') {
        return None;
    }
    let mut start = end;
    while start > 0 && !pdf_token_delimiter(input[start - 1]) {
        start -= 1;
    }
    let token = std::str::from_utf8(&input[start..end]).ok()?;
    Some((token.parse::<f64>().ok()?, start))
}

/// Cheap necessary-condition test for diagonal text.
///
/// A diagonal text baseline requires at least one non-axis-aligned `cm` or
/// `Tm` linear transform. Exact horizontal/vertical/reflected matrices are
/// closed under composition, so a page containing only those matrices cannot
/// produce the diagonal watermark geometry targeted by this pass. Any lexical
/// ambiguity returns `true` and falls back to the full content parser.
fn may_contain_diagonal_text_transform(input: &[u8]) -> bool {
    let mut index = 0usize;
    while index + 1 < input.len() {
        let operator = &input[index..index + 2];
        if operator != b"cm" && operator != b"Tm" {
            index += 1;
            continue;
        }
        let before_ok = index == 0 || pdf_token_delimiter(input[index - 1]);
        let after_ok = index + 2 == input.len() || pdf_token_delimiter(input[index + 2]);
        if !before_ok || !after_ok {
            index += 2;
            continue;
        }
        let mut cursor = index;
        let mut reversed = [0.0_f64; 6];
        for value in &mut reversed {
            let Some((number, start)) = previous_pdf_number(input, cursor) else {
                return true;
            };
            *value = number;
            cursor = start;
        }
        let a = reversed[5];
        let b = reversed[4];
        let c = reversed[3];
        let d = reversed[2];
        if ![a, b, c, d].into_iter().all(f64::is_finite) {
            return true;
        }
        let axis_aligned = (b == 0.0 && c == 0.0) || (a == 0.0 && d == 0.0);
        if !axis_aligned {
            return true;
        }
        index += 2;
    }
    false
}

fn diagonal_text_plan(
    document: &EditDocument,
    page: CowObjectHandle,
    page_number: usize,
    ocg: &OptionalContentState,
    input: &[u8],
) -> Result<TextEditPlan> {
    let mut scanner = PageScanner::new(
        page_number,
        page_crop(document, page)?,
        build_page_resources(document, page)?,
        &ocg.off,
        ocg.base_off,
        &ocg.on,
    );
    scanner.purpose = ScanPurpose::Diagonal;
    if scanner.scan(input)? {
        return Ok(TextEditPlan::default());
    }
    plan_text_edits(input, &diagonal_text_selection(&scanner.text_events))
}

/// Select large diagonal text objects and remove their paint operands while
/// retaining their persistent graphics/text state changes.
///
/// This is intentionally opt-in: it targets watermark/stamp-style text while
/// preserving horizontal/vertical page text and mixed text objects.
pub fn remove_large_diagonal_text(
    document: &mut EditDocument,
    pages: &[CowObjectHandle],
) -> Result<HiddenTextApplyStats> {
    let mut stats = HiddenTextApplyStats::default();
    let ocg = optional_content_state(document)?;
    for (index, &page) in pages.iter().enumerate() {
        let Some(decoded) = verified_page_content(document, page)? else {
            continue;
        };
        if !may_contain_diagonal_text_transform(&decoded) {
            continue;
        }
        let plan = diagonal_text_plan(document, page, index + 1, &ocg, &decoded)?;
        if plan.edits.is_empty() {
            continue;
        }
        stats.removed = stats.removed.saturating_add(plan.groups_removed);
        replace_page_content(document, page, apply_content_edits(&decoded, plan.edits)?)?;
    }
    Ok(stats)
}

/// Remove text paint that is physically absent from the default appearance.
///
/// This intentionally preserves semantic OCR/accessibility layers even when
/// they are visually hidden. Only exact zero-alpha text with independent
/// positioning is removed automatically. Estimated occlusion remains an
/// explicit user-policy decision, not a proof of glyph coverage.
pub fn prune_physically_hidden_text(
    document: &mut EditDocument,
    pages: &[CowObjectHandle],
    candidate_pages: Option<&BTreeSet<CowObjectHandle>>,
) -> Result<PageRewriteResult<HiddenTextApplyStats>> {
    let ocg = optional_content_state(document)?;
    let mut result: PageRewriteResult<HiddenTextApplyStats> = PageRewriteResult::default();
    for (index, &page) in pages.iter().enumerate() {
        if candidate_pages.is_some_and(|pages| !pages.contains(&page)) {
            continue;
        }
        let Some(content) = verified_page_content(document, page)? else {
            continue;
        };
        let ScannedPage {
            complete,
            content: decoded,
            scan,
        } = scan_page(
            document,
            page,
            index + 1,
            &ocg,
            content,
            ScanPurpose::Physical,
        )?;
        if !complete {
            continue;
        }
        let edits = physical_hidden_edits(&decoded, scan)?;
        if edits.is_empty() {
            continue;
        }
        result.stats.removed = result.stats.removed.saturating_add(edits.len());
        replace_page_content(document, page, apply_content_edits(&decoded, edits)?)?;
        result.rewritten_pages.insert(page);
    }
    Ok(result)
}

fn build_images(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeMap<Vec<u8>, CowObjectHandle>> {
    let mut images = BTreeMap::new();
    for (name, handle) in
        crate::content::owned_resource_xobject_bindings(document, resources)?.handles
    {
        if document.stream_subtype_is(handle, b"Image")? {
            images.insert(name, handle);
        }
    }
    Ok(images)
}

fn build_properties(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeMap<Vec<u8>, Option<ObjectKey>>> {
    let Some(value) = resources.get(b"Properties".as_slice()) else {
        return Ok(BTreeMap::new());
    };
    let Some(properties) = document.resolve_owned_value(value)? else {
        return Ok(BTreeMap::new());
    };
    let Some(properties) = properties.as_dictionary() else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (key, value) in properties {
        let object_key = match value {
            OwnedObject::Reference(handle) => cow_object_key(*handle),
            _ => None,
        };
        out.insert(key.clone(), object_key);
    }
    Ok(out)
}

fn build_resources(document: &EditDocument, dictionary: &OwnedDictionary) -> Result<Resources> {
    Ok(Resources {
        fonts: build_fonts(document, dictionary)?,
        ext_gstates: ext_gstate_semantics(document, dictionary)?,
        images: build_images(document, dictionary)?,
        properties: build_properties(document, dictionary)?,
    })
}

fn build_page_resources(document: &EditDocument, page: CowObjectHandle) -> Result<Resources> {
    build_resources(document, &effective_page_resources(document, page)?)
}

fn optional_content_state(document: &EditDocument) -> Result<OptionalContentState> {
    let mut out = OptionalContentState {
        off: BTreeSet::new(),
        on: BTreeSet::new(),
        base_off: false,
    };
    let catalog = CowObjectHandle::Existing(document.source().catalog_id());
    let Some(catalog) = document.current_owned_object(catalog)? else {
        return Ok(out);
    };
    let Some(catalog) = catalog.as_dictionary() else {
        return Ok(out);
    };
    let Some(ocp) = catalog.get(b"OCProperties".as_slice()) else {
        return Ok(out);
    };
    let Some(ocp) = document.resolve_owned_value(ocp)? else {
        return Ok(out);
    };
    let Some(ocp) = ocp.as_dictionary() else {
        return Ok(out);
    };
    let Some(default) = ocp.get(b"D".as_slice()) else {
        return Ok(out);
    };
    let Some(default) = document.resolve_owned_value(default)? else {
        return Ok(out);
    };
    let Some(default) = default.as_dictionary() else {
        return Ok(out);
    };
    if let Some(base) = default.get(b"BaseState".as_slice()) {
        out.base_off = matches!(document.resolve_owned_value(base)?, Some(OwnedObject::Name(name)) if name == b"OFF");
    }
    for (key, target) in [
        (b"OFF".as_slice(), &mut out.off),
        (b"ON".as_slice(), &mut out.on),
    ] {
        let Some(value) = default.get(key) else {
            continue;
        };
        let Some(OwnedObject::Array(values)) = document.resolve_owned_value(value)? else {
            continue;
        };
        for value in values {
            if let OwnedObject::Reference(handle) = value
                && let Some(key) = cow_object_key(handle)
            {
                target.insert(key);
            }
        }
    }
    Ok(out)
}

fn page_crop(document: &EditDocument, page: CowObjectHandle) -> Result<Rect> {
    let Some([x0, y0, x1, y1]) = page_box_numbers(document, page)? else {
        return Ok(Rect::new(0.0, 0.0, 612.0, 792.0));
    };
    Ok(Rect::new(x0, y0, x1, y1))
}

pub struct HiddenTextSharedContext {
    ocg: OptionalContentState,
}

pub fn hidden_text_shared_context(document: &EditDocument) -> Result<HiddenTextSharedContext> {
    Ok(HiddenTextSharedContext {
        ocg: optional_content_state(document)?,
    })
}

fn should_prune_physically_hidden(finding: &HiddenTextFinding) -> bool {
    !matches!(
        finding.category,
        HiddenTextCategory::OcrOverlay | HiddenTextCategory::Accessibility
    ) && finding.mechanism == HiddenTextMechanism::ZeroOpacity
}

/// Text show operations advance the current text matrix. Removing an earlier
/// show is legal only if every later consumer of that advance is also removed
/// or a position reset cuts the dependency. Quote operators additionally
/// change line position and spacing, so replace only their string operand.
#[derive(Default)]
struct TextPositionTrace {
    current: Option<usize>,
    saved: Vec<(bool, Option<usize>)>,
    shows: Vec<TextPositionUse>,
    observed: BTreeSet<usize>,
    in_text: bool,
    invalid: bool,
}

struct TextPositionUse {
    predecessor: Option<usize>,
    edit: Option<ContentEdit>,
    group: Option<usize>,
    observes_position: bool,
}

impl TextPositionTrace {
    fn record(
        &mut self,
        instruction: &hayro_syntax::content::Instruction<'_, '_>,
        selected: &BTreeMap<usize, usize>,
    ) {
        let operator = &instruction.operator[..];
        let count = instruction.operands().len();
        match operator {
            b"BT" if count == 0 => {
                self.invalid |= self.in_text;
                self.in_text = true;
                self.current = None;
            }
            b"ET" if count == 0 => {
                self.invalid |=
                    !self.in_text || self.saved.last().is_some_and(|(in_text, _)| *in_text);
                self.in_text = false;
                self.current = None;
            }
            b"q" if count == 0 => self.saved.push((self.in_text, self.current)),
            b"Q" if count == 0 => {
                if let Some((in_text, saved)) = self.saved.pop() {
                    self.invalid |= self.in_text != in_text;
                    // Restoring Tm discards advances within the saved frame;
                    // paints inside it have already recorded their producers.
                    self.current = saved;
                } else {
                    self.invalid = true;
                }
            }
            b"Tm"
                if self.in_text
                    && crate::content_stream::instruction_number_array::<6>(instruction)
                        .is_some_and(|values| values.into_iter().all(f64::is_finite)) =>
            {
                self.current = None;
            }
            b"Td" | b"TD"
                if self.in_text
                    && crate::content_stream::instruction_number_array::<2>(instruction)
                        .is_some_and(|values| values.into_iter().all(f64::is_finite)) =>
            {
                self.current = None;
            }
            b"T*" if self.in_text && count == 0 => self.current = None,
            b"Tj" | b"TJ" | b"'" | b"\"" => self.show(instruction, selected),
            b"BT" | b"ET" | b"q" | b"Q" | b"Tm" | b"Td" | b"TD" | b"T*" => self.invalid = true,
            // Nonstandard nested painting inside a text object can observe
            // inherited text position. Do not remove its producers.
            b"Do" | b"BI" if self.in_text => self.observed.extend(self.current),
            _ => {}
        }
    }

    fn show(
        &mut self,
        instruction: &hayro_syntax::content::Instruction<'_, '_>,
        selected: &BTreeMap<usize, usize>,
    ) {
        use hayro_syntax::object::Object;
        let operator = &instruction.operator[..];
        let mut operands = instruction.operands();
        let count = operands.len();
        let quote = matches!(operator, b"'" | b"\"");
        let (valid, observes_position) = match operator {
            b"Tj" | b"'" => match operands.next() {
                Some(Object::String(string)) => (count == 1, !string.as_bytes().is_empty()),
                _ => (false, true),
            },
            b"TJ" => match operands.next() {
                Some(Object::Array(array)) if count == 1 => {
                    let mut valid = true;
                    let mut paints = false;
                    for item in array.raw_iter() {
                        match item {
                            HayroMaybeRef::NotRef(Object::String(string)) => {
                                paints |= !string.as_bytes().is_empty();
                            }
                            HayroMaybeRef::NotRef(Object::Number(_)) => {}
                            _ => valid = false,
                        }
                    }
                    (valid, paints)
                }
                _ => (false, true),
            },
            b"\"" => {
                let valid = count == 3
                    && operands
                        .next()
                        .and_then(crate::content_stream::operand_number)
                        .is_some_and(f64::is_finite)
                    && operands
                        .next()
                        .and_then(crate::content_stream::operand_number)
                        .is_some_and(f64::is_finite);
                match operands.next() {
                    Some(Object::String(string)) => (valid, !string.as_bytes().is_empty()),
                    _ => (false, true),
                }
            }
            _ => (false, true),
        };
        self.invalid |= !self.in_text || !valid;
        if quote && valid {
            self.current = None;
        }
        let span = instruction.span();
        let group = selected.get(&span.start).copied();
        let edit = if self.in_text && valid && group.is_some() {
            if quote {
                instruction
                    .operand_spans()
                    .last()
                    .map(|operand| ContentEdit {
                        start: operand.start,
                        end: operand.end,
                        replacement: b"()",
                    })
            } else {
                Some(ContentEdit::remove(span.start, span.end))
            }
        } else {
            None
        };
        let index = self.shows.len();
        self.shows.push(TextPositionUse {
            predecessor: self.current.take(),
            edit,
            group,
            observes_position,
        });
        self.current = Some(index);
    }

    fn finish(self) -> TextEditPlan {
        if self.invalid || self.in_text || !self.saved.is_empty() {
            return TextEditPlan::default();
        }
        let mut groups = BTreeMap::<usize, Vec<usize>>::new();
        let mut required = vec![false; self.shows.len()];
        let mut pending = self.observed.into_iter().collect::<Vec<_>>();
        for (index, usage) in self.shows.iter().enumerate() {
            if let Some(group) = usage.group {
                groups.entry(group).or_default().push(index);
            }
            if usage.edit.is_none() && (usage.observes_position || usage.group.is_some()) {
                pending.push(index);
            }
        }
        // Every live paint requires its producers. Requiring one member of
        // a selected object requires all of its members, not just a suffix.
        while let Some(index) = pending.pop() {
            if required[index] {
                continue;
            }
            required[index] = true;
            let usage = &self.shows[index];
            pending.extend(usage.predecessor);
            if let Some(group) = usage.group
                && let Some(members) = groups.remove(&group)
            {
                pending.extend(members);
            }
        }
        let edits = self
            .shows
            .into_iter()
            .zip(required)
            .filter_map(|(usage, required)| if required { None } else { usage.edit })
            .collect();
        TextEditPlan {
            edits,
            groups_removed: groups.len(),
        }
    }
}

#[derive(Default)]
struct TextEditPlan {
    edits: Vec<ContentEdit>,
    groups_removed: usize,
}

fn plan_text_edits(input: &[u8], selected: &BTreeMap<usize, usize>) -> Result<TextEditPlan> {
    if selected.is_empty() {
        return Ok(TextEditPlan::default());
    }
    let mut trace = TextPositionTrace::default();
    let incomplete = crate::content_stream::visit_instructions(input, |instruction| {
        trace.record(instruction, selected);
        Ok(())
    })?;
    Ok(if incomplete {
        TextEditPlan::default()
    } else {
        trace.finish()
    })
}

fn selected_text_edits(
    input: &[u8],
    scan: PageScan,
    mut select: impl FnMut(&InternalFinding) -> bool,
) -> Result<Vec<ContentEdit>> {
    let selected = scan
        .findings
        .into_iter()
        .filter(|finding| finding.ordinary_show && select(finding))
        .map(|finding| (finding.span_start, finding.span_start))
        .collect();
    Ok(plan_text_edits(input, &selected)?.edits)
}

fn physical_hidden_edits(input: &[u8], scan: PageScan) -> Result<Vec<ContentEdit>> {
    selected_text_edits(input, scan, |finding| {
        finding.automatic_removal_allowed && should_prune_physically_hidden(&finding.public)
    })
}

pub struct PhysicalHiddenTextScanner<'a> {
    scanner: PageScanner<'a>,
}

impl<'a> PhysicalHiddenTextScanner<'a> {
    pub fn new(
        document: &EditDocument,
        page: CowObjectHandle,
        page_number: usize,
        shared_context: &'a HiddenTextSharedContext,
        font_sources: &'a FontSources<'_>,
    ) -> Result<Self> {
        let crop = page_crop(document, page)?;
        let resources = build_page_resources(document, page)?;
        let mut scanner = PageScanner::new(
            page_number,
            crop,
            resources,
            &shared_context.ocg.off,
            shared_context.ocg.base_off,
            &shared_context.ocg.on,
        );
        scanner.purpose = ScanPurpose::Physical;
        scanner.outline_fonts = Some(font_sources.load());
        scanner.automatic_removal_allowed = page_allows_automatic_removal(document, page)?;
        Ok(Self { scanner })
    }

    pub fn instruction(&mut self, instruction: &hayro_syntax::content::Instruction<'_, '_>) {
        self.scanner.instruction(instruction);
    }

    pub fn finish(self, input: &[u8]) -> Result<Vec<ContentEdit>> {
        physical_hidden_edits(input, self.scanner.finish())
    }
}

fn page_allows_automatic_removal(document: &EditDocument, page: CowObjectHandle) -> Result<bool> {
    Ok(document
        .current_value(page)?
        .is_some_and(|value| value.dictionary_entry(b"Group").is_none()))
}

#[derive(Clone, Copy)]
enum ScanPurpose {
    Diagnostic,
    Physical,
    Diagonal,
}

fn scan_page(
    document: &EditDocument,
    page: CowObjectHandle,
    page_number: usize,
    ocg: &OptionalContentState,
    content: std::sync::Arc<Vec<u8>>,
    purpose: ScanPurpose,
) -> Result<ScannedPage> {
    let crop = page_crop(document, page)?;
    let dictionary = effective_page_resources(document, page)?;
    let font_sources = FontSources::new(document, &dictionary)?;
    let resources = build_resources(document, &dictionary)?;
    let mut scanner = PageScanner::new(
        page_number,
        crop,
        resources,
        &ocg.off,
        ocg.base_off,
        &ocg.on,
    );
    scanner.purpose = purpose;
    scanner.outline_fonts = Some(font_sources.load());
    scanner.automatic_removal_allowed = page_allows_automatic_removal(document, page)?;
    let complete = !scanner.scan(&content)?;
    if matches!(purpose, ScanPurpose::Diagnostic) {
        scanner.verify_image_paints(document)?;
    }
    Ok(ScannedPage {
        complete,
        content,
        scan: scanner.finish(),
    })
}

fn decode_utf16be(bytes: &[u8]) -> String {
    if !bytes.len().is_multiple_of(2) {
        return String::new();
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16_lossy(&units)
        .trim_start_matches('\u{feff}')
        .to_owned()
}

pub fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        return decode_utf16be(rest);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe])
        && rest.len() % 2 == 0
    {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complex_path_cannot_be_reclassified_as_single_rectangle() {
        let mut path = PathState::default();
        path.mark_complex();
        path.set_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        assert!(matches!(path, PathState::Complex));
        path.reset();
        path.set_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        assert!(matches!(path, PathState::Rect(_)));
    }

    fn large_diagonal_edits(input: &[u8]) -> Result<Vec<ContentEdit>> {
        let document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
        let page = document.page_handles()?[0];
        let ocg = optional_content_state(&document)?;
        Ok(diagonal_text_plan(&document, page, 1, &ocg, input)?.edits)
    }

    #[test]
    fn diagonal_prefilter_skips_axis_aligned_matrices() {
        assert!(!may_contain_diagonal_text_transform(
            b"q 1 0 0 1 10 20 cm BT 1 0 0 1 30 40 Tm (x) Tj ET Q"
        ));
        assert!(!may_contain_diagonal_text_transform(
            b"BT 0 1 -1 0 30 40 Tm (vertical) Tj ET"
        ));
    }

    #[test]
    fn diagonal_prefilter_keeps_rotated_or_ambiguous_content() {
        assert!(may_contain_diagonal_text_transform(
            b"BT 0.93969 0.34202 -0.34202 0.93969 0 0 Tm (stamp) Tj ET"
        ));
        assert!(may_contain_diagonal_text_transform(
            b"BT weird Tm (x) Tj ET"
        ));
    }

    #[test]
    fn large_diagonal_text_scanner_removes_watermark_like_text_object() -> Result<()> {
        let input =
            b"q 0.707106 0.707106 -0.707106 0.707106 0 0 cm BT /F1 48 Tf (PRELIMINARY) Tj ET Q";
        let ranges = large_diagonal_edits(input)?;
        assert_eq!(ranges.len(), 1);
        assert_eq!(&input[ranges[0].start..ranges[0].end], b"(PRELIMINARY) Tj");
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_removes_repeated_medium_watermark() -> Result<()> {
        let input = b"BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 0 0 Tm (user timestamp) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 20 20 Tm (user timestamp) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 40 40 Tm (user timestamp) Tj ET";
        assert_eq!(large_diagonal_edits(input)?.len(), 3);
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_removes_dense_medium_tiled_page() -> Result<()> {
        let input = b"BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 0 0 Tm (tile01) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 10 10 Tm (tile02) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 20 20 Tm (tile03) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 30 30 Tm (tile04) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 40 40 Tm (tile05) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 50 50 Tm (tile06) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 60 60 Tm (tile07) Tj ET \
BT /F1 20 Tf 0.93969 0.34202 -0.34202 0.93969 70 70 Tm (tile08) Tj ET";
        assert_eq!(large_diagonal_edits(input)?.len(), 8);
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_keeps_single_medium_diagonal_label() -> Result<()> {
        let input = b"BT /F1 23.4 Tf 0.866025 0.5 -0.5 0.866025 0 0 Tm (C/NO:) Tj ET";
        assert_eq!(large_diagonal_edits(input)?, Vec::<ContentEdit>::new());
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_keeps_large_horizontal_and_vertical_text() -> Result<()> {
        let horizontal = b"BT /F1 72 Tf 1 0 0 1 0 0 Tm (TITLE) Tj ET";
        let vertical = b"BT /F1 72 Tf 0 1 -1 0 0 0 Tm (SIDE) Tj ET";
        assert_eq!(large_diagonal_edits(horizontal)?, Vec::<ContentEdit>::new());
        assert_eq!(large_diagonal_edits(vertical)?, Vec::<ContentEdit>::new());
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_keeps_small_diagonal_text() -> Result<()> {
        let input = b"BT /F1 12 Tf 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (label) Tj ET";
        assert_eq!(large_diagonal_edits(input)?, Vec::<ContentEdit>::new());
        Ok(())
    }

    #[test]
    fn large_diagonal_text_scanner_keeps_mixed_text_object() -> Result<()> {
        let input = b"BT /F1 48 Tf 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (DRAFT) Tj 1 0 0 1 0 0 Tm (keep) Tj ET";
        assert_eq!(large_diagonal_edits(input)?, Vec::<ContentEdit>::new());
        Ok(())
    }

    #[test]
    fn checked_edits_preserve_token_boundaries_and_reject_overlap() -> Result<()> {
        assert_eq!(
            apply_content_edits(
                b"abc Tj 123 Tj xyz",
                vec![ContentEdit::remove(0, 6), ContentEdit::remove(7, 13)]
            )?,
            b"    xyz"
        );
        assert!(
            apply_content_edits(
                b"abcdef",
                vec![ContentEdit::remove(0, 4), ContentEdit::remove(3, 5)]
            )
            .is_err()
        );
        assert!(apply_content_edits(b"abc", vec![ContentEdit::remove(0, 4)]).is_err());
        Ok(())
    }

    fn event(
        id: &str,
        order: usize,
        bounds: Rect,
        mechanism: Option<HiddenTextMechanism>,
    ) -> TextEvent {
        TextEvent {
            id: id.to_owned(),
            page_number: 1,
            operator_index: order,
            order,
            span_start: order * 10,
            raw: id.as_bytes().to_vec(),
            text: id.to_owned(),
            bounds: Some(bounds),
            bounds_kind: Some(HiddenTextBoundsKind::MetricEstimate),
            visibility_bounds: Some(bounds),
            initial_mechanism: mechanism,
            ordinary_show: true,
            automatic_removal_allowed: true,
            diagonal: None,
            actual_text: None,
            artifact: false,
        }
    }

    fn finish_events(events: Vec<TextEvent>, paints: Vec<PaintEvent>) -> Vec<HiddenTextFinding> {
        let resources = Resources {
            fonts: BTreeMap::new(),
            ext_gstates: BTreeMap::new(),
            images: BTreeMap::new(),
            properties: BTreeMap::new(),
        };
        let ocgs = BTreeSet::new();
        let mut scanner = PageScanner::new(
            1,
            Rect::new(0.0, 0.0, 100.0, 100.0),
            resources,
            &ocgs,
            false,
            &ocgs,
        );
        scanner.text_events = events;
        scanner.page_image_bounds = paints
            .iter()
            .filter_map(|paint| {
                (matches!(paint.kind, PaintKind::Image)
                    && paint.bounds.area() / scanner.crop.area() >= 0.45)
                    .then_some(paint.bounds)
            })
            .collect();
        scanner.paints = paints;
        scanner
            .finish()
            .findings
            .into_iter()
            .map(|finding| finding.public)
            .collect()
    }

    fn hidden_text_fixture(
        content: &[u8],
        image_extra: &[u8],
        image_data: &[u8],
        page_extra: &[u8],
    ) -> Result<EditDocument> {
        use crate::test_support::ClassicPdfBuilder;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        let mut page = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /Font << /F 5 0 R /F1 5 0 R >> /XObject << /Im 6 0 R >> /ExtGState << /Zero << /ca 0 /CA 0 >> /Opaque << /ca 1 /CA 1 >> /AlmostZero << /ca 0.0001 /CA 0.0001 >> /AlmostOpaque << /ca 0.999 >> /Multiply << /BM /Multiply >> /Soft << /SMask << /S /Alpha /G 7 0 R >> >> /Overprint << /OP true >> >> >> ".to_vec();
        page.extend_from_slice(page_extra);
        page.extend_from_slice(b" >>");
        pdf.object(3, &page)?;
        pdf.stream(4, b"", content)?;
        pdf.object(
            5,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
        )?;
        let mut image = b"/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 ".to_vec();
        image.extend_from_slice(image_extra);
        pdf.stream(6, &image, image_data)?;
        pdf.stream(7, b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >> /Resources <<>>", b"0.5 g 0 0 1 1 re f")?;
        EditDocument::from_bytes(pdf.finish(1)?)
    }

    fn assert_physical_rewrite(content: &[u8], expected: &[u8], count: usize) -> Result<()> {
        let mut document = hidden_text_fixture(content, b"", &[127; 4], b"")?;
        let pages = document.page_handles()?;
        let shared_context = hidden_text_shared_context(&document)?;
        let sources = FontSources::new(&document, &effective_page_resources(&document, pages[0])?)?;
        let mut shared =
            PhysicalHiddenTextScanner::new(&document, pages[0], 1, &shared_context, &sources)?;
        let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
            shared.instruction(instruction);
            Ok(())
        })?;
        assert!(!incomplete);
        let edits = shared.finish(content)?;
        assert_eq!(edits.len(), count);
        assert_eq!(apply_content_edits(content, edits)?, expected);
        let result = prune_physically_hidden_text(&mut document, &pages, None)?;
        assert_eq!(result.stats.removed, count);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        assert_eq!(
            page_content(&output, output.page_handles()?[0])?.as_slice(),
            expected
        );
        Ok(())
    }

    #[test]
    fn zero_alpha_removal_preserves_surviving_text_position_and_quote_side_effects() -> Result<()> {
        let dependent = b"BT /F 10 Tf 10 10 Td /Zero gs (hidden) Tj /Opaque gs (visible) Tj ET";
        assert_physical_rewrite(dependent, dependent, 0)?;
        assert_physical_rewrite(
            b"BT /F 10 Tf 10 10 Td /Zero gs (first) Tj [(second) 20] TJ ET",
            b"BT /F 10 Tf 10 10 Td /Zero gs     ET",
            2,
        )?;
        assert_physical_rewrite(
            b"BT /F 10 Tf 10 10 Td /Zero gs (hidden) Tj /Opaque gs 1 0 0 1 20 20 Tm (visible) Tj ET",
            b"BT /F 10 Tf 10 10 Td /Zero gs   /Opaque gs 1 0 0 1 20 20 Tm (visible) Tj ET",
            1,
        )?;
        assert_physical_rewrite(
            b"BT /F 10 Tf 12 TL 10 10 Td /Zero gs (hidden) ' 3 2 (also hidden) \" /Opaque gs T* (visible) Tj ET",
            b"BT /F 10 Tf 12 TL 10 10 Td /Zero gs () ' 3 2 () \" /Opaque gs T* (visible) Tj ET",
            2,
        )?;
        // A numeric-only TJ still reads and advances the current text position.
        let adjustment = b"BT /F 10 Tf /Zero gs (hidden) Tj [30] TJ /Opaque gs (visible) Tj ET";
        assert_physical_rewrite(adjustment, adjustment, 0)?;
        // Text clipping and nonzero alpha cannot be removed as zero-opacity paint.
        for content in [
            b"BT /F 10 Tf /Zero gs 4 Tr (clip) Tj ET 0 0 100 100 re f".as_slice(),
            b"BT /F 10 Tf /AlmostZero gs (faint) Tj ET",
        ] {
            assert_physical_rewrite(content, content, 0)?;
        }
        Ok(())
    }

    #[test]
    fn zero_alpha_removal_tracks_saved_text_positions() -> Result<()> {
        // Advances inside a q/Q frame are dead after Q, but an earlier
        // advance restored by Q is live even if Tm reset the inner frame.
        assert_physical_rewrite(
            b"BT /F 10 Tf /Zero gs q (hidden) Tj Q /Opaque gs (visible) Tj ET",
            b"BT /F 10 Tf /Zero gs q   Q /Opaque gs (visible) Tj ET",
            1,
        )?;
        let restored = b"BT /F 10 Tf /Zero gs (hidden) Tj q 1 0 0 1 20 20 Tm /Opaque gs (inner) Tj Q /Opaque gs (visible) Tj ET";
        assert_physical_rewrite(restored, restored, 0)?;
        let inner = b"BT /F 10 Tf q /Zero gs (hidden) Tj /Opaque gs (visible) Tj Q ET";
        assert_physical_rewrite(inner, inner, 0)?;
        // A graphics save crossing a text-object boundary has no reliable
        // text-position semantics for an edit.
        let malformed = b"BT /F 10 Tf /Zero gs q (hidden) Tj ET Q";
        assert_physical_rewrite(malformed, malformed, 0)?;
        Ok(())
    }

    #[test]
    fn opaque_cover_diagnostics_require_clipping_and_compositing_evidence() -> Result<()> {
        let prefix = b"BT /F 10 Tf 10 10 Td (secret) Tj ET ";
        let cover = b"0 g 5 5 40 20 re f";
        for setup in [
            b"q 70 70 5 5 re W n ".as_slice(),
            b"q 0 0 m 100 0 l 0 100 l h W n ",
            b"q 1 1 -1 1 0 0 cm ",
            b"q /Multiply gs /Opaque gs ",
            b"q /Soft gs /Opaque gs ",
            b"q /Overprint gs ",
            b"q /AlmostOpaque gs ",
            b"q /Missing gs /Opaque gs ",
            b"q /OC /Unknown BDC ",
        ] {
            let input = [prefix.as_slice(), setup, cover, b" Q"].concat();
            let document = hidden_text_fixture(&input, b"", &[127; 4], b"")?;
            assert!(
                !analyze_hidden_text(&document)?
                    .iter()
                    .any(|finding| finding.mechanism == HiddenTextMechanism::CoveredByOpaqueFill),
                "{setup:?}"
            );
        }
        let input = [prefix.as_slice(), cover].concat();
        let mut document = hidden_text_fixture(&input, b"", &[127; 4], b"")?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].category,
            HiddenTextCategory::LikelyRedactionLeak
        );
        let pages = document.page_handles()?;
        assert_eq!(
            prune_physically_hidden_text(&mut document, &pages, None)?
                .stats
                .removed,
            0
        );
        let mut policy = HiddenTextPolicy::default();
        policy
            .remove_categories
            .insert(HiddenTextCategory::LikelyRedactionLeak);
        assert_eq!(
            apply_hidden_text_policy(&mut document, &pages, &policy)?.removed,
            1
        );
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        assert!(
            !page_content(&output, output.page_handles()?[0])?
                .windows(6)
                .any(|window| window == b"secret")
        );
        Ok(())
    }

    #[test]
    fn diagonal_removal_preserves_persistent_text_state_and_quote_effects() -> Result<()> {
        let input = b"BT /F 48 Tf 3 Tc 8 Tw 0 Tr 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (DRAFT) Tj 2 4 (STAMP) \" ET BT 1 0 0 1 10 10 Tm (visible) Tj ET";
        let mut document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
        let pages = document.page_handles()?;
        let stats = remove_large_diagonal_text(&mut document, &pages)?;
        assert_eq!(stats.removed, 1);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let rewritten = page_content(&output, output.page_handles()?[0])?;
        assert_eq!(rewritten.as_slice(), b"BT /F 48 Tf 3 Tc 8 Tw 0 Tr 0.707106 0.707106 -0.707106 0.707106 0 0 Tm   2 4 () \" ET BT 1 0 0 1 10 10 Tm (visible) Tj ET");
        Ok(())
    }

    #[test]
    fn diagonal_removal_keeps_text_clipping_and_mixed_objects() -> Result<()> {
        for input in [
            b"BT /F 48 Tf 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (DRAFT) Tj 4 Tr (clip) Tj ET 0 0 100 100 re f".as_slice(),
            b"BT /F 48 Tf 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (DRAFT) Tj 1 0 0 1 0 0 Tm (visible) Tj ET",
            b"BT /Missing 48 Tf 0.707106 0.707106 -0.707106 0.707106 0 0 Tm (DRAFT) Tj ET",
        ] {
            let mut document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
            let pages = document.page_handles()?;
            assert_eq!(remove_large_diagonal_text(&mut document, &pages)?.removed, 0);
            assert_eq!(page_content(&document, pages[0])?.as_slice(), input);
        }
        Ok(())
    }

    #[test]
    fn atomic_text_groups_propagate_liveness_to_independent_members() -> Result<()> {
        let input = b"BT (a) Tj 1 0 0 1 0 0 Tm (b) Tj (visible) Tj ET";
        let mut spans = Vec::new();
        assert!(!crate::content_stream::visit_instructions(
            input,
            |instruction| {
                if &instruction.operator[..] == b"Tj" {
                    spans.push(instruction.span().start);
                }
                Ok(())
            }
        )?);
        assert_eq!(spans.len(), 3);
        let individual = plan_text_edits(
            input,
            &BTreeMap::from([(spans[0], spans[0]), (spans[1], spans[1])]),
        )?;
        assert_eq!(individual.groups_removed, 1);
        assert_eq!(
            apply_content_edits(input, individual.edits)?,
            b"BT   1 0 0 1 0 0 Tm (b) Tj (visible) Tj ET"
        );
        let grouped = plan_text_edits(input, &BTreeMap::from([(spans[0], 0), (spans[1], 0)]))?;
        assert_eq!(grouped.groups_removed, 0);
        assert_eq!(grouped.edits, []);
        Ok(())
    }

    #[test]
    fn masked_page_image_still_protects_possible_ocr_layer() -> Result<()> {
        let input = b"q 100 0 0 100 0 0 cm /Im Do Q BT /F 10 Tf 10 10 Td /Zero gs (one) Tj 1 0 0 1 10 30 Tm (two) Tj 1 0 0 1 10 50 Tm (three) Tj ET";
        let mut document = hidden_text_fixture(input, b"/Mask [0 0]", &[127; 4], b"")?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 3);
        assert!(
            findings
                .iter()
                .all(|finding| finding.category == HiddenTextCategory::OcrOverlay)
        );
        let pages = document.page_handles()?;
        assert_eq!(
            prune_physically_hidden_text(&mut document, &pages, None)?
                .stats
                .removed,
            0
        );
        assert_eq!(page_content(&document, pages[0])?.as_slice(), input);
        Ok(())
    }

    fn outline_bounds(finding: &HiddenTextFinding) -> Result<PageRect> {
        assert_eq!(
            finding.bounds_kind,
            Some(HiddenTextBoundsKind::GlyphOutline)
        );
        finding
            .bounds
            .ok_or_else(|| crate::Error::Invalid("missing outline bounds".into()))
    }

    fn assert_translation(first: PageRect, second: PageRect, dx: f64, dy: f64) {
        for (actual, expected) in [
            (second.x0 - first.x0, dx),
            (second.x1 - first.x1, dx),
            (second.y0 - first.y0, dy),
            (second.y1 - first.y1, dy),
        ] {
            assert!((actual - expected).abs() < 1e-8, "{actual} != {expected}");
        }
    }

    #[test]
    fn tj_adjustments_preserve_diagnostic_position_without_inflating_paint_bounds() -> Result<()> {
        let input = b"BT /F 10 Tf 10 10 Td /Zero gs [-1000 (a) -2000] TJ [-1000] TJ (a) Tj ET";
        let document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 2);
        let first = outline_bounds(&findings[0])?;
        let second = outline_bounds(&findings[1])?;
        assert!(first.x0 >= 20.0 && first.x1 <= 26.0);
        // Helvetica 'a' has a 556-unit advance, plus 20 and 10 point
        // trailing/numeric-only adjustments. No adjustment adds to ink.
        assert_translation(first, second, 35.56, 0.0);
        Ok(())
    }

    fn cid_text_pdf(
        content: &[u8],
        encoding: &[u8],
        widths: &[u8],
        unicode: &[u8],
    ) -> Result<crate::test_support::ClassicPdfBuilder> {
        use crate::test_support::ClassicPdfBuilder;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F 5 0 R /Simple 9 0 R >> >> >>")?;
        pdf.stream(4, b"", content)?;
        let font = [
            b"<< /Type /Font /Subtype /Type0 /BaseFont /Example /DescendantFonts [6 0 R] /ToUnicode 7 0 R /Encoding ".as_slice(),
            encoding,
            b" >>",
        ].concat();
        pdf.object(5, &font)?;
        let descendant = [
            b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Example /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> ".as_slice(),
            widths,
            b" >>",
        ].concat();
        pdf.object(6, &descendant)?;
        pdf.stream(7, b"", unicode)?;
        pdf.object(9, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")?;
        Ok(pdf)
    }

    fn assert_text_bounds(finding: &HiddenTextFinding, expected: [f64; 4]) -> Result<()> {
        let bounds = finding
            .bounds
            .ok_or_else(|| crate::Error::Invalid("missing diagnostic text bounds".into()))?;
        for (actual, expected) in [bounds.x0, bounds.y0, bounds.x1, bounds.y1]
            .into_iter()
            .zip(expected)
        {
            assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
        }
        Ok(())
    }

    #[test]
    fn vertical_cid_metrics_and_tj_follow_the_writing_axis() -> Result<()> {
        let pdf = cid_text_pdf(
            b"BT /F 10 Tf 50 Tz 2 Tc 9 Tw 3 Ts 1 0 0 1 40 80 Tm 3 Tr [-100 <0001> 200] TJ [300] TJ <0002> Tj <0003> Tj ET",
            b"/Identity-V",
            b"/DW2 [900 -1100] /W [1 [600 800] 3 100000 400] /W2 [1 [-750 300 700] 2 2 -500 400 600]",
            b"1 beginbfrange <0001> <0002> <004100420043> endbfrange 1 beginbfchar <0003> <03A9> endbfchar",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 3);
        assert_eq!(
            findings[0].bounds_kind,
            Some(HiddenTextBoundsKind::MetricEstimate)
        );
        assert_eq!(findings[0].text, "ABC");
        assert_eq!(findings[1].text, "ABD");
        assert_eq!(findings[2].text, "Ω");
        assert_text_bounds(&findings[0], [38.5, 74.5, 41.5, 86.0])?;
        assert_text_bounds(&findings[1], [38.0, 65.0, 42.0, 76.5])?;
        assert_text_bounds(&findings[2], [39.0, 59.0, 41.0, 70.5])?;
        Ok(())
    }

    #[test]
    fn nonidentity_cmap_uses_cids_not_unicode_key_lengths_and_retains_large_ranges() -> Result<()> {
        let mut pdf = cid_text_pdf(
            b"BT /F 10 Tf 1 0 0 1 10 50 Tm 3 Tr <41418140> Tj <42> Tj ET",
            b"8 0 R",
            b"/W [65536 200000 200 80000 [600] 2 [700]]",
            b"4 beginbfchar <41> <0041> <4141> <0058> <8140> <03A9> <42> <0042> endbfchar",
        )?;
        pdf.stream(
            8,
            b"/UseCMap 10 0 R",
            b"/CMapName /Child def /Parent usecmap 1 begincidchar <41> 80000 endcidchar",
        )?;
        pdf.stream(10, b"/CMapName /Parent", b"/CMapName /Parent def /WMode 0 def 2 begincodespacerange <00> <7F> <8100> <81FF> endcodespacerange 2 begincidchar <8140> 2 <42> 200000 endcidchar")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].text, "AAΩ");
        assert_eq!(findings[1].text, "B");
        assert_text_bounds(&findings[0], [10.0, 47.5, 29.0, 59.0])?;
        assert_text_bounds(&findings[1], [29.0, 47.5, 31.0, 59.0])?;
        Ok(())
    }

    #[test]
    fn unresolved_character_position_stays_unknown_until_text_reset() -> Result<()> {
        let mut pdf = cid_text_pdf(
            b"BT /F 10 Tf 1 0 0 1 10 50 Tm 3 Tr <ff> Tj /Simple 10 Tf (a) Tj 1 0 0 1 20 60 Tm (b) Tj ET",
            b"8 0 R",
            b"/DW 500",
            b"1 beginbfchar <41> <0041> endbfchar",
        )?;
        pdf.stream(8, b"", b"1 begincidchar <41> 1 endcidchar")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[0].bounds, None);
        assert_eq!(findings[1].bounds, None);
        let bounds = outline_bounds(&findings[2])?;
        assert!(bounds.x0 >= 20.0 && bounds.x1 <= 26.0 && bounds.y0 >= 59.0 && bounds.y1 <= 70.0);
        Ok(())
    }

    #[test]
    fn horizontal_spacing_and_graphics_restore_reinstate_text_and_line_matrices() -> Result<()> {
        let document = hidden_text_fixture(
            b"BT /F 10 Tf 1 0 0 1 10 50 Tm 3 Tr 4 Tc q (a) Tj 1 0 0 1 60 70 Tm (a) Tj Q (a) Tj (a) Tj 12 TL T* (a) Tj ET",
            b"", &[127; 4], b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 5);
        let first = outline_bounds(&findings[0])?;
        assert_translation(first, outline_bounds(&findings[1])?, 50.0, 20.0);
        assert_translation(first, outline_bounds(&findings[2])?, 0.0, 0.0);
        assert_translation(first, outline_bounds(&findings[3])?, 9.56, 0.0);
        assert_translation(first, outline_bounds(&findings[4])?, 0.0, -12.0);
        assert!(first.x1 - first.x0 < 5.56);
        Ok(())
    }

    fn type3_text_fixture(content: &[u8]) -> Result<EditDocument> {
        let mut pdf = crate::test_support::ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /T 5 0 R /F 8 0 R >> /ExtGState << /Zero 9 0 R /Opaque 10 0 R >> >> >>")?;
        pdf.stream(4, b"", content)?;
        pdf.object(5, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 7 11] /FontMatrix [0.125 0 0 0.125 0 0] /FirstChar 65 /LastChar 66 /Widths [7 9] /Encoding << /Differences [65 /A /B] >> /CharProcs << /A 6 0 R /B 7 0 R >> /Resources << /ExtGState << /Opaque 10 0 R >> >> >>")?;
        pdf.stream(6, b"", b"7 0 0 0 7 11 d1 0 0 7 11 re f")?;
        pdf.stream(7, b"", b"9 0 d0 /Opaque gs 0 0 7 11 re f")?;
        pdf.object(8, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")?;
        pdf.object(9, b"<< /ca 0 /CA 0 >>")?;
        pdf.object(10, b"<< /ca 1 /CA 1 >>")?;
        EditDocument::from_bytes(pdf.finish(1)?)
    }

    #[test]
    fn type3_programs_do_not_inherit_ordinary_text_visibility_rules() -> Result<()> {
        for mode in [0, 1, 2, 4, 5, 6, 7] {
            let input = format!("BT /T 10 Tf {mode} Tr 10 20 Td /Zero gs (B) Tj ET");
            let document = type3_text_fixture(input.as_bytes())?;
            assert!(analyze_hidden_text(&document)?.is_empty(), "{mode}");
        }
        let document = type3_text_fixture(b"BT /T 10 Tf 3 Tr 10 20 Td (AB) Tj ET")?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].mechanism,
            HiddenTextMechanism::RenderingModeInvisible
        );
        assert_eq!(findings[0].text, "AB");
        assert_eq!(findings[0].bounds, None);
        assert_eq!(findings[0].bounds_kind, None);
        Ok(())
    }

    #[test]
    fn type3_font_matrix_advances_surviving_outline_text_without_fake_bounds() -> Result<()> {
        let document = type3_text_fixture(
            b"BT /F 10 Tf 3 Tr 1 0 0 1 20 30 Tm (a) Tj 1 0 0 1 20 30 Tm /T 10 Tf 3 Tc 50 Tz [(AB) -200] TJ /F 10 Tf 0 Tc 100 Tz (a) Tj ET",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[1].text, "AB");
        assert_eq!(findings[1].bounds, None);
        // Type3 widths 7 and 9 in a 0.125-scale font, at 10 points,
        // two 3pt spacings and a 2pt TJ adjustment, all at 50% Tz.
        assert_translation(
            outline_bounds(&findings[0])?,
            outline_bounds(&findings[2])?,
            14.0,
            0.0,
        );
        Ok(())
    }

    #[test]
    fn type3_clip_modes_do_not_clip_later_outline_text() -> Result<()> {
        let document = type3_text_fixture(
            b"BT /T 10 Tf 7 Tr 10 20 Td (A) Tj ET BT /F 10 Tf 0 Tr 80 80 Td (a) Tj ET",
        )?;
        assert!(analyze_hidden_text(&document)?.is_empty());
        Ok(())
    }

    #[test]
    fn actual_glyph_bounds_follow_current_indirect_and_direct_font_bindings() -> Result<()> {
        use crate::ObjectId;
        let mut pdf = crate::test_support::ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /Font << /F 5 0 R >> >> >>")?;
        pdf.stream(
            4,
            b"",
            b"BT /F 10 Tf 1 0 0 1 10 50 Tm 3 Tr (i) Tj (i) Tj ET",
        )?;
        pdf.object(
            5,
            b"<< /Type /Font /Subtype /Type1 /BaseFont 8 0 R /Encoding /WinAnsiEncoding >>",
        )?;
        pdf.object(8, b"/Helvetica")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let original = analyze_hidden_text(&document)?;
        let first = outline_bounds(&original[0])?;
        assert_translation(first, outline_bounds(&original[1])?, 2.22, 0.0);

        // Change only a font dependency in the editable graph. Rendering the
        // original source dictionary would keep the old Helvetica advance.
        *document.edit_object(ObjectId::new(8, 0))? = OwnedObject::Name(b"Courier".to_vec());
        let updated = analyze_hidden_text(&document)?;
        let first = outline_bounds(&updated[0])?;
        assert_translation(first, outline_bounds(&updated[1])?, 6.0, 0.0);
        let reparsed = EditDocument::from_bytes(document.write_compact()?)?;
        let round_trip = analyze_hidden_text(&reparsed)?;
        assert_eq!(updated[0].bounds, round_trip[0].bounds);
        assert_eq!(updated[1].bounds, round_trip[1].bounds);

        // A direct binding is not assigned a source object identifier. It
        // must still use the same current-graph font path.
        let mut direct = document.source().materialize(ObjectId::new(5, 0))?;
        direct
            .as_dictionary_mut()
            .ok_or_else(|| crate::Error::Invalid("fixture font missing dictionary".into()))?
            .insert(
                b"BaseFont".to_vec(),
                OwnedObject::Name(b"Helvetica".to_vec()),
            );
        let page = document.page_handles()?[0];
        let CowObjectHandle::Existing(page_id) = page else {
            return Err(crate::Error::Invalid(
                "fixture page is not a source object".into(),
            ));
        };
        let page_dict = document
            .edit_object(page_id)?
            .as_dictionary_mut()
            .ok_or_else(|| crate::Error::Invalid("fixture page missing dictionary".into()))?;
        let fonts = page_dict
            .get_mut(b"Resources".as_slice())
            .and_then(OwnedObject::as_dictionary_mut)
            .and_then(|resources| resources.get_mut(b"Font".as_slice()))
            .and_then(OwnedObject::as_dictionary_mut)
            .ok_or_else(|| crate::Error::Invalid("fixture font map missing dictionary".into()))?;
        fonts.insert(b"F".to_vec(), direct);
        let direct = analyze_hidden_text(&document)?;
        let first = outline_bounds(&direct[0])?;
        assert_translation(first, outline_bounds(&direct[1])?, 2.22, 0.0);
        assert_eq!(direct[0].bounds, original[0].bounds);
        Ok(())
    }

    #[test]
    fn rotated_glyph_bounds_follow_curves_and_spaces_have_no_ink() -> Result<()> {
        let document = hidden_text_fixture(
            b"BT /F 20 Tf 3 Tr 1 0 0 1 30 30 Tm (O) Tj 0.7071067811865476 0.7071067811865476 -0.7071067811865476 0.7071067811865476 60 60 Tm (O) Tj 1 0 0 1 10 50 Tm ( ) Tj (i) Tj 1 0 0 1 10 50 Tm (i) Tj ET",
            b"", &[127; 4], b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 5);
        let unrotated = outline_bounds(&findings[0])?;
        let rotated = outline_bounds(&findings[1])?;
        let corner_width = ((unrotated.x1 - unrotated.x0) + (unrotated.y1 - unrotated.y0))
            * std::f64::consts::FRAC_1_SQRT_2;
        assert!(rotated.x1 - rotated.x0 < corner_width - 0.5);
        assert!(rotated.y1 - rotated.y0 < corner_width - 0.5);
        assert_eq!(findings[2].bounds, None);
        assert_eq!(findings[2].bounds_kind, None);
        assert_translation(
            outline_bounds(&findings[4])?,
            outline_bounds(&findings[3])?,
            5.56,
            0.0,
        );
        Ok(())
    }

    #[test]
    fn stroke_coverage_requires_the_entire_transformed_stroke_envelope() -> Result<()> {
        for (setup, cover, expected) in [
            (b"10 w 1 j ".as_slice(), b"10 49 6 9 re f".as_slice(), false),
            (b"10 w 1 j ", b"0 35 40 30 re f", true),
            (b"0 w ", b"0 0 100 100 re f", false),
            (b"10 w 2 J 0 j 4 M ", b"0 20 60 60 re f", false),
            (b"10 w 2 J 0 j 4 M ", b"0 0 100 100 re f", false),
            (b"1 w 1 j [2 3] 1 d ", b"0 35 40 30 re f", true),
        ] {
            let input = [
                b"q ".as_slice(),
                setup,
                b"BT /F 10 Tf 1 0 0 1 10 50 Tm 1 Tr (a) Tj ET Q 0 g ",
                cover,
            ]
            .concat();
            let document = hidden_text_fixture(&input, b"", &[127; 4], b"")?;
            let findings = analyze_hidden_text(&document)?;
            assert_eq!(
                findings
                    .iter()
                    .any(|finding| finding.mechanism == HiddenTextMechanism::CoveredByOpaqueFill),
                expected,
                "{setup:?} {cover:?}"
            );
            if expected {
                assert_eq!(
                    findings[0].bounds_kind,
                    Some(HiddenTextBoundsKind::StrokeEnvelope)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn affine_stroke_envelope_uses_ctm_and_restores_join_and_width() -> Result<()> {
        let input = b"q 2 1 -1 3 40 30 cm 2 w 1 j BT /F 10 Tf 1 0 0 1 0 0 Tm 3 Tr (a) Tj ET q 4 w 2 J 0 j 3 M BT 1 0 0 1 0 0 Tm 1 Tr (a) Tj ET Q BT 1 0 0 1 0 0 Tm 1 Tr (a) Tj ET Q 0 g 0 0 100 100 re f";
        let document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 3);
        let fill = outline_bounds(&findings[0])?;
        for (finding, radius) in findings[1..].iter().zip([6.0_f64, 1.0]) {
            assert_eq!(
                finding.bounds_kind,
                Some(HiddenTextBoundsKind::StrokeEnvelope)
            );
            let bounds = finding
                .bounds
                .ok_or_else(|| crate::Error::Invalid("missing stroke envelope".into()))?;
            let dx = radius * 2.0_f64.hypot(-1.0);
            let dy = radius * 1.0_f64.hypot(3.0);
            for (actual, expected) in [
                (bounds.x0, fill.x0 - dx),
                (bounds.x1, fill.x1 + dx),
                (bounds.y0, fill.y0 - dy),
                (bounds.y1, fill.y1 + dy),
            ] {
                assert!((actual - expected).abs() < 1e-8, "{actual} != {expected}");
            }
        }
        Ok(())
    }

    #[test]
    fn stroke_extgstate_parameters_and_graphics_restore_are_respected() -> Result<()> {
        let input = b"q 2 w 1 j /Wide gs BT /F 10 Tf 1 0 0 1 30 50 Tm 1 Tr (a) Tj ET Q 0 g 25 45 15 15 re f 0 0 100 100 re f";
        let mut document = hidden_text_fixture(input, b"", &[127; 4], b"")?;
        let page = document.page_handles()?[0];
        let CowObjectHandle::Existing(id) = page else {
            return Err(crate::Error::Invalid("fixture page is not indirect".into()));
        };
        let states = document
            .edit_object(id)?
            .as_dictionary_mut()
            .and_then(|dict| dict.get_mut(b"Resources".as_slice()))
            .and_then(OwnedObject::as_dictionary_mut)
            .and_then(|dict| dict.get_mut(b"ExtGState".as_slice()))
            .and_then(OwnedObject::as_dictionary_mut)
            .ok_or_else(|| crate::Error::Invalid("fixture ExtGState map missing".into()))?;
        states.insert(
            b"Wide".to_vec(),
            OwnedObject::Dictionary(OwnedDictionary::from([
                (b"LW".to_vec(), OwnedObject::Integer(20)),
                (b"LJ".to_vec(), OwnedObject::Integer(1)),
            ])),
        );
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].bounds_kind,
            Some(HiddenTextBoundsKind::StrokeEnvelope)
        );
        // Only the second large rectangle covers the stroke, not the small
        // redaction-like first rectangle. The large cover is not a leak.
        assert_eq!(findings[0].category, HiddenTextCategory::OtherInvisible);
        Ok(())
    }

    #[test]
    fn singular_text_matrix_does_not_hide_a_painted_stroke() -> Result<()> {
        for (setup, mode, expected) in [
            (b"".as_slice(), 1, None),
            (b"", 2, None),
            (b"", 0, Some(HiddenTextMechanism::DegenerateTransform)),
            (b"/Zero gs", 1, Some(HiddenTextMechanism::ZeroOpacity)),
        ] {
            let input = [
                b"1 w 1 j ".as_slice(),
                setup,
                format!(" BT /F 10 Tf 0 Tz 1 0 0 1 30 50 Tm {mode} Tr (a) Tj ET").as_bytes(),
            ]
            .concat();
            let document = hidden_text_fixture(&input, b"", &[127; 4], b"")?;
            let findings = analyze_hidden_text(&document)?;
            assert_eq!(findings.first().map(|finding| finding.mechanism), expected);
        }
        let document = hidden_text_fixture(
            b"1 w 1 j BT /F 10 Tf 0 Tz 1 0 0 1 30 50 Tm 1 Tr (a) Tj ET 0 g 25 45 10 20 re f",
            b"",
            &[127; 4],
            b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].mechanism,
            HiddenTextMechanism::CoveredByOpaqueFill
        );
        assert_eq!(
            findings[0].bounds_kind,
            Some(HiddenTextBoundsKind::StrokeEnvelope)
        );
        let bounds = findings[0]
            .bounds
            .ok_or_else(|| crate::Error::Invalid("missing stroke envelope".into()))?;
        assert!((bounds.x1 - bounds.x0 - 1.0).abs() < 1e-8);
        Ok(())
    }

    #[test]
    fn text_clipping_applies_union_at_end_text_and_is_restored_by_q() -> Result<()> {
        let document = hidden_text_fixture(
            b"q BT /F 10 Tf 4 Tr 1 0 0 1 10 20 Tm (a) Tj 1 0 0 1 70 60 Tm (a) Tj ET BT 0 Tr 1 0 0 1 70 60 Tm (a) Tj 1 0 0 1 90 90 Tm (outside) Tj ET Q BT 0 Tr 1 0 0 1 90 90 Tm (a) Tj ET",
            b"", &[127; 4], b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].text, "outside");
        assert_eq!(findings[0].mechanism, HiddenTextMechanism::ClippedOut);
        Ok(())
    }

    #[test]
    fn ordinary_text_graphics_save_does_not_invalidate_cover_evidence() -> Result<()> {
        let document = hidden_text_fixture(
            b"BT /F 10 Tf 10 20 Td q (a) Tj Q ET 0 g 5 15 20 20 re f",
            b"",
            &[127; 4],
            b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].mechanism,
            HiddenTextMechanism::CoveredByOpaqueFill
        );
        Ok(())
    }

    #[test]
    fn incomplete_or_empty_text_clips_do_not_invent_exclusion() -> Result<()> {
        for clip in [
            b"BT /F 10 Tf 7 Tr 10 20 Td ( ) Tj ET".as_slice(),
            b"BT /Missing 10 Tf 7 Tr 10 20 Td (a) Tj ET",
            b"BT /F 10 Tf 7 Tr q 10 20 Td (a) Tj Q ET",
        ] {
            let input = [clip, b" BT /F 10 Tf 0 Tr 80 80 Td (a) Tj ET"].concat();
            let document = hidden_text_fixture(&input, b"", &[127; 4], b"")?;
            assert!(
                !analyze_hidden_text(&document)?
                    .iter()
                    .any(|finding| finding.mechanism == HiddenTextMechanism::ClippedOut),
                "{clip:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn empty_invisible_shows_do_not_create_findings_or_ocr_evidence() -> Result<()> {
        let document = hidden_text_fixture(
            b"q 100 0 0 100 0 0 cm /Im Do Q BT /F 10 Tf 10 50 Td 3 Tr () Tj [() -500 ()] TJ (a) Tj ET",
            b"", &[127; 4], b"",
        )?;
        let findings = analyze_hidden_text(&document)?;
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].text, "a");
        assert_eq!(findings[0].category, HiddenTextCategory::OtherInvisible);
        let bounds = outline_bounds(&findings[0])?;
        assert!(bounds.x0 >= 15.0 && bounds.x1 < 22.0);
        Ok(())
    }

    #[test]
    fn image_cover_diagnostics_require_complete_unmasked_samples() -> Result<()> {
        let input = b"BT /F 10 Tf 10 10 Td (secret) Tj ET q 100 0 0 100 0 0 cm /Im Do Q";
        let encoded = crate::stream_codec::encode_flate(&[127; 4], crate::FlateLevel::SIZE)?;
        for (extra, bytes, expected) in [
            (b"".as_slice(), &[127; 4][..], true),
            (b"/Filter /FlateDecode", encoded.as_slice(), true),
            (b"", &[127; 3][..], false),
            (
                b"/Filter /FlateDecode",
                &encoded[..encoded.len() - 4],
                false,
            ),
            (b"/ImageMask true", &[127; 4][..], false),
            (
                b"/Filter /JPXDecode /SMaskInData 1",
                include_bytes!("../tests/fixtures/rgba-test.jp2").as_slice(),
                false,
            ),
        ] {
            let document = hidden_text_fixture(input, extra, bytes, b"")?;
            let findings = analyze_hidden_text(&document)?;
            assert_eq!(
                findings
                    .iter()
                    .any(|finding| finding.mechanism == HiddenTextMechanism::CoveredByImage),
                expected,
                "{extra:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn classifies_page_image_invisible_text_as_ocr_overlay() {
        let bounds = Rect::new(10.0, 10.0, 20.0, 20.0);
        let events = (0..3)
            .map(|index| {
                event(
                    &format!("ocr-{index}"),
                    index + 10,
                    bounds,
                    Some(HiddenTextMechanism::RenderingModeInvisible),
                )
            })
            .collect();
        let findings = finish_events(
            events,
            vec![PaintEvent {
                order: 1,
                bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
                kind: PaintKind::Image,
            }],
        );

        assert_eq!(findings.len(), 3);
        assert!(findings.iter().all(|finding| {
            finding.category == HiddenTextCategory::OcrOverlay
                && finding.suggested_action == HiddenTextAction::Keep
        }));
    }

    #[test]
    fn classifies_small_dark_cover_as_likely_redaction_leak() {
        let findings = finish_events(
            vec![event("secret", 1, Rect::new(10.0, 10.0, 20.0, 20.0), None)],
            vec![PaintEvent {
                order: 2,
                bounds: Rect::new(9.0, 9.0, 21.0, 21.0),
                kind: PaintKind::FillRect { dark: true },
            }],
        );

        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].mechanism,
            HiddenTextMechanism::CoveredByOpaqueFill
        );
        assert_eq!(
            findings[0].category,
            HiddenTextCategory::LikelyRedactionLeak
        );
        assert_eq!(findings[0].suggested_action, HiddenTextAction::Remove);
        assert!(findings[0].confidence >= 0.9);
    }

    #[test]
    fn does_not_call_large_dark_occlusion_a_redaction_leak() {
        let findings = finish_events(
            vec![event(
                "ambiguous",
                1,
                Rect::new(10.0, 10.0, 20.0, 20.0),
                None,
            )],
            vec![PaintEvent {
                order: 2,
                bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
                kind: PaintKind::FillRect { dark: true },
            }],
        );

        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].category, HiddenTextCategory::OtherInvisible);
        assert_eq!(findings[0].suggested_action, HiddenTextAction::Keep);
    }

    #[test]
    fn physical_prune_respects_ambiguous_occlusion_policy() {
        let ambiguous = finish_events(
            vec![event(
                "ambiguous",
                1,
                Rect::new(10.0, 10.0, 20.0, 20.0),
                None,
            )],
            vec![PaintEvent {
                order: 2,
                bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
                kind: PaintKind::FillRect { dark: true },
            }],
        );
        assert_eq!(ambiguous[0].suggested_action, HiddenTextAction::Keep);
        assert!(!should_prune_physically_hidden(&ambiguous[0]));

        let redaction = finish_events(
            vec![event("secret", 1, Rect::new(10.0, 10.0, 20.0, 20.0), None)],
            vec![PaintEvent {
                order: 2,
                bounds: Rect::new(9.0, 9.0, 21.0, 21.0),
                kind: PaintKind::FillRect { dark: true },
            }],
        );
        assert_eq!(redaction[0].suggested_action, HiddenTextAction::Remove);
        assert!(!should_prune_physically_hidden(&redaction[0]));

        let zero_opacity = finish_events(
            vec![event(
                "alpha-zero",
                1,
                Rect::new(10.0, 10.0, 20.0, 20.0),
                Some(HiddenTextMechanism::ZeroOpacity),
            )],
            Vec::new(),
        );
        assert!(should_prune_physically_hidden(&zero_opacity[0]));
    }

    #[test]
    fn keeps_accessibility_hidden_layer_and_outside_page_text() {
        let bounds = Rect::new(10.0, 10.0, 20.0, 20.0);
        let mut accessibility = event(
            "glyphs",
            1,
            bounds,
            Some(HiddenTextMechanism::RenderingModeInvisible),
        );
        accessibility.actual_text = Some("accessible replacement".to_owned());
        let findings = finish_events(
            vec![
                accessibility,
                event(
                    "layer",
                    2,
                    bounds,
                    Some(HiddenTextMechanism::OptionalContentHidden),
                ),
                event(
                    "outside",
                    3,
                    bounds,
                    Some(HiddenTextMechanism::OutsideCropBox),
                ),
            ],
            Vec::new(),
        );

        assert_eq!(findings[0].category, HiddenTextCategory::Accessibility);
        assert_eq!(findings[0].text, "accessible replacement");
        assert_eq!(findings[1].category, HiddenTextCategory::HiddenLayer);
        assert_eq!(findings[2].category, HiddenTextCategory::OutsidePage);
        assert!(
            findings
                .iter()
                .all(|finding| finding.suggested_action == HiddenTextAction::Keep)
        );
    }

    #[test]
    fn keeps_clipped_and_zero_opacity_text_when_semantics_are_uncertain() {
        let bounds = Rect::new(10.0, 10.0, 20.0, 20.0);
        let findings = finish_events(
            vec![
                event("clipped", 1, bounds, Some(HiddenTextMechanism::ClippedOut)),
                event(
                    "transparent",
                    2,
                    bounds,
                    Some(HiddenTextMechanism::ZeroOpacity),
                ),
            ],
            Vec::new(),
        );

        assert!(findings.iter().all(|finding| {
            finding.category == HiddenTextCategory::OtherInvisible
                && finding.suggested_action == HiddenTextAction::Keep
        }));
    }

    #[test]
    fn per_finding_override_wins_over_category_policy() {
        let finding = finish_events(
            vec![event("secret", 1, Rect::new(10.0, 10.0, 20.0, 20.0), None)],
            vec![PaintEvent {
                order: 2,
                bounds: Rect::new(9.0, 9.0, 21.0, 21.0),
                kind: PaintKind::FillRect { dark: true },
            }],
        )
        .remove(0);

        let mut policy = HiddenTextPolicy::default();
        policy
            .remove_categories
            .insert(HiddenTextCategory::LikelyRedactionLeak);
        assert_eq!(policy.action_for(&finding), HiddenTextAction::Remove);

        policy
            .overrides
            .insert(finding.id.clone(), HiddenTextAction::Keep);
        assert_eq!(policy.action_for(&finding), HiddenTextAction::Keep);

        policy
            .remove_categories
            .remove(&HiddenTextCategory::LikelyRedactionLeak);
        policy
            .overrides
            .insert(finding.id.clone(), HiddenTextAction::Remove);
        assert_eq!(policy.action_for(&finding), HiddenTextAction::Remove);
    }
}

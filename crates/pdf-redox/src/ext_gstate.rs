//! Shared parsing of the graphics-state facts used by content transforms.

use crate::{
    EditDocument, OwnedDictionary, OwnedObject, Result,
    content::{resolved_bool_value, resolved_dictionary, resolved_number_value},
};
use std::collections::BTreeMap;

const STENCIL_RASTER_SUPPORTED_KEYS: &[&[u8]] = &[
    b"Type", b"CA", b"ca", b"BM", b"SMask", b"OP", b"op", b"OPM", b"AIS", b"SA",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintAlpha {
    Zero,
    Opaque,
    Other,
}

impl PaintAlpha {
    pub const fn is_opaque(self) -> bool {
        matches!(self, Self::Opaque)
    }
}

/// A missing graphics-state key leaves the previous parameter unchanged;
/// an invalid present key cannot supply geometric evidence.
#[derive(Debug, Clone, Copy, Default)]
enum ParameterPatch<T> {
    #[default]
    Unchanged,
    Value(T),
    Unknown,
}

impl<T: Copy> ParameterPatch<T> {
    fn apply(self, parameter: &mut Option<T>) {
        match self {
            Self::Unchanged => {}
            Self::Value(value) => *parameter = Some(value),
            Self::Unknown => *parameter = None,
        }
    }

    fn from_optional(value: Option<T>) -> Self {
        value.map_or(Self::Unknown, Self::Value)
    }
}

/// Geometry-affecting parameters of an ExtGState, independent of the
/// narrower supported-key set used by stencil rasterization.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StrokePatch {
    width: ParameterPatch<f64>,
    miter: ParameterPatch<f64>,
    cap: ParameterPatch<f64>,
    join: ParameterPatch<f64>,
    adjust: ParameterPatch<bool>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StrokeGeometry {
    width: Option<f64>,
    miter: Option<f64>,
    cap: Option<f64>,
    join: Option<f64>,
    adjust: Option<bool>,
}

impl Default for StrokeGeometry {
    fn default() -> Self {
        Self {
            width: Some(1.0),
            miter: Some(10.0),
            cap: Some(0.0),
            join: Some(0.0),
            adjust: Some(false),
        }
    }
}

fn valid_width(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

fn valid_miter(value: f64) -> bool {
    value.is_finite() && value >= 1.0
}

fn valid_style(value: f64) -> bool {
    matches!(value, 0.0 | 1.0 | 2.0)
}

impl StrokeGeometry {
    pub(crate) fn apply_operator(&mut self, operator: &[u8], value: Option<f64>) {
        match operator {
            b"w" => self.width = value.filter(|&value| valid_width(value)),
            b"M" => self.miter = value.filter(|&value| valid_miter(value)),
            b"J" => self.cap = value.filter(|&value| valid_style(value)),
            b"j" => self.join = value.filter(|&value| valid_style(value)),
            _ => {}
        }
    }

    pub(crate) fn apply(&mut self, patch: StrokePatch) {
        patch.width.apply(&mut self.width);
        patch.miter.apply(&mut self.miter);
        patch.cap.apply(&mut self.cap);
        patch.join.apply(&mut self.join);
        patch.adjust.apply(&mut self.adjust);
    }

    pub(crate) const fn invalidate(&mut self) {
        *self = Self {
            width: None,
            miter: None,
            cap: None,
            join: None,
            adjust: None,
        };
    }

    /// Enclose the continuous PDF stroke in page space. Any point of a
    /// dashed or undashed stroke is within the cap/join radius of its
    /// centerline. The support function of that disk under an affine
    /// transform is the Euclidean norm of each row of its linear part.
    /// Hairlines and automatic stroke adjustment depend on device pixels.
    pub(crate) fn envelope(
        self,
        bounds: crate::geometry::Rect,
        ctm: crate::geometry::Matrix,
    ) -> Option<crate::geometry::Rect> {
        let width = self.width?;
        if width == 0.0 || self.adjust != Some(false) || !ctm.is_finite() {
            return None;
        }
        let cap = match self.cap {
            Some(0.0 | 1.0) => 1.0,
            _ => std::f64::consts::SQRT_2,
        };
        let join = match self.join {
            Some(1.0 | 2.0) => 1.0,
            _ => self.miter?,
        };
        let radius = width * 0.5 * cap.max(join);
        let x = radius * ctm.a.hypot(ctm.c);
        let y = radius * ctm.b.hypot(ctm.d);
        crate::geometry::Rect::try_from_corners(
            bounds.x0 - x,
            bounds.y0 - y,
            bounds.x1 + x,
            bounds.y1 + y,
        )
    }
}

fn stroke_number(
    document: &EditDocument,
    state: &OwnedDictionary,
    key: &[u8],
    valid: fn(f64) -> bool,
) -> Result<ParameterPatch<f64>> {
    let Some(value) = state.get(key) else {
        return Ok(ParameterPatch::Unchanged);
    };
    Ok(ParameterPatch::from_optional(
        resolved_number_value(document, crate::source::CurrentValue::Owned(value))?
            .filter(|&value| valid(value)),
    ))
}

impl StrokePatch {
    fn read(document: &EditDocument, state: &OwnedDictionary) -> Result<Self> {
        Ok(Self {
            width: stroke_number(document, state, b"LW", valid_width)?,
            miter: stroke_number(document, state, b"ML", valid_miter)?,
            cap: stroke_number(document, state, b"LC", valid_style)?,
            join: stroke_number(document, state, b"LJ", valid_style)?,
            adjust: match state.get(b"SA".as_slice()) {
                Some(value) => ParameterPatch::from_optional(resolved_bool_value(document, value)?),
                None => ParameterPatch::Unchanged,
            },
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExtGStateSemantics {
    pub stencil_raster_supported: bool,
    pub stroke_alpha: Option<PaintAlpha>,
    pub fill_alpha: Option<PaintAlpha>,
    pub font_override: bool,
    pub(crate) stroke: StrokePatch,
    pub normal_blend: Option<bool>,
    pub no_soft_mask: Option<bool>,
    pub stroke_overprint_disabled: Option<bool>,
    pub fill_overprint_disabled: Option<bool>,
}

fn paint_alpha(document: &EditDocument, value: Option<&OwnedObject>) -> Result<Option<PaintAlpha>> {
    let Some(value) = value else {
        return Ok(None);
    };
    Ok(Some(
        match resolved_number_value(document, crate::source::CurrentValue::Owned(value))? {
            Some(0.0) => PaintAlpha::Zero,
            Some(1.0) => PaintAlpha::Opaque,
            _ => PaintAlpha::Other,
        },
    ))
}

fn disabled_bool(document: &EditDocument, value: Option<&OwnedObject>) -> Result<Option<bool>> {
    let Some(value) = value else {
        return Ok(None);
    };
    Ok(Some(resolved_bool_value(document, value)? == Some(false)))
}

pub fn ext_gstate_semantics(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeMap<Vec<u8>, ExtGStateSemantics>> {
    let Some(states) = resolved_dictionary(document, resources.get(b"ExtGState".as_slice()))?
    else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (name, value) in states {
        let Some(state) = resolved_dictionary(document, Some(&value))? else {
            continue;
        };
        let normal_blend = match state.get(b"BM".as_slice()) {
            None => None,
            Some(value) => Some(matches!(
                document.resolve_owned_value(value)?,
                Some(OwnedObject::Name(name)) if name == b"Normal"
            )),
        };
        let no_soft_mask = match state.get(b"SMask".as_slice()) {
            None => None,
            Some(value) => Some(matches!(
                document.resolve_owned_value(value)?,
                Some(OwnedObject::Name(name)) if name == b"None"
            )),
        };
        let supported_keys = state
            .keys()
            .all(|key| STENCIL_RASTER_SUPPORTED_KEYS.contains(&key.as_slice()));
        let alpha_is_shape_safe = match state.get(b"AIS".as_slice()) {
            None => true,
            Some(value) => resolved_bool_value(document, value)? == Some(false),
        };
        // Stroke adjustment is a device-space rendering hint. Either boolean value is
        // acceptable when the caller is explicitly freezing vector paint into a raster;
        // reject only malformed/non-boolean values.
        let stroke_adjust_supported = match state.get(b"SA".as_slice()) {
            None => true,
            Some(value) => resolved_bool_value(document, value)?.is_some(),
        };
        out.insert(
            name,
            ExtGStateSemantics {
                stencil_raster_supported: supported_keys
                    && alpha_is_shape_safe
                    && stroke_adjust_supported,
                stroke_alpha: paint_alpha(document, state.get(b"CA".as_slice()))?,
                fill_alpha: paint_alpha(document, state.get(b"ca".as_slice()))?,
                font_override: state.contains_key(b"Font".as_slice()),
                stroke: StrokePatch::read(document, &state)?,
                normal_blend,
                no_soft_mask,
                stroke_overprint_disabled: disabled_bool(document, state.get(b"OP".as_slice()))?,
                fill_overprint_disabled: disabled_bool(document, state.get(b"op".as_slice()))?,
            },
        );
    }
    Ok(out)
}

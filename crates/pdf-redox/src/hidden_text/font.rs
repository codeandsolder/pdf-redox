//! Diagnostic text metrics from the current COS font and shared `CMap` parser.
//! The character encoding, Unicode map and CID widths are independent.

use super::TextState;
use crate::{
    EditDocument, OwnedDictionary, OwnedObject, Result,
    content::{resolved_dictionary, resolved_name, resolved_number_value},
    geometry::Rect,
    source::{CurrentValue, NumericValue},
};
use hayro_cmap::{BfString, CMap, CMapName, WritingMode};
use std::{collections::BTreeMap, sync::Arc};

const MAX_CMAP_DEPTH: usize = 16;

pub(super) fn cmap_source(name: CMapName<'_>) -> Option<&'static [u8]> {
    // Identity maps also occur as named bases of embedded CMaps.
    match name {
        CMapName::IdentityH => Some(b"/WMode 0 def 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 begincidrange <0000> <FFFF> 0 endcidrange"),
        CMapName::IdentityV => Some(b"/WMode 1 def 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 begincidrange <0000> <FFFF> 0 endcidrange"),
        other => hayro_cmap::load_embedded(other),
    }
}

fn program_mode(map: &CMap) -> Option<WritingMode> {
    map.metadata()
        .writing_mode
        .or_else(|| map.base().and_then(program_mode))
}

#[derive(Debug, Clone)]
struct FontCMap {
    map: CMap,
    base: Option<Box<Self>>,
    direction: Direction,
}

impl FontCMap {
    fn read(document: &EditDocument, value: CurrentValue<'_>) -> Result<Option<Self>> {
        Self::read_inherited(document, value, 0, &mut BTreeMap::new())
    }

    fn read_inherited(
        document: &EditDocument,
        value: CurrentValue<'_>,
        depth: usize,
        sources: &mut BTreeMap<Vec<u8>, Arc<[u8]>>,
    ) -> Result<Option<Self>> {
        if depth >= MAX_CMAP_DEPTH {
            return Ok(None);
        }
        let Some(value) = document.resolve_current_value(value)? else {
            return Ok(None);
        };
        let (map, base, explicit_mode) = if let Some(name) = value.name() {
            let name = CMapName::from_bytes(name);
            let map = match name {
                CMapName::IdentityH => Some(CMap::identity_h()),
                CMapName::IdentityV => Some(CMap::identity_v()),
                other => cmap_source(other).and_then(|data| CMap::parse(data, cmap_source)),
            };
            (map, None, None)
        } else if value.is_stream() {
            let Ok(data) = document.verified_lossless_stream_value(&value) else {
                return Ok(None);
            };
            let base = if let Some(base) = value.dictionary_entry(b"UseCMap") {
                let Some(base) = Self::read_inherited(document, base, depth + 1, sources)? else {
                    return Ok(None);
                };
                Some(Box::new(base))
            } else {
                None
            };
            let mode = if let Some(mode) = value.resolved_entry(document, b"WMode")? {
                match mode.number() {
                    Some(NumericValue::Integer(0)) => Some(WritingMode::Horizontal),
                    Some(NumericValue::Integer(1)) => Some(WritingMode::Vertical),
                    _ => return Ok(None),
                }
            } else {
                None
            };
            let map = CMap::parse(&data, |name| {
                sources
                    .get(name.to_bytes())
                    .map(AsRef::as_ref)
                    .or_else(|| cmap_source(name))
            });
            // A program-level usecmap can name a non-predefined map supplied
            // by its stream dictionary's UseCMap edge. Keep these decoded
            // sources only for the duration of this bounded resolution.
            if let Some(map) = &map {
                let name = value
                    .resolved_entry(document, b"CMapName")?
                    .and_then(|value| value.name().map(<[u8]>::to_vec));
                let program_name = map.metadata().name.as_ref();
                if name.is_some() || program_name.is_some() {
                    let bytes: Arc<[u8]> = data.into();
                    if let Some(name) = name {
                        sources.insert(name, Arc::clone(&bytes));
                    }
                    if let Some(name) = program_name {
                        sources.insert(name.clone(), bytes);
                    }
                }
            }
            (map, base, mode)
        } else {
            return Ok(None);
        };
        let Some(map) = map else {
            return Ok(None);
        };
        let direction = explicit_mode.or_else(|| program_mode(&map)).map_or_else(
            || {
                base.as_ref()
                    .map_or(Direction::Horizontal, |base| base.direction)
            },
            Direction::from,
        );
        Ok(Some(Self {
            map,
            base,
            direction,
        }))
    }

    fn cid(&self, code: u32, length: u8) -> Option<u32> {
        self.map
            .lookup_cid_code(code, length)
            .or_else(|| self.base.as_ref()?.cid(code, length))
    }

    fn unicode(&self, code: u32) -> Option<BfString> {
        self.map
            .lookup_bf_string(code)
            .or_else(|| self.base.as_ref()?.unicode(code))
    }

    // Match the rendering font's prefix lookup, not ToUnicode's key lengths.
    fn read_code(&self, bytes: &[u8]) -> Option<CharacterCode> {
        let mut code = 0;
        for (index, &byte) in bytes.iter().take(4).enumerate() {
            code = (code << 8) | u32::from(byte);
            let length = index + 1;
            if let Some(cid) = self.cid(code, u8::try_from(length).ok()?) {
                return Some(CharacterCode { code, cid, length });
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Horizontal,
    Vertical,
}

impl From<WritingMode> for Direction {
    fn from(mode: WritingMode) -> Self {
        match mode {
            WritingMode::Horizontal => Self::Horizontal,
            WritingMode::Vertical => Self::Vertical,
        }
    }
}

impl Direction {
    pub(super) const fn displacement(self, advance: f64) -> (f64, f64) {
        match self {
            Self::Horizontal => (advance, 0.0),
            Self::Vertical => (0.0, advance),
        }
    }

    pub(super) const fn advance_scale(self, text: &TextState) -> f64 {
        match self {
            Self::Horizontal => text.horizontal_scale / 100.0,
            Self::Vertical => 1.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
enum Encoding {
    #[default]
    Unknown,
    Simple,
    Cid(Box<FontCMap>),
}

#[derive(Clone, Copy)]
struct CharacterCode {
    code: u32,
    cid: u32,
    length: usize,
}

impl Encoding {
    fn direction(&self) -> Option<Direction> {
        match self {
            Self::Unknown => None,
            Self::Simple => Some(Direction::Horizontal),
            Self::Cid(map) => Some(map.direction),
        }
    }

    fn read_code(&self, bytes: &[u8]) -> Option<CharacterCode> {
        match self {
            Self::Unknown => None,
            Self::Simple => {
                let code = u32::from(*bytes.first()?);
                Some(CharacterCode {
                    code,
                    cid: code,
                    length: 1,
                })
            }
            Self::Cid(map) => map.read_code(bytes),
        }
    }
}

/// Nonoverlapping CID intervals, with the last definition taking precedence.
/// Never expand a CID range into one entry per code.
#[derive(Debug, Clone)]
struct WidthTable<const N: usize>(BTreeMap<u32, (u32, [f64; N])>);

impl<const N: usize> Default for WidthTable<N> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<const N: usize> WidthTable<N> {
    fn insert(&mut self, first: u32, last: u32, value: [f64; N]) {
        if let Some((&start, &(end, old))) = self.0.range(..first).next_back()
            && end >= first
        {
            self.0.insert(start, (first - 1, old));
            if end > last {
                self.0.insert(last + 1, (end, old));
            }
        }
        while let Some((&start, &(end, old))) = self.0.range(first..=last).next() {
            self.0.remove(&start);
            if end > last {
                self.0.insert(last + 1, (end, old));
            }
        }
        self.0.insert(first, (last, value));
    }

    fn get(&self, cid: u32) -> Option<[f64; N]> {
        let (_, &(end, value)) = self.0.range(..=cid).next_back()?;
        (cid <= end).then_some(value)
    }
}

fn resolved_array(
    document: &EditDocument,
    value: &OwnedObject,
) -> Result<Option<Vec<OwnedObject>>> {
    Ok(match document.resolve_owned_value(value)? {
        Some(OwnedObject::Array(values)) => Some(values.into_vec()),
        _ => None,
    })
}

fn integer(document: &EditDocument, value: &OwnedObject) -> Result<Option<u32>> {
    Ok(match document.resolve_owned_value_cow(value)?.as_deref() {
        Some(OwnedObject::Integer(value)) => u32::try_from(*value).ok(),
        _ => None,
    })
}

fn numbers<const N: usize>(
    document: &EditDocument,
    values: &[OwnedObject],
) -> Result<Option<[f64; N]>> {
    let Some(values) = values.get(..N) else {
        return Ok(None);
    };
    let mut out = [0.0; N];
    for (out, value) in out.iter_mut().zip(values) {
        let Some(value) = resolved_number_value(document, CurrentValue::Owned(value))?
            .filter(|value| value.is_finite())
        else {
            return Ok(None);
        };
        *out = value;
    }
    Ok(Some(out))
}

fn read_widths<const N: usize>(
    document: &EditDocument,
    value: &OwnedObject,
) -> Result<Option<WidthTable<N>>> {
    let Some(items) = resolved_array(document, value)? else {
        return Ok(None);
    };
    let mut table = WidthTable::default();
    let mut items = items.as_slice();
    while let Some((first, rest)) = items.split_first() {
        let (Some(first), Some((next, rest))) = (integer(document, first)?, rest.split_first())
        else {
            return Ok(None);
        };
        if let Some(array) = resolved_array(document, next)? {
            if !array.len().is_multiple_of(N) {
                return Ok(None);
            }
            for (offset, values) in array.as_chunks::<N>().0.iter().enumerate() {
                let Some(cid) = u32::try_from(offset)
                    .ok()
                    .and_then(|offset| first.checked_add(offset))
                else {
                    return Ok(None);
                };
                let Some(values) = numbers(document, values)? else {
                    return Ok(None);
                };
                table.insert(cid, cid, values);
            }
            items = rest;
        } else {
            let Some(last) = integer(document, next)?.filter(|last| *last >= first) else {
                return Ok(None);
            };
            let Some(values) = numbers(document, rest)? else {
                return Ok(None);
            };
            table.insert(first, last, values);
            items = &rest[N..];
        }
    }
    Ok(Some(table))
}

#[derive(Debug, Clone)]
struct CidMetrics {
    widths: WidthTable<1>,
    default_width: f64,
    vertical_widths: WidthTable<3>,
    default_vertical: [f64; 2],
}

impl CidMetrics {
    fn read(document: &EditDocument, descendant: &OwnedDictionary) -> Result<Option<Self>> {
        let default_width = match descendant.get(b"DW".as_slice()) {
            Some(value) => {
                let Some([width]) = numbers(document, std::slice::from_ref(value))? else {
                    return Ok(None);
                };
                width
            }
            None => 1000.0,
        };
        let default_vertical = if let Some(value) = descendant.get(b"DW2".as_slice()) {
            let Some(values) = resolved_array(document, value)? else {
                return Ok(None);
            };
            if values.len() != 2 {
                return Ok(None);
            }
            let Some(values) = numbers(document, &values)? else {
                return Ok(None);
            };
            values
        } else {
            [880.0, -1000.0]
        };
        let widths = if let Some(value) = descendant.get(b"W".as_slice()) {
            let Some(widths) = read_widths(document, value)? else {
                return Ok(None);
            };
            widths
        } else {
            WidthTable::default()
        };
        let vertical_widths = if let Some(value) = descendant.get(b"W2".as_slice()) {
            let Some(widths) = read_widths(document, value)? else {
                return Ok(None);
            };
            widths
        } else {
            WidthTable::default()
        };
        Ok(Some(Self {
            widths,
            default_width,
            vertical_widths,
            default_vertical,
        }))
    }

    fn width(&self, cid: u32) -> f64 {
        self.widths
            .get(cid)
            .map_or(self.default_width, |[width]| width)
    }

    fn vertical(&self, cid: u32) -> [f64; 3] {
        self.vertical_widths.get(cid).unwrap_or_else(|| {
            [
                self.default_vertical[1],
                self.width(cid) / 2.0,
                self.default_vertical[0],
            ]
        })
    }
}

#[derive(Debug, Clone, Default)]
enum Metrics {
    #[default]
    Unknown,
    Simple(WidthTable<1>),
    Cid(Box<CidMetrics>),
}

/// Type 3 glyphs are arbitrary graphics programs rather than outlines.
/// ISO 32000-1, 9.3.6: only rendering mode 3 affects Type 3 text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum FontPaint {
    #[default]
    Unknown,
    Outline,
    Type3,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FontInfo {
    encoding: Encoding,
    metrics: Metrics,
    unicode: Option<Box<FontCMap>>,
    pub(super) paint: FontPaint,
}

impl FontInfo {
    pub(super) fn read(document: &EditDocument, font: &OwnedDictionary) -> Result<Self> {
        let subtype = resolved_name(document, font.get(b"Subtype".as_slice()))?.unwrap_or_default();
        let paint = match subtype.as_slice() {
            b"Type1" | b"MMType1" | b"TrueType" | b"Type0" => FontPaint::Outline,
            b"Type3" => FontPaint::Type3,
            _ => FontPaint::Unknown,
        };
        let unicode = match font.get(b"ToUnicode".as_slice()) {
            Some(value) => FontCMap::read(document, CurrentValue::Owned(value))?.map(Box::new),
            None => None,
        };
        let (encoding, metrics) = if subtype == b"Type0" {
            let encoding = match font.get(b"Encoding".as_slice()) {
                Some(value) => FontCMap::read(document, CurrentValue::Owned(value))?
                    .map_or(Encoding::Unknown, |map| Encoding::Cid(Box::new(map))),
                None => Encoding::Unknown,
            };
            let metrics = if let Some(value) = font.get(b"DescendantFonts".as_slice())
                && let Some(descendants) = resolved_array(document, value)?
                && let Some(descendant) = descendants.first()
                && let Some(descendant) = resolved_dictionary(document, Some(descendant))?
                && let Some(cid) = CidMetrics::read(document, &descendant)?
            {
                Metrics::Cid(Box::new(cid))
            } else {
                Metrics::Unknown
            };
            (encoding, metrics)
        } else if paint == FontPaint::Type3 {
            // Renderer advances include FontMatrix. A fallback based only on
            // Widths would invent both position and ink geometry.
            (Encoding::Simple, Metrics::Unknown)
        } else if paint == FontPaint::Outline {
            let first = match font.get(b"FirstChar".as_slice()) {
                Some(value) => integer(document, value)?.unwrap_or(0),
                None => 0,
            };
            let mut widths = WidthTable::default();
            if let Some(value) = font.get(b"Widths".as_slice())
                && let Some(values) = resolved_array(document, value)?
            {
                for (offset, value) in values.iter().enumerate() {
                    if let Some([width]) = numbers(document, std::slice::from_ref(value))?
                        && let Some(code) = u32::try_from(offset)
                            .ok()
                            .and_then(|offset| first.checked_add(offset))
                    {
                        widths.insert(code, code, [width]);
                    }
                }
            }
            (Encoding::Simple, Metrics::Simple(widths))
        } else {
            (Encoding::Unknown, Metrics::Unknown)
        };
        Ok(Self {
            encoding,
            metrics,
            unicode,
            paint,
        })
    }

    pub(super) fn direction(&self) -> Option<Direction> {
        self.encoding.direction()
    }

    pub(super) fn renderer_code(&self, bytes: &[u8]) -> Option<(u32, usize)> {
        let code = self.encoding.read_code(bytes)?;
        if let Encoding::Cid(map) = &self.encoding {
            // Hayro's Font API subsequently maps the numeric code without its
            // original byte length and does not resolve dictionary-only
            // UseCMap edges. Use its outlines only when that lookup selects
            // the same CID as the independently resolved current encoding.
            let renderer_cid =
                (1..=4).find_map(|length| map.map.lookup_cid_code(code.code, length))?;
            if renderer_cid != code.cid {
                return None;
            }
        }
        Some((code.code, code.length))
    }

    pub(super) const fn metrics_known(&self) -> bool {
        !matches!(self.metrics, Metrics::Unknown)
    }

    pub(super) fn decode_mapped(&self, bytes: &[u8], output: &mut String) {
        if let Some(code) = self.encoding.read_code(bytes) {
            self.decode(code, output);
        }
    }

    fn decode(&self, code: CharacterCode, output: &mut String) {
        match self.unicode.as_ref().and_then(|map| map.unicode(code.code)) {
            Some(BfString::Char(ch)) => output.push(ch),
            Some(BfString::String(string)) => output.push_str(&string),
            None if matches!(self.encoding, Encoding::Simple) => {
                if let Some(ch) = char::from_u32(code.code)
                    && ch.is_ascii()
                    && (!ch.is_control() || matches!(ch, '\t' | '\n' | '\r'))
                {
                    output.push(ch);
                }
            }
            None => {}
        }
    }

    fn width(&self, cid: u32) -> Option<f64> {
        match &self.metrics {
            Metrics::Unknown => None,
            Metrics::Simple(widths) => Some(widths.get(cid).map_or(500.0, |[width]| width)),
            Metrics::Cid(metrics) => Some(metrics.width(cid)),
        }
    }

    fn glyph(&self, code: CharacterCode, text: &TextState, advance: f64) -> Option<(f64, Rect)> {
        let direction = self.direction()?;
        let width = self.width(code.cid)?;
        let scale = text.font_size / 1000.0;
        let size = text.font_size;
        let hscale = text.horizontal_scale / 100.0;
        let spacing = text.char_spacing
            + if code.length == 1 && code.code == 32 {
                text.word_spacing
            } else {
                0.0
            };
        let low = 0.25_f64.mul_add(-size, text.rise);
        let high = 0.9_f64.mul_add(size, text.rise);
        let (next, bounds) = match direction {
            Direction::Horizontal => {
                let end = width.mul_add(scale * hscale, advance);
                let next = spacing.mul_add(hscale, end);
                (next, Rect::try_from_corners(advance, low, end, high)?)
            }
            Direction::Vertical => {
                let Metrics::Cid(metrics) = &self.metrics else {
                    return None;
                };
                let [w, vx, vy] = metrics.vertical(code.cid);
                let x = -vx * scale * hscale;
                let y = (-vy).mul_add(scale, advance);
                let next = w.mul_add(scale, spacing) + advance;
                (
                    next,
                    Rect::try_from_corners(x, y + low, width.mul_add(scale * hscale, x), y + high)?,
                )
            }
        };
        next.is_finite().then_some((next, bounds))
    }

    pub(super) fn measure(&self, mut bytes: &[u8], text: &TextState, run: &mut TextRun) {
        while !bytes.is_empty() {
            let Some(code) = self.encoding.read_code(bytes) else {
                // A missing encoding or unmapped code is not evidence that
                // subsequent glyphs occupy a guessed horizontal position.
                run.complete = false;
                break;
            };
            self.decode(code, &mut run.decoded);
            if run.complete {
                if let Some((advance, bounds)) = self.glyph(code, text, run.advance) {
                    run.advance = advance;
                    run.bounds = Some(run.bounds.map_or(bounds, |old| old.union(bounds)));
                } else {
                    run.complete = false;
                }
            }
            bytes = &bytes[code.length..];
        }
    }
}

pub(super) struct TextRun {
    pub(super) advance: f64,
    pub(super) bounds: Option<Rect>,
    pub(super) decoded: String,
    pub(super) complete: bool,
}

impl Default for TextRun {
    fn default() -> Self {
        Self {
            advance: 0.0,
            bounds: None,
            decoded: String::new(),
            complete: true,
        }
    }
}

impl TextRun {
    pub(super) fn adjust(&mut self, adjustment: f64) {
        self.advance += adjustment;
        self.complete &= self.advance.is_finite();
    }
}

pub(super) fn build_fonts(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeMap<Vec<u8>, FontInfo>> {
    let Some(fonts) = resolved_dictionary(document, resources.get(b"Font".as_slice()))? else {
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (key, value) in &fonts {
        if let Some(font) = resolved_dictionary(document, Some(value))? {
            out.insert(key.clone(), FontInfo::read(document, &font)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cid_width_intervals_preserve_overlapping_definitions_and_full_range() {
        let mut table = WidthTable::default();
        table.insert(0, u32::MAX, [100.0]);
        table.insert(4, 8, [200.0]);
        table.insert(6, 10, [300.0]);
        table.insert(u32::MAX, u32::MAX, [400.0]);
        assert_eq!(table.get(3), Some([100.0]));
        assert_eq!(table.get(4), Some([200.0]));
        assert_eq!(table.get(5), Some([200.0]));
        assert_eq!(table.get(6), Some([300.0]));
        assert_eq!(table.get(10), Some([300.0]));
        assert_eq!(table.get(11), Some([100.0]));
        assert_eq!(table.get(u32::MAX), Some([400.0]));
    }
}

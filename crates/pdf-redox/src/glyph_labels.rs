//! Apply externally verified Unicode labels to existing empty Type3 `ActualText`
//! spans without changing the vector outlines or their resources.

use crate::{
    EditDocument, Error, GlyphCatalog, GlyphLabelReport, GlyphLabels, GlyphTemplate, ObjectHandle,
    Result,
    content::{effective_page_resources, replace_page_content_flate},
    digest::sha256_hex,
    geometry::compose_affine_matrix,
    source::{CurrentValue, NumericValue},
};
use hayro_syntax::{
    object::{Name, Object, String as PdfString},
    reader::{Reader, ReaderExt},
};
use std::collections::{BTreeMap, BTreeSet};

type GlyphKey = (String, u8);
type PageKey = (usize, String, u8);
type OverrideKey = (String, usize, usize);

type VerifiedMaps<'a, 'b> = (
    BTreeMap<GlyphKey, &'a str>,
    BTreeMap<PageKey, usize>,
    BTreeMap<OverrideKey, &'b str>,
);

#[derive(Default)]
struct Pending {
    slot: Option<(usize, usize)>,
    font: Option<String>,
    code: Option<u8>,
    ambiguous: bool,
    page_quad: Option<[[f64; 2]; 4]>,
}

fn locate_empty_actual_text(
    input: &[u8],
    instruction: &hayro_syntax::content::Instruction<'_, '_>,
) -> Option<(usize, usize)> {
    if &instruction.operator[..] != b"BDC" {
        return None;
    }
    let mut operands = instruction.operands();
    if crate::content_stream::operand_name(operands.next()?) != Some(b"Span".as_slice())
        || !matches!(operands.next()?, Object::Dict(_))
        || operands.next().is_some()
    {
        return None;
    }
    let dict_span = instruction.operand_spans().nth(1)?;
    let mut reader = Reader::new(input.get(dict_span.clone())?);
    reader.forward_tag(b"<<")?;
    let mut slot = None;
    loop {
        reader.skip_white_spaces_and_comments();
        if reader.forward_tag(b">>").is_some() {
            return slot;
        }
        let name = reader.read_without_context::<Name<'_>>()?;
        reader.skip_white_spaces_and_comments();
        let start = reader.offset();
        let raw = reader.skip::<Object<'_>>(true)?;
        if name.as_ref() == b"ActualText" {
            if slot.is_some() {
                return None;
            }
            let value = Reader::new(raw).read_without_context::<PdfString<'_>>()?;
            if !value.as_bytes().is_empty() {
                return None;
            }
            slot = Some((dict_span.start + start, dict_span.start + reader.offset()));
        }
    }
}

fn text_hex(text: &str) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut out = String::from("<FEFF");
    for unit in text.encode_utf16() {
        let _ = write!(&mut out, "{unit:04X}");
    }
    out.push('>');
    out.into_bytes()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}

fn unit_quad(matrix: [f64; 6]) -> [[f64; 2]; 4] {
    let [xx, yx, xy, yy, tx, ty] = matrix;
    [
        [tx, ty],
        [tx + xx, ty + yx],
        [tx + xx + xy, ty + yx + yy],
        [tx + xy, ty + yy],
    ]
}

fn validate<'a, 'b>(
    catalog: &'a GlyphCatalog,
    labels: &'b GlyphLabels,
) -> Result<VerifiedMaps<'a, 'b>> {
    if catalog.schema_version != 2 || labels.schema_version != 1 {
        return Err(invalid(
            "unsupported glyph-catalog/label-set schema version",
        ));
    }
    let mut codes = BTreeMap::new();
    let mut expected = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut allowed = BTreeSet::new();
    for g in &catalog.glyphs {
        if sha256_hex(g.charproc.as_bytes()) != g.id {
            return Err(invalid("glyph catalog ID does not match its CharProc"));
        }
        if !ids.insert(g.id.as_str()) {
            return Err(invalid("duplicate glyph catalog ID"));
        }
        if codes
            .insert((g.font_resource.clone(), g.code), g.id.as_str())
            .is_some()
        {
            return Err(invalid("duplicate Type3 glyph resource/code"));
        }
        let mut ordinal_by_page = BTreeMap::<usize, usize>::new();
        for occ in &g.occurrences {
            let n = ordinal_by_page.entry(occ.page).or_default();
            if *n != occ.index_on_page || occ.page == 0 {
                return Err(invalid("invalid catalog occurrence ordering"));
            }
            allowed.insert((g.id.as_str(), occ.page, occ.index_on_page));
            *n += 1;
        }
        for (page, count) in ordinal_by_page {
            expected.insert((page, g.font_resource.clone(), g.code), count);
        }
    }
    for id in labels.labels.keys() {
        if !ids.contains(id.as_str()) {
            return Err(invalid(format!("unrecognized template label: {id}")));
        }
    }
    let mut overrides = BTreeMap::new();
    for item in &labels.overrides {
        if !allowed.contains(&(item.glyph_id.as_str(), item.page, item.index_on_page)) {
            return Err(invalid(format!(
                "unknown occurrence override: {}",
                item.glyph_id
            )));
        }
        let key = (item.glyph_id.clone(), item.page, item.index_on_page);
        if overrides.insert(key, item.text.as_str()).is_some() {
            return Err(invalid("duplicate occurrence override"));
        }
    }
    Ok((codes, expected, overrides))
}

/// Resolve the explicit code-to-name mapping in the Type3 encoding.
/// The optimizer emits Differences for every reusable glyph, so no
/// inference from a base encoding or a synthetic glyph name is needed.
fn glyph_name(document: &EditDocument, font: &CurrentValue<'_>, code: u8) -> Result<Vec<u8>> {
    let encoding = font
        .resolved_entry(document, b"Encoding")?
        .ok_or_else(|| invalid("missing Type3 encoding"))?;
    let differences = encoding
        .resolved_entry(document, b"Differences")?
        .ok_or_else(|| invalid("missing Type3 encoding Differences"))?;
    let items = differences
        .array_items()
        .ok_or_else(|| invalid("invalid Type3 encoding Differences"))?;
    let mut next = None;
    let mut matching = None;
    for item in items {
        let item = document
            .resolve_current_value(item)?
            .ok_or_else(|| invalid("unresolved Type3 encoding item"))?;
        if let Some(NumericValue::Integer(value)) = item.number() {
            next = Some(u8::try_from(value).map_err(|_| invalid("invalid Type3 encoding code"))?);
        } else if let Some(name) = item.name() {
            let current = next.ok_or_else(|| invalid("invalid Type3 encoding name sequence"))?;
            if current == code {
                matching = Some(name.to_vec());
            }
            next = current.checked_add(1);
        } else {
            return Err(invalid("invalid Type3 encoding item"));
        }
    }
    matching.ok_or_else(|| invalid("glyph code is absent from Type3 encoding"))
}

fn verify_glyph_resources(
    document: &EditDocument,
    page: ObjectHandle,
    glyphs: &[&GlyphTemplate],
) -> Result<()> {
    let resources = effective_page_resources(document, page)?;
    let raw = resources
        .get(b"Font".as_slice())
        .ok_or_else(|| invalid("missing page font resources"))?;
    let fonts = document
        .resolve_current_value(CurrentValue::Owned(raw))?
        .ok_or_else(|| invalid("unresolved page font resources"))?;
    for glyph in glyphs {
        let font = fonts
            .resolved_entry(document, glyph.font_resource.as_bytes())?
            .ok_or_else(|| invalid("glyph font resource does not exist on page"))?;
        if !font.is_dictionary() || !font.resolved_name_is(document, b"Subtype", b"Type3")? {
            return Err(invalid("glyph font resource is not Type3"));
        }
        let name = glyph_name(document, &font, glyph.code)?;
        let charprocs = font
            .resolved_entry(document, b"CharProcs")?
            .ok_or_else(|| invalid("missing Type3 CharProcs"))?;
        let stream = charprocs
            .resolved_entry(document, &name)?
            .filter(CurrentValue::is_stream)
            .ok_or_else(|| invalid("missing Type3 glyph program"))?;
        if document.verified_lossless_stream_value(&stream)? != glyph.charproc.as_bytes() {
            return Err(invalid("glyph program does not match catalog"));
        }
    }
    Ok(())
}

struct AnnotationContext<'a> {
    codes: &'a BTreeMap<GlyphKey, &'a str>,
    labels: &'a GlyphLabels,
    overrides: &'a BTreeMap<OverrideKey, &'a str>,
    expected_quads: &'a BTreeMap<PageKey, Vec<[[f64; 2]; 4]>>,
}

#[expect(
    clippy::too_many_lines,
    reason = "one scoped PDF instruction state machine"
)]
fn amend_page(
    decoded: &[u8],
    page: usize,
    context: &AnnotationContext<'_>,
    seen: &mut BTreeMap<PageKey, usize>,
    report: &mut GlyphLabelReport,
) -> Result<Option<Vec<u8>>> {
    let AnnotationContext {
        codes,
        labels,
        overrides,
        expected_quads,
    } = context;
    let mut pending = Vec::<Option<Pending>>::new();
    let mut patches = Vec::new();
    let mut ctm = [1., 0., 0., 1., 0., 0.];
    let mut transform_stack = Vec::new();
    let incomplete = crate::content_stream::visit_instructions(decoded, |instruction| {
        match &instruction.operator[..] {
            b"q" => transform_stack.push(ctm),
            b"Q" => {
                ctm = transform_stack
                    .pop()
                    .ok_or_else(|| invalid("unbalanced graphics stack"))?;
            }
            b"cm" => {
                let matrix = crate::content_stream::instruction_number_array::<6>(instruction)
                    .ok_or_else(|| invalid("invalid page-space graphics transform"))?;
                ctm = compose_affine_matrix(ctm, matrix);
            }
            b"Tm" => {
                if let Some(mark) = pending.iter_mut().rev().find_map(Option::as_mut) {
                    if mark.page_quad.is_some() {
                        mark.ambiguous = true;
                    }
                    let matrix = crate::content_stream::instruction_number_array::<6>(instruction)
                        .ok_or_else(|| invalid("invalid Type3 text transform"))?;
                    mark.page_quad = Some(unit_quad(compose_affine_matrix(ctm, matrix)));
                }
            }
            b"BDC" => {
                pending.push(
                    locate_empty_actual_text(decoded, instruction).map(|slot| Pending {
                        slot: Some(slot),
                        ..Pending::default()
                    }),
                );
            }
            b"BMC" => pending.push(None),
            b"Tf" => {
                if let Some(mark) = pending.iter_mut().rev().find_map(Option::as_mut) {
                    if mark.font.is_some() {
                        mark.ambiguous = true;
                    }
                    let name = instruction
                        .operands()
                        .next()
                        .and_then(crate::content_stream::operand_name);
                    mark.font = name.map(|bytes| String::from_utf8_lossy(bytes).into_owned());
                }
            }
            b"Tj" => {
                if let Some(mark) = pending.iter_mut().rev().find_map(Option::as_mut) {
                    if mark.code.is_some() {
                        mark.ambiguous = true;
                    }
                    let bytes = instruction
                        .operands()
                        .next()
                        .and_then(crate::content_stream::operand_string);
                    mark.code = match bytes {
                        Some([code]) => Some(*code),
                        _ => None,
                    };
                }
            }
            b"EMC" => {
                let popped = pending.pop().ok_or_else(|| invalid("unbalanced EMC"))?;
                if let Some(mark) = popped {
                    if mark.ambiguous {
                        return Err(invalid("ambiguous generated Type3 marked text"));
                    }
                    if let (Some(font), Some(code), Some((start, end))) =
                        (mark.font, mark.code, mark.slot)
                        && let Some(id) = codes.get(&(font.clone(), code))
                    {
                        let key = (page, font, code);
                        let ordinal = seen.entry(key.clone()).or_default();
                        let actual = mark.page_quad.ok_or_else(|| invalid("missing Type3 Tm"))?;
                        let expected = expected_quads
                            .get(&key)
                            .and_then(|items| items.get(*ordinal))
                            .ok_or_else(|| invalid("unknown glyph page placement"))?;
                        if actual
                            .iter()
                            .zip(expected)
                            .flat_map(|(a, b)| a.iter().zip(b))
                            .any(|(a, b)| {
                                !a.is_finite() || !b.is_finite() || (*a - *b).abs() > 0.03
                            })
                        {
                            return Err(invalid(format!(
                                "glyph placement does not match catalog on page {page}"
                            )));
                        }
                        let replacement = overrides
                            .get(&(id.to_string(), page, *ordinal))
                            .copied()
                            .or_else(|| labels.labels.get(*id).map(String::as_str));
                        *ordinal += 1;
                        report.matched_occurrences += 1;
                        if let Some(text) = replacement.filter(|text| !text.is_empty()) {
                            patches.push((start, end, text_hex(text)));
                            report.labeled_occurrences += 1;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    if incomplete || !pending.is_empty() || !transform_stack.is_empty() {
        return Err(invalid("unsupported or malformed PDF content stream"));
    }
    if patches.is_empty() {
        return Ok(None);
    }
    crate::content_stream::apply_replacements(decoded, &patches)
        .ok_or_else(|| invalid("invalid ActualText replacement ranges"))
        .map(Some)
}

/// Annotate an already optimized PDF using verified semantic glyph labels.
///
/// Only the empty `ActualText` value of selected Type3 appearances is changed.
/// The catalog must match the exact input bytes, and every template program
/// and occurrence is checked against the PDF before a rewritten document is returned.
///
/// # Errors
///
/// Rejects stale catalogs, unrecognized IDs/occurrences, malformed marked
/// content and any mismatch between recorded and actual Type3 occurrences.
pub fn apply_glyph_labels(
    input: &[u8],
    catalog: &GlyphCatalog,
    labels: &GlyphLabels,
) -> Result<(Vec<u8>, GlyphLabelReport)> {
    if catalog.optimized_pdf_sha256 != sha256_hex(input) {
        return Err(invalid("catalog does not match the exact optimized PDF"));
    }
    let (codes, expected, overrides) = validate(catalog, labels)?;
    let mut expected_quads = BTreeMap::<PageKey, Vec<[[f64; 2]; 4]>>::new();
    let mut page_glyphs = BTreeMap::<usize, Vec<&GlyphTemplate>>::new();
    for glyph in &catalog.glyphs {
        let mut pages = BTreeSet::new();
        for appearance in &glyph.occurrences {
            if pages.insert(appearance.page) {
                page_glyphs.entry(appearance.page).or_default().push(glyph);
            }
            expected_quads
                .entry((appearance.page, glyph.font_resource.clone(), glyph.code))
                .or_default()
                .push(appearance.page_quad);
        }
    }
    let context = AnnotationContext {
        codes: &codes,
        labels,
        overrides: &overrides,
        expected_quads: &expected_quads,
    };
    let mut doc = EditDocument::from_bytes(input.to_vec())?;
    let mut report = GlyphLabelReport::default();
    let mut seen = BTreeMap::new();
    let pages = doc.page_handles()?;
    for (page_index, handle) in pages.iter().copied().enumerate() {
        if let Some(glyphs) = page_glyphs.get(&(page_index + 1)) {
            verify_glyph_resources(&doc, handle, glyphs)?;
        }
        let Some(page_obj) = doc.current_owned_object(handle)? else {
            continue;
        };
        let Some(dict) = page_obj.as_dictionary() else {
            continue;
        };
        let Some(contents) = dict.get(b"Contents".as_slice()) else {
            continue;
        };
        let decoded = crate::content::decoded_content_value_with_mode(
            &doc,
            crate::source::CurrentValue::Owned(contents),
            crate::source::ContentDecodeMode::VerifiedLosslessFilters,
        )?;
        if let Some(rewritten) =
            amend_page(&decoded, page_index + 1, &context, &mut seen, &mut report)?
        {
            replace_page_content_flate(
                &mut doc,
                handle,
                &rewritten,
                crate::FlateLevel::PROCESSING,
            )?;
            report.rewritten_pages += 1;
        }
    }
    if seen != expected {
        return Err(invalid(
            "Type3 glyph occurrence counts differ from the catalog",
        ));
    }
    let output = crate::writer::write_pdf_with_object_streams(&doc, crate::FlateLevel::PROCESSING)?;
    Ok((output, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encodes_unicode_actual_text_utf16_be() {
        assert_eq!(text_hex("A"), b"<FEFF0041>");
        assert_eq!(text_hex("中😀"), b"<FEFF4E2DD83DDE00>");
        assert_eq!(text_hex(""), b"<FEFF>");
    }

    #[test]
    fn empty_actual_text_is_the_only_supported_slot() -> Result<()> {
        let text = b"/Span << /ActualText () >> BDC\nBT /PdfRedoxGlyph0 1 Tf <01> Tj ET\nEMC";
        let mut hits = Vec::new();
        let unfinished = crate::content_stream::visit_instructions(text, |instruction| {
            if let Some(span) = locate_empty_actual_text(text, instruction) {
                hits.push(span);
            }
            Ok(())
        })?;
        assert!(!unfinished);
        assert_eq!(hits.len(), 1);
        assert_eq!(&text[hits[0].0..hits[0].1], b"()");
        Ok(())
    }
    #[test]
    fn labels_only_the_top_level_empty_property_of_the_matching_glyph() -> Result<()> {
        use crate::{GlyphOccurrence, content::page_content, test_support::ClassicPdfBuilder};
        let prefix = b"/Span << /ActualText () >> BDC BT /GlyphFont 1 Tf () Tj ET EMC\n/Span << /Other (/ActualText ()) /Nested << /ActualText () >> % /ActualText ()\n /Actual#54ext ";
        let suffix = b" >> BDC BT /GlyphFont 1 Tf 1 0 0 1 10 20 Tm <01> Tj ET EMC";
        let ink = [prefix.as_slice(), b"<>", suffix].concat();
        let charproc = "0 0 d0\n0 0 1 1 re f\n";
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Font << /GlyphFont 5 0 R >> >> /Contents 4 0 R >>")?;
        pdf.stream(4, b"", &ink)?;
        pdf.object(5, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FontMatrix [1 0 0 1 0 0] /CharProcs << /G1 6 0 R >> /Encoding << /Differences [1 /G1] >> /FirstChar 1 /LastChar 1 /Widths [0] /Resources << >> >>")?;
        pdf.stream(6, b"", charproc.as_bytes())?;
        let input = pdf.finish(1)?;
        let id = sha256_hex(charproc.as_bytes());
        let mut catalog = GlyphCatalog {
            schema_version: 2,
            optimized_pdf_sha256: sha256_hex(&input),
            glyphs: vec![GlyphTemplate {
                id: id.clone(),
                font_resource: "GlyphFont".to_owned(),
                code: 1,
                charproc: charproc.to_owned(),
                svg_path: String::new(),
                fill_rule: "nonzero".to_owned(),
                occurrences: vec![GlyphOccurrence {
                    page: 1,
                    index_on_page: 0,
                    local_bbox: [10., 20., 11., 21.],
                    ctm: [1., 0., 0., 1., 0., 0.],
                    page_quad: [[10., 20.], [11., 20.], [11., 21.], [10., 21.]],
                }],
            }],
        };
        let labels = GlyphLabels {
            schema_version: 1,
            labels: BTreeMap::from([(id, "A".to_owned())]),
            overrides: Vec::new(),
        };
        let (output, report) = apply_glyph_labels(&input, &catalog, &labels)?;
        assert_eq!(report.matched_occurrences, 1);
        assert_eq!(report.labeled_occurrences, 1);
        assert_eq!(report.rewritten_pages, 1);
        let document = EditDocument::from_bytes(output)?;
        let pages = document.page_handles()?;
        assert_eq!(
            page_content(&document, pages[0])?.as_slice(),
            [prefix.as_slice(), b"<FEFF0041>", suffix].concat()
        );
        let mut wrong_program = catalog.clone();
        let wrong = &mut wrong_program.glyphs[0];
        wrong.charproc.push_str("0 0 m");
        wrong.id = sha256_hex(wrong.charproc.as_bytes());
        let wrong_labels = GlyphLabels {
            schema_version: 1,
            labels: BTreeMap::from([(wrong.id.clone(), "A".to_owned())]),
            overrides: Vec::new(),
        };
        assert!(apply_glyph_labels(&input, &wrong_program, &wrong_labels).is_err());
        catalog.glyphs[0].occurrences[0].page_quad[0][0] = f64::NAN;
        assert!(apply_glyph_labels(&input, &catalog, &labels).is_err());
        Ok(())
    }
}

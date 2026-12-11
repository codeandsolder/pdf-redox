//! Metadata-only rewrites of inline JPEGs in retained PDF content.

use crate::{
    EditDocument, ObjectHandle, OwnedDictionary, OwnedObject, Result, StreamData,
    content::{DecodedContentChunk, append_decoded_content, visit_decoded_content_chunks},
    content_scopes::ContentScopes,
    content_stream::apply_replacements,
    direct_object::DirectObjectTarget,
    jpeg::strip_jpeg_metadata,
    source::CurrentValue,
    stream_codec::{InlineFilterConfiguration, write_resolved_value},
};
use hayro_syntax::{
    content::{Instruction, UntypedIter},
    object::{Name, Object},
    reader::{Reader, ReaderExt},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

#[derive(Clone, Copy, Default)]
pub struct InlineJpegStats {
    pub images: usize,
    pub bytes: usize,
}

impl InlineJpegStats {
    const fn add(&mut self, other: Self) {
        self.images += other.images;
        self.bytes += other.bytes;
    }
}

struct InlineRewrite {
    span: Range<usize>,
    instruction: Vec<u8>,
    removed: usize,
}

fn filter_key(name: &[u8]) -> Option<&'static [u8]> {
    match name {
        b"F" | b"Filter" => Some(b"Filter"),
        b"DP" | b"DecodeParms" => Some(b"DecodeParms"),
        _ => None,
    }
}

/// Parse the actual header tokens, including escaped keys and nested values.
/// Record only filter-related spans; all other source bytes are retained.
fn header_filters(header: &[u8]) -> Option<Vec<Range<usize>>> {
    let mut reader = Reader::new(header);
    let mut spans = Vec::new();
    let mut seen = BTreeSet::new();
    loop {
        reader.skip_white_spaces_and_comments();
        let start = reader.offset();
        if reader.forward_tag(b"ID").is_some() {
            return (reader.offset() < header.len()
                && header
                    .get(reader.offset()..)?
                    .iter()
                    .all(|byte| matches!(byte, 0 | 9 | 10 | 12 | 13 | 32)))
            .then_some(spans);
        }
        let name = reader.read_without_context::<Name<'_>>()?;
        reader.skip_white_spaces_and_comments();
        reader.skip::<Object<'_>>(true)?;
        if let Some(key) = filter_key(name.as_ref()) {
            if !seen.insert(key) {
                return None;
            }
            spans.push(start..reader.offset());
        }
    }
}

#[derive(Clone, Copy)]
enum InlineEncoding {
    OriginalOrDct,
    AsciiHex,
}

/// An `ASCIIHex` wrapper contains no literal `EI` token. Use it only when
/// unwrapped binary data would confuse the inline-image boundary parser.
fn ascii_hex_payload(data: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut output = Vec::new();
    for &byte in data {
        output.extend_from_slice(&[HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]]);
    }
    output.push(b'>');
    output
}

fn ascii_hex_filters(mut terminal: OwnedDictionary) -> OwnedDictionary {
    terminal.insert(
        b"Filter".to_vec(),
        OwnedObject::array(vec![
            OwnedObject::Name(b"ASCIIHexDecode".to_vec()),
            OwnedObject::Name(b"DCTDecode".to_vec()),
        ]),
    );
    if let Some(parameters) = terminal.remove(b"DecodeParms".as_slice()) {
        terminal.insert(
            b"DecodeParms".to_vec(),
            OwnedObject::array(vec![OwnedObject::Null, parameters]),
        );
    }
    terminal
}

fn rewrite_instruction(
    document: &EditDocument,
    content: &[u8],
    instruction: &Instruction<'_, '_>,
    aggressive: bool,
    encoding: InlineEncoding,
) -> Option<InlineRewrite> {
    if &instruction.operator[..] != b"BI" {
        return None;
    }
    let Some(Object::Stream(stream)) = instruction.operands().next() else {
        return None;
    };
    let Cow::Borrowed(raw) = stream.raw_data() else {
        return None;
    };
    let span = instruction.span();
    let operator = instruction.operator_span();
    // The parser exposes the borrowed payload, not its offset. Recover that
    // exact range from the same backing slice, never by searching its bytes.
    let start = raw.as_ptr().addr().checked_sub(content.as_ptr().addr())?;
    let end = start.checked_add(raw.len())?;
    if span.start != operator.start
        || operator.end > start
        || end > span.end
        || !content
            .get(start..end)
            .is_some_and(|slice| std::ptr::eq(slice, raw))
        || !content.get(end..span.end).is_some_and(|suffix| {
            suffix.starts_with(b"EI")
                && suffix[2..]
                    .iter()
                    .all(|byte| matches!(byte, 0 | 9 | 10 | 12 | 13 | 32))
        })
    {
        return None;
    }
    let config = InlineFilterConfiguration::from_inline_image(stream.dict())?;
    let jpeg = config
        .dct_payload(document, Cow::Borrowed(raw))
        .ok()
        .flatten()?;
    let header = content.get(operator.end..start)?;
    let filter_spans = header_filters(header)?;
    let (clean, removed) = strip_jpeg_metadata(jpeg.bytes.as_ref(), aggressive)?;

    let (replacement, payload) = match encoding {
        InlineEncoding::OriginalOrDct => (jpeg.replacement_filters(), clean),
        InlineEncoding::AsciiHex => (
            Some(ascii_hex_filters(jpeg.into_terminal_filter_dictionary())),
            ascii_hex_payload(&clean),
        ),
    };
    let mut output = content[span.start..operator.end].to_vec();
    if let Some(replacement) = replacement {
        let first = filter_spans.first()?;
        let mut canonical = Vec::new();
        for (name, value) in &replacement {
            canonical.push(b' ');
            crate::writer::write_pdf_name(&mut canonical, name);
            canonical.push(b' ');
            write_resolved_value(document, CurrentValue::Owned(value), &mut canonical).ok()?;
            canonical.push(b' ');
        }
        output.extend_from_slice(&header[..first.start]);
        output.extend_from_slice(&canonical);
        let mut cursor = first.end;
        for range in &filter_spans[1..] {
            output.extend_from_slice(&header[cursor..range.start]);
            cursor = range.end;
        }
        output.extend_from_slice(&header[cursor..]);
    } else {
        output.extend_from_slice(header);
    }
    output.extend_from_slice(&payload);
    if !payload
        .last()
        .is_some_and(|byte| matches!(byte, 0 | 9 | 10 | 12 | 13 | 32))
    {
        output.push(b'\n');
    }
    output.extend_from_slice(&content[end..span.end]);
    Some(InlineRewrite {
        span,
        instruction: output,
        removed,
    })
}

/// Verify the parser still sees exactly the original instruction sequence,
/// with the same bytes for untouched instructions and complete replacements.
fn boundaries_preserved(input: &[u8], output: &[u8], rewrites: &[InlineRewrite]) -> bool {
    let mut before = UntypedIter::new(input);
    let mut after = UntypedIter::new(output);
    let mut replacements = rewrites.iter().peekable();
    while let Some(old) = before.next() {
        let Some(new) = after.next() else {
            return false;
        };
        if old.operator[..] != new.operator[..] {
            return false;
        }
        let old_span = old.span();
        let expected = if replacements
            .peek()
            .is_some_and(|rewrite| rewrite.span == old_span)
        {
            let Some(rewrite) = replacements.next() else {
                return false;
            };
            Some(rewrite.instruction.as_slice())
        } else {
            input.get(old_span)
        };
        if output.get(new.span()) != expected {
            return false;
        }
    }
    after.next().is_none()
        && before.is_at_end()
        && after.is_at_end()
        && replacements.next().is_none()
}

struct OffsetEdit {
    span: Range<usize>,
    new_len: usize,
}

struct ScrubbedContent {
    bytes: Vec<u8>,
    stats: InlineJpegStats,
    edits: Vec<OffsetEdit>,
}

enum RewriteAttempt {
    Unchanged,
    AmbiguousBoundary,
    Rewritten(ScrubbedContent),
}

fn scrub_content_with_encoding(
    document: &EditDocument,
    input: &[u8],
    aggressive: bool,
    encoding: InlineEncoding,
) -> RewriteAttempt {
    let mut iter = UntypedIter::new(input);
    let mut rewrites = Vec::new();
    while let Some(instruction) = iter.next() {
        if let Some(rewrite) =
            rewrite_instruction(document, input, &instruction, aggressive, encoding)
        {
            rewrites.push(rewrite);
        }
    }
    if rewrites.is_empty() || !iter.is_at_end() {
        return RewriteAttempt::Unchanged;
    }
    let replacements: Vec<_> = rewrites
        .iter()
        .map(|rewrite| {
            (
                rewrite.span.start,
                rewrite.span.end,
                rewrite.instruction.as_slice(),
            )
        })
        .collect();
    let Some(output) = apply_replacements(input, &replacements) else {
        return RewriteAttempt::AmbiguousBoundary;
    };
    if !boundaries_preserved(input, &output, &rewrites) {
        return RewriteAttempt::AmbiguousBoundary;
    }
    let stats = InlineJpegStats {
        images: rewrites.len(),
        bytes: rewrites.iter().map(|rewrite| rewrite.removed).sum(),
    };
    let edits = rewrites
        .into_iter()
        .map(|rewrite| OffsetEdit {
            span: rewrite.span,
            new_len: rewrite.instruction.len(),
        })
        .collect();
    RewriteAttempt::Rewritten(ScrubbedContent {
        bytes: output,
        stats,
        edits,
    })
}

fn scrub_content(
    document: &EditDocument,
    input: &[u8],
    aggressive: bool,
) -> Option<ScrubbedContent> {
    let attempt = match scrub_content_with_encoding(
        document,
        input,
        aggressive,
        InlineEncoding::OriginalOrDct,
    ) {
        RewriteAttempt::AmbiguousBoundary => {
            // A binary payload can look like the terminator to a heuristic
            // parser. Retry with a textual, reversible wrapper instead of
            // leaving otherwise valid metadata behind.
            scrub_content_with_encoding(document, input, aggressive, InlineEncoding::AsciiHex)
        }
        other => other,
    };
    match attempt {
        RewriteAttempt::Rewritten(content) => Some(content),
        RewriteAttempt::Unchanged | RewriteAttempt::AmbiguousBoundary => None,
    }
}

/// Map stream boundaries through the byte-range edits. Choose preceding
/// newline boundaries so concatenation cannot introduce synthetic whitespace.
fn remap_boundaries(boundaries: &[usize], content: &ScrubbedContent) -> Option<Vec<usize>> {
    let mut old_cursor = 0;
    let mut new_cursor = 0_usize;
    let mut edits = content.edits.iter().peekable();
    let mut searched = 0;
    let mut last_newline = 0;
    let mut output = Vec::with_capacity(boundaries.len());
    for &boundary in boundaries {
        while edits.peek().is_some_and(|edit| edit.span.end <= boundary) {
            let edit = edits.next()?;
            new_cursor = new_cursor
                .checked_add(edit.span.start.checked_sub(old_cursor)?)?
                .checked_add(edit.new_len)?;
            old_cursor = edit.span.end;
        }
        let mapped = match edits.peek() {
            Some(edit) if edit.span.start < boundary => new_cursor
                .checked_add(edit.span.start.checked_sub(old_cursor)?)?
                .checked_add(edit.new_len)?,
            _ => new_cursor.checked_add(boundary.checked_sub(old_cursor)?)?,
        };
        if let Some(index) = content
            .bytes
            .get(searched..mapped)?
            .iter()
            .rposition(|&byte| byte == b'\n')
        {
            last_newline = searched + index + 1;
        }
        searched = mapped;
        output.push(last_newline);
    }
    Some(output)
}

fn stream_with_content(mut stream: OwnedObject, bytes: Vec<u8>) -> Result<OwnedObject> {
    let OwnedObject::Stream { dictionary, data } = &mut stream else {
        return Err(crate::Error::Invalid(
            "content scope is not a stream".into(),
        ));
    };
    dictionary.remove(b"Filter".as_slice());
    dictionary.remove(b"DecodeParms".as_slice());
    *data = StreamData::Owned(bytes.into());
    Ok(stream)
}

struct PageRewrite {
    page: DirectObjectTarget,
    streams: Vec<OwnedObject>,
    array: bool,
    stats: InlineJpegStats,
}

impl PageRewrite {
    fn install(self, document: &mut EditDocument) -> Result<InlineJpegStats> {
        let streams: Vec<_> = self
            .streams
            .into_iter()
            .map(|stream| {
                if matches!(stream, OwnedObject::Reference(_)) {
                    stream
                } else {
                    OwnedObject::Reference(ObjectHandle::New(document.add_object(stream)))
                }
            })
            .collect();
        let contents = if self.array {
            OwnedObject::array(streams)
        } else {
            streams
                .into_iter()
                .next()
                .ok_or_else(|| crate::Error::Invalid("page content rewrite has no stream".into()))?
        };
        let Some(dictionary) = self.page.dictionary_mut(document)? else {
            return Err(crate::Error::Invalid("inline JPEG page disappeared".into()));
        };
        dictionary.insert(b"Contents".to_vec(), contents);
        Ok(self.stats)
    }
}

fn plan_page_rewrite(
    document: &EditDocument,
    page: &DirectObjectTarget,
    aggressive: bool,
) -> Result<Option<PageRewrite>> {
    let Some(value) = page.current(document)? else {
        return Ok(None);
    };
    let Some(contents) = value.dictionary_entry(b"Contents") else {
        return Ok(None);
    };
    let array = value
        .resolved_entry(document, b"Contents")?
        .is_some_and(|value| value.array_items().is_some());
    let mut chunks = Vec::new();
    let mut joined = None;
    let mut boundaries = Vec::new();
    // Decode using the same concatenation rule as every other content pass.
    // The boundary preceding a chunk includes any synthetic newline.
    let decoded = visit_decoded_content_chunks(document, contents, |chunk| {
        let length = chunk.bytes().len();
        append_decoded_content(&mut joined, std::sync::Arc::clone(chunk.bytes()))?;
        let end = joined.as_ref().map_or(0, |bytes| bytes.len());
        if !chunks.is_empty() {
            boundaries.push(end - length);
        }
        chunks.push(chunk);
        Ok(())
    });
    if decoded.is_err() {
        return Ok(None);
    }
    let Some(joined) = joined else {
        return Ok(None);
    };
    let Some(content) = scrub_content(document, &joined, aggressive) else {
        return Ok(None);
    };
    let Some(mut boundaries) = remap_boundaries(&boundaries, &content) else {
        return Ok(None);
    };
    boundaries.push(content.bytes.len());
    let mut cursor = 0;
    let mut streams = Vec::with_capacity(chunks.len());
    for (chunk, end) in chunks.into_iter().zip(boundaries) {
        let Some(bytes) = content.bytes.get(cursor..end) else {
            return Ok(None);
        };
        cursor = end;
        if let DecodedContentChunk::Indirect(handle, original) = &chunk
            && bytes == original.as_slice()
        {
            streams.push(OwnedObject::Reference(*handle));
        } else {
            let Some(stream) = chunk.into_owned_stream(document)? else {
                return Ok(None);
            };
            streams.push(stream_with_content(stream, bytes.to_vec())?);
        }
    }
    Ok(Some(PageRewrite {
        page: page.clone(),
        streams,
        array,
        stats: content.stats,
    }))
}

/// Diagnostic inventory of default-privacy markers in semantic inline images.
#[derive(Default)]
pub struct InlineJpegInventory {
    pub markers: usize,
    pub incomplete_scopes: usize,
}

impl InlineJpegInventory {
    fn record_content(&mut self, document: &EditDocument, content: Option<&[u8]>) -> Result<()> {
        let Some(content) = content else {
            self.incomplete_scopes += 1;
            return Ok(());
        };
        let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
            if &instruction.operator[..] == b"BI"
                && let Some(Object::Stream(stream)) = instruction.operands().next()
                && let Some(config) = InlineFilterConfiguration::from_inline_image(stream.dict())
                && let Ok(Some(jpeg)) = config.dct_payload(document, stream.raw_data())
            {
                self.markers =
                    self.markers
                        .saturating_add(crate::jpeg::private_metadata_marker_count(
                            jpeg.bytes.as_ref(),
                        ));
            }
            Ok(())
        })?;
        self.incomplete_scopes += usize::from(incomplete);
        Ok(())
    }
}

/// Follow the same semantic content scopes as the scrubber, not arbitrary
/// reachable streams that happen to contain BI-like bytes. Shared resource
/// streams are counted once; logical page content is counted per page.
pub fn inventory_inline_jpegs(document: &EditDocument) -> Result<InlineJpegInventory> {
    let (pages, nodes) = crate::preservation::preservation_page_tree_targets(document)?;
    let mut inventory = InlineJpegInventory::default();
    for page in &pages {
        let Some(value) = page.current(document)? else {
            inventory.incomplete_scopes += 1;
            continue;
        };
        let Some(contents) = value.dictionary_entry(b"Contents") else {
            continue;
        };
        let content = crate::content::verified_content_value(document, contents)?;
        inventory.record_content(document, content.as_deref().map(Vec::as_slice))?;
    }
    let scopes = ContentScopes::collect(document, &pages, &nodes)?;
    for target in scopes.streams() {
        let Some(value) = target.current(document)? else {
            inventory.incomplete_scopes += 1;
            continue;
        };
        let content = crate::content::content_evidence(document.content_snapshot_with_mode(
            &value,
            crate::source::ContentDecodeMode::VerifiedLosslessFilters,
        ))?;
        inventory.record_content(document, content.as_deref().map(Vec::as_slice))?;
    }
    Ok(inventory)
}

/// Rewrite only content reached through semantic page/resource/appearance
/// bindings. The graph copies changed streams and their affected ancestors.
pub fn scrub_inline_jpegs(
    document: &mut EditDocument,
    aggressive: bool,
) -> Result<InlineJpegStats> {
    let mut stats = InlineJpegStats::default();
    let (page_targets, page_tree_nodes) =
        crate::preservation::preservation_page_tree_targets(document)?;
    let mut pages = Vec::new();
    for page in &page_targets {
        if let Some(plan) = plan_page_rewrite(document, page, aggressive)? {
            pages.push(plan);
        }
    }
    let scopes = ContentScopes::collect(document, &page_targets, &page_tree_nodes)?;
    let mut replacements = BTreeMap::new();
    for target in scopes.streams() {
        let Some(value) = target.current(document)? else {
            continue;
        };
        let Ok(content) = document.content_snapshot_with_mode(
            &value,
            crate::source::ContentDecodeMode::VerifiedLosslessFilters,
        ) else {
            continue;
        };
        let Some(content) = scrub_content(document, &content, aggressive) else {
            continue;
        };
        let stream = stream_with_content(value.into_cow().into_owned(), content.bytes)?;
        replacements.insert(target.clone(), stream);
        stats.add(content.stats);
    }
    scopes.replace_streams(document, replacements)?;
    for page in pages {
        stats.add(page.install(document)?);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Error, ObjectId, PrivacyConfig, content::decoded_content_value,
        scrub::scrub_edit_document_cos_privacy, test_support::ClassicPdfBuilder,
    };

    const JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe1, 0, 6, b'E', b'X', b'I', b'F', 0xff, 0xda, 0, 2, 0x11, 0x22, 0xff,
        0xd9,
    ];
    const CLEAN: &[u8] = &[0xff, 0xd8, 0xff, 0xda, 0, 2, 0x11, 0x22, 0xff, 0xd9];

    fn inline_with_size(header: &[u8], jpeg: &[u8], size: u32) -> Vec<u8> {
        let prefix = format!("q {size} 0 0 {size} 0 0 cm\nBI /W {size} /H {size} /BPC 8 /CS /RGB ");
        [prefix.as_bytes(), header, b" ID\n", jpeg, b"\nEI\nQ\n"].concat()
    }

    fn inline(header: &[u8], jpeg: &[u8]) -> Vec<u8> {
        inline_with_size(header, jpeg, 1)
    }

    fn fixture(content: &[u8]) -> Result<EditDocument> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", content)?;
        EditDocument::from_bytes(pdf.finish(1)?)
    }

    fn scrub(document: &mut EditDocument) -> Result<crate::scrub::ScrubStats> {
        scrub_edit_document_cos_privacy(
            document,
            &PrivacyConfig {
                strip_jpeg_metadata: true,
                ..PrivacyConfig::default()
            },
        )
    }

    #[test]
    fn inline_jpeg_scrub_is_byte_exact_and_independent_of_optimization() -> Result<()> {
        let content = inline(
            b"/F /DCT % preserve comment\n /DP << /ColorTransform 1 >>",
            JPEG,
        );
        let mut document = fixture(&content)?;
        let stats = scrub(&mut document)?;
        assert_eq!(stats.jpeg_metadata_bytes_removed, 8);
        assert_eq!(stats.removed.get("jpeg-metadata-inline"), Some(&1));
        let mut rewritten = EditDocument::from_bytes(document.write_compact()?)?;
        let page = rewritten.page_handles()?[0];
        let output = crate::content::page_content(&rewritten, page)?;
        assert_eq!(
            output.as_slice(),
            inline(
                b"/F /DCT % preserve comment\n /DP << /ColorTransform 1 >>",
                CLEAN
            )
        );
        assert_eq!(scrub(&mut rewritten)?.jpeg_metadata_bytes_removed, 0);
        Ok(())
    }

    #[test]
    fn wrapped_inline_jpeg_rewrites_only_filter_slots_and_retains_terminal_parameters() -> Result<()>
    {
        let hex = ascii_hex_payload(JPEG);
        let content = inline(
            b"/#46 [/AHx /DCT] % keep this\n /I true /DP [null << /ColorTransform 0 >>]",
            &hex,
        );
        let mut document = fixture(&content)?;
        assert_eq!(scrub(&mut document)?.jpeg_metadata_bytes_removed, 8);
        let output = crate::content::page_content(&document, document.page_handles()?[0])?;
        assert!(
            output
                .windows(b"% keep this\n /I true".len())
                .any(|window| window == b"% keep this\n /I true")
        );
        let mut iter = UntypedIter::new(&output);
        while let Some(instruction) = iter.next() {
            if &instruction.operator[..] == b"BI" {
                let Some(Object::Stream(stream)) = instruction.operands().next() else {
                    return Err(Error::Invalid("inline image missing".into()));
                };
                let config = InlineFilterConfiguration::from_inline_image(stream.dict())
                    .ok_or_else(|| Error::Invalid("missing filters".into()))?;
                let jpeg = config
                    .dct_payload(&document, stream.raw_data())?
                    .ok_or_else(|| Error::Invalid("missing JPEG".into()))?;
                assert!(jpeg.has_parameters());
                assert!(jpeg.bytes.starts_with(CLEAN));
                assert_eq!(strip_jpeg_metadata(jpeg.bytes.as_ref(), false), None);
                return Ok(());
            }
        }
        Err(Error::Invalid("inline image missing".into()))
    }

    #[test]
    fn ambiguous_binary_inline_boundary_uses_lossless_textual_wrapper() -> Result<()> {
        // This payload is structurally recognizable as a JPEG marker stream
        // but includes a sequence that resembles an inline image delimiter
        // and a second BI header. The original ASCIIHex wrapper is unambiguous.
        let mut jpeg = JPEG[..JPEG.len() - 2].to_vec();
        jpeg.extend_from_slice(b"EI BI /W 1 /H 1 /CS /G /BPC 8 ID x");
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        let encoded = ascii_hex_payload(&jpeg);
        let content = inline(b"/F [/AHx /DCT]", &encoded);
        let mut document = fixture(&content)?;
        assert_eq!(scrub(&mut document)?.jpeg_metadata_bytes_removed, 8);
        let output = crate::content::page_content(&document, document.page_handles()?[0])?;
        let mut iter = UntypedIter::new(&output);
        let mut found = 0;
        while let Some(instruction) = iter.next() {
            if &instruction.operator[..] != b"BI" {
                continue;
            }
            let Some(Object::Stream(stream)) = instruction.operands().next() else {
                return Err(Error::Invalid("inline image missing".into()));
            };
            let config = InlineFilterConfiguration::from_inline_image(stream.dict())
                .ok_or_else(|| Error::Invalid("missing filters".into()))?;
            let payload = config
                .dct_payload(&document, stream.raw_data())?
                .ok_or_else(|| Error::Invalid("missing JPEG".into()))?;
            let (expected, _) = strip_jpeg_metadata(&jpeg, false)
                .ok_or_else(|| Error::Invalid("fixture JPEG has no metadata".into()))?;
            assert_eq!(payload.bytes.as_ref(), expected);
            found += 1;
        }
        assert_eq!(found, 1);
        assert!(iter.is_at_end());
        Ok(())
    }

    #[test]
    fn inline_scrub_covers_direct_page_and_split_content_array() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /Private 4 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 5 0 R >>] /Count 1 >>")?;
        pdf.stream(3, b"/Metadata 6 0 R", b"q 1 0 0 1 0 0 cm")?;
        let image = inline(b"/F /DCT", JPEG);
        let begin = image
            .windows(2)
            .position(|bytes| bytes == b"BI")
            .ok_or_else(|| Error::Invalid("missing fixture image".into()))?;
        pdf.stream(4, b"/Metadata 7 0 R", &image[begin..])?;
        pdf.object(5, b"[3 0 R 4 0 R]")?;
        pdf.stream(6, b"/Type /Metadata /Subtype /XML", b"<first/>")?;
        pdf.stream(7, b"/Type /Metadata /Subtype /XML", b"<second/>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        assert_eq!(scrub(&mut document)?.jpeg_metadata_bytes_removed, 8);
        let rewritten = EditDocument::from_bytes(document.write_compact()?)?;
        let (pages, _) = crate::preservation::preservation_page_tree_targets(&rewritten)?;
        assert_eq!(pages.len(), 1);
        let page = pages[0]
            .current(&rewritten)?
            .ok_or_else(|| Error::Invalid("direct page missing".into()))?;
        let contents = page
            .dictionary_entry(b"Contents")
            .ok_or_else(|| Error::Invalid("direct page contents missing".into()))?;
        let actual = decoded_content_value(&rewritten, contents)?;
        let streams = page
            .resolved_entry(&rewritten, b"Contents")?
            .and_then(|value| value.array_items())
            .ok_or_else(|| Error::Invalid("content array was flattened".into()))?;
        let mut metadata = Vec::new();
        for stream in streams {
            let stream = rewritten
                .resolve_current_value(stream)?
                .ok_or_else(|| Error::Invalid("content stream missing".into()))?;
            let metadata_stream = stream
                .resolved_entry(&rewritten, b"Metadata")?
                .ok_or_else(|| Error::Invalid("content metadata missing".into()))?;
            metadata.push(rewritten.decoded_stream_value(&metadata_stream)?);
        }
        assert_eq!(metadata, [b"<first/>".to_vec(), b"<second/>".to_vec()]);
        let catalog = rewritten
            .current_value(ObjectHandle::Existing(rewritten.source().catalog_id()))?
            .ok_or_else(|| Error::Invalid("catalog missing".into()))?;
        let private = catalog
            .resolved_entry(&rewritten, b"Private")?
            .ok_or_else(|| Error::Invalid("private stream missing".into()))?;
        assert_eq!(rewritten.decoded_stream_value(&private)?, &image[begin..]);
        assert_eq!(actual.as_slice(), inline(b"/F /DCT", CLEAN));
        Ok(())
    }

    fn assert_singleton_scrub_preserves_pixels(
        image: &[u8],
        expected_pixels: &[u8],
        removed: usize,
        cfg: &crate::Config,
    ) -> Result<()> {
        let single = fixture(image)?.write_compact()?;
        let (single_output, single_report) = crate::optimize_pdf(&single, cfg)?;
        assert_eq!(single_report.jpeg_metadata_bytes_removed, removed);
        assert_eq!(single_report.inline_image_occurrences_externalized, 0);
        let single_document = EditDocument::from_bytes(single_output)?;
        assert_eq!(inventory_inline_jpegs(&single_document)?.markers, 0);
        let single_content =
            crate::content::page_content(&single_document, single_document.page_handles()?[0])?;
        let mut inline_pixels = None;
        crate::content_stream::visit_instructions(&single_content, |instruction| {
            if &instruction.operator[..] == b"BI"
                && let Some(Object::Stream(stream)) = instruction.operands().next()
                && let Some(config) = InlineFilterConfiguration::from_inline_image(stream.dict())
                && let Some(jpeg) = config.dct_payload(&single_document, stream.raw_data())?
            {
                inline_pixels = Some(
                    libjpeg_turbo_rs::decompress(jpeg.bytes.as_ref())
                        .map_err(|error| Error::Invalid(error.to_string()))?
                        .data,
                );
            }
            Ok(())
        })?;
        assert_eq!(inline_pixels.as_deref(), Some(expected_pixels));
        Ok(())
    }

    #[test]
    fn progressive_inline_metadata_is_removed_before_duplicate_externalization() -> Result<()> {
        use libjpeg_turbo_rs::{
            Encoder, PixelFormat,
            decode::boundary::{MarkerBoundary, find_first_sos, scan_next_boundary},
            decompress,
        };
        // A sufficiently large genuine JPEG to exercise the optimizer's
        // normal duplicate-image externalization threshold.
        let mut state = 0x1234_5678_u32;
        let pixels: Vec<u8> = (0..64 * 64 * 3)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[0]
            })
            .collect();
        let jpeg = Encoder::new(&pixels, 64, 64, PixelFormat::Rgb)
            .progressive(true)
            .encode()
            .map_err(|error| Error::Invalid(error.to_string()))?;
        assert!(jpeg.len() > 1024);
        let first =
            find_first_sos(&jpeg).ok_or_else(|| Error::Invalid("missing first scan".into()))?;
        let MarkerBoundary::Sos(second) = scan_next_boundary(&jpeg, first) else {
            return Err(Error::Invalid("missing second scan".into()));
        };
        let second = jpeg[first..second]
            .windows(2)
            .rposition(|window| window == [0xff, 0xda])
            .map(|index| first + index)
            .ok_or_else(|| Error::Invalid("missing scan boundary".into()))?;
        let private = b"\xff\xfe\x00\x08secret";
        let with_metadata = [&jpeg[..second], private, &jpeg[second..]].concat();
        let image = inline_with_size(b"/F /DCT", &with_metadata, 64);
        let mut document = fixture(&image)?;
        let before =
            decompress(&with_metadata).map_err(|error| Error::Invalid(error.to_string()))?;
        assert_eq!(
            scrub(&mut document)?.jpeg_metadata_bytes_removed,
            private.len()
        );
        let content = crate::content::page_content(&document, document.page_handles()?[0])?;
        assert_eq!(content.as_slice(), inline_with_size(b"/F /DCT", &jpeg, 64));

        let mut cfg = crate::Config::optimize_only();
        cfg.privacy.strip_jpeg_metadata = true;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>")?;
        for (page, stream) in [(3, 5), (4, 6)] {
            pdf.object(page, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> /Contents {stream} 0 R >>").as_bytes())?;
            pdf.stream(stream, b"", &image)?;
        }
        assert_singleton_scrub_preserves_pixels(&image, &before.data, private.len(), &cfg)?;

        let duplicated = pdf.finish(1)?;
        let (output, report) = crate::optimize_pdf(&duplicated, &cfg)?;
        assert_eq!(report.jpeg_metadata_bytes_removed, private.len() * 2);
        assert_eq!(report.inline_image_occurrences_externalized, 2);
        let document = EditDocument::from_bytes(output)?;
        let mut found = 0;
        for handle in document.reachable_streams_with_subtype(b"Image")? {
            let Some(stream) = document.current_value(handle)? else {
                continue;
            };
            let config = InlineFilterConfiguration::from_stream(&stream)?;
            let Some(jpeg) =
                config.dct_payload(&document, stream.stream_bytes(document.source())?)?
            else {
                continue;
            };
            assert!(strip_jpeg_metadata(jpeg.bytes.as_ref(), false).is_none());
            let after = decompress(jpeg.bytes.as_ref())
                .map_err(|error| Error::Invalid(error.to_string()))?;
            assert_eq!(before.data, after.data);
            found += 1;
        }
        assert_eq!(found, 1);
        Ok(())
    }

    #[test]
    fn shared_semantic_streams_are_scrubbed_without_mutating_other_consumers() -> Result<()> {
        let content = inline(b"/F /DCT", JPEG);
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(
            1,
            b"<< /Type /Catalog /Pages 2 0 R /Private 6 0 R /PrivateResources 5 0 R >>",
        )?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources 5 0 R /Contents [7 0 R 8 0 R] /Annots [9 0 R] >>")?;
        pdf.object(4, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources 5 0 R /Contents 7 0 R >>")?;
        pdf.object(5, b"<< /XObject << /F 6 0 R >> /Pattern << /P 10 0 R >> /Font << /T 11 0 R >> /ExtGState << /GS << /SMask << /S /Alpha /G 12 0 R >> >> >> >>")?;
        pdf.stream(6, b"/Subtype /Form /BBox [0 0 1 1]", &content)?;
        pdf.stream(7, b"", b"/F Do\n")?;
        pdf.stream(8, b"", &content)?;
        pdf.object(9, b"<< /Type /Annot /Subtype /Widget /Rect [0 0 1 1] /AP << /N << /On 13 0 R /Off 6 0 R >> /R 13 0 R >> >>")?;
        pdf.stream(
            10,
            b"/PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 1 1] /XStep 1 /YStep 1",
            &content,
        )?;
        pdf.object(
            11,
            b"<< /Type /Font /Subtype /Type3 /CharProcs << /A 14 0 R >> >>",
        )?;
        pdf.stream(
            12,
            b"/BBox [0 0 1 1] /Group << /S /Transparency >>",
            &content,
        )?;
        pdf.stream(13, b"/BBox [0 0 1 1]", &content)?;
        pdf.stream(14, b"", &content)?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let source = document.write_compact()?;
        for analysis in [
            crate::analyze_pdf_preflight(&source)?,
            crate::analyze_pdf(&source)?,
        ] {
            let risk = analysis
                .report()
                .risks
                .iter()
                .find(|risk| risk.kind == crate::RiskKind::JpegMetadata);
            assert_eq!(risk.map(|risk| risk.count), Some(6));
        }
        let stats = scrub(&mut document)?;
        assert_eq!(stats.jpeg_metadata_bytes_removed, 48);
        assert_eq!(stats.removed.get("jpeg-metadata-inline"), Some(&6));
        let original = document
            .current_value(ObjectHandle::Existing(ObjectId::new(6, 0)))?
            .ok_or_else(|| Error::Invalid("private stream missing".into()))?;
        assert_eq!(document.content_snapshot(&original)?.as_slice(), content);
        let private_resources = document
            .current_value(ObjectHandle::Existing(ObjectId::new(5, 0)))?
            .ok_or_else(|| Error::Invalid("private resource map missing".into()))?;
        let original_binding = private_resources
            .resolved_entry(&document, b"XObject")?
            .and_then(|map| map.dictionary_entry(b"F"))
            .and_then(|value| value.reference());
        assert_eq!(
            original_binding,
            Some(ObjectHandle::Existing(ObjectId::new(6, 0)))
        );
        let mut rewritten = EditDocument::from_bytes(document.write_compact()?)?;
        let (pages, nodes) = crate::preservation::preservation_page_tree_targets(&rewritten)?;
        let scopes = ContentScopes::collect(&rewritten, &pages, &nodes)?;
        for target in scopes.streams() {
            let stream = target
                .current(&rewritten)?
                .ok_or_else(|| Error::Invalid("content stream missing".into()))?;
            assert_eq!(
                rewritten.content_snapshot(&stream)?.as_slice(),
                inline(b"/F /DCT", CLEAN)
            );
        }
        assert_eq!(scrub(&mut rewritten)?.jpeg_metadata_bytes_removed, 0);
        let output = rewritten.write_compact()?;
        let analysis = crate::analyze_pdf_preflight(&output)?;
        assert!(
            !analysis
                .report()
                .risks
                .iter()
                .any(|risk| risk.kind == crate::RiskKind::JpegMetadata)
        );
        Ok(())
    }
}

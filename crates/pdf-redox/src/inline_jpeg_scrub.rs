//! Metadata-only rewrites of inline JPEGs in retained PDF content.

use crate::{
    EditDocument, ObjectHandle, OwnedDictionary, OwnedObject, Result, StreamData,
    content::decoded_content_value,
    content_stream::apply_replacements,
    direct_object::{
        DirectDictionaryView, DirectObjectTarget, DirectObjectVisitor, DirectPathStep,
        DirectWalkControl, NameMapTargets, walk_direct_output_objects,
    },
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

#[derive(Default)]
pub struct InlineJpegStats {
    pub images: usize,
    pub bytes: usize,
}

impl InlineJpegStats {
    fn add(&mut self, other: Self) {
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

fn rewrite_instruction(
    document: &EditDocument,
    content: &[u8],
    instruction: &Instruction<'_, '_>,
    aggressive: bool,
) -> Result<Option<InlineRewrite>> {
    if &instruction.operator[..] != b"BI" {
        return Ok(None);
    }
    let Some(Object::Stream(stream)) = instruction.operands().next() else {
        return Ok(None);
    };
    let Cow::Borrowed(raw) = stream.raw_data() else {
        return Ok(None);
    };
    let span = instruction.span();
    let operator = instruction.operator_span();
    // The parser exposes the borrowed payload, not its offset. Recover that
    // exact range from the same backing slice, never by searching its bytes.
    let Some(start) = raw.as_ptr().addr().checked_sub(content.as_ptr().addr()) else {
        return Ok(None);
    };
    let Some(end) = start.checked_add(raw.len()) else {
        return Ok(None);
    };
    if span.start != operator.start
        || operator.end > start
        || end > span.end
        || content.get(start..end) != Some(raw)
        || !content.get(end..span.end).is_some_and(|suffix| {
            suffix.starts_with(b"EI")
                && suffix[2..]
                    .iter()
                    .all(|byte| matches!(byte, 0 | 9 | 10 | 12 | 13 | 32))
        })
    {
        return Ok(None);
    }
    let Some(config) = InlineFilterConfiguration::from_inline_image(stream.dict()) else {
        return Ok(None);
    };
    let Ok(Some(jpeg)) = config.dct_payload(document, Cow::Borrowed(raw)) else {
        return Ok(None);
    };
    let Some(header) = content.get(operator.end..start) else {
        return Ok(None);
    };
    let Some(filter_spans) = header_filters(header) else {
        return Ok(None);
    };
    let Some((clean, removed)) = strip_jpeg_metadata(jpeg.bytes.as_ref(), aggressive) else {
        return Ok(None);
    };

    let mut output = content[span.start..operator.end].to_vec();
    if let Some(replacement) = jpeg.replacement_filters() {
        let Some(first) = filter_spans.first() else {
            return Ok(None);
        };
        let mut canonical = Vec::new();
        for (name, value) in &replacement {
            canonical.push(b' ');
            crate::writer::write_pdf_name(&mut canonical, name);
            canonical.push(b' ');
            if write_resolved_value(document, CurrentValue::Owned(value), &mut canonical).is_err() {
                return Ok(None);
            }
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
    output.extend_from_slice(&clean);
    if !clean
        .last()
        .is_some_and(|byte| matches!(byte, 0 | 9 | 10 | 12 | 13 | 32))
    {
        output.push(b'\n');
    }
    output.extend_from_slice(&content[end..span.end]);
    Ok(Some(InlineRewrite {
        span,
        instruction: output,
        removed,
    }))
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

fn scrub_content(
    document: &EditDocument,
    input: &[u8],
    aggressive: bool,
) -> Result<Option<(Vec<u8>, InlineJpegStats)>> {
    let mut iter = UntypedIter::new(input);
    let mut rewrites = Vec::new();
    while let Some(instruction) = iter.next() {
        if let Some(rewrite) = rewrite_instruction(document, input, &instruction, aggressive)? {
            rewrites.push(rewrite);
        }
    }
    if rewrites.is_empty() || !iter.is_at_end() {
        return Ok(None);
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
        return Ok(None);
    };
    if !boundaries_preserved(input, &output, &rewrites) {
        return Ok(None);
    }
    let stats = InlineJpegStats {
        images: rewrites.len(),
        bytes: rewrites.iter().map(|rewrite| rewrite.removed).sum(),
    };
    Ok(Some((output, stats)))
}

/// A slot is the direct location of a semantic reference, while a target is
/// the actual stream after resolving its aliases. Keep both: copying a stream
/// must not redirect unrelated consumers of the original object.
fn child(parent: &DirectObjectTarget, name: &[u8]) -> DirectObjectTarget {
    let mut target = parent.clone();
    target.path.push(DirectPathStep::DictKey(name.to_vec()));
    target
}

type StreamSlots = BTreeMap<DirectObjectTarget, BTreeSet<DirectObjectTarget>>;

#[derive(Default)]
struct ContentInventory {
    maps: NameMapTargets,
    owners: BTreeSet<DirectObjectTarget>,
}

impl DirectObjectVisitor for ContentInventory {
    fn visit_dictionary(
        &mut self,
        _document: &EditDocument,
        root: ObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        self.maps.record(root, path, dictionary);
        if [b"Resources".as_slice(), b"DR", b"CharProcs", b"AP", b"G"]
            .iter()
            .any(|key| dictionary.raw_value(key).is_some())
        {
            self.owners.insert(DirectObjectTarget {
                root,
                path: path.to_vec(),
            });
        }
        Ok(DirectWalkControl::Descend)
    }

    fn visit_source_stream_length(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
enum StreamRole {
    Form,
    Pattern,
    Content,
}

fn collect_stream(
    document: &EditDocument,
    slot: DirectObjectTarget,
    role: StreamRole,
    streams: &mut StreamSlots,
) -> Result<()> {
    let Some((target, value)) = slot.clone().resolve(document)? else {
        return Ok(());
    };
    if !value.is_stream() {
        return Ok(());
    }
    let eligible = match role {
        StreamRole::Form => value.resolved_name_is(document, b"Subtype", b"Form")?,
        StreamRole::Pattern => matches!(
            value
                .resolved_entry(document, b"PatternType")?
                .and_then(|value| value.number()),
            Some(crate::source::NumericValue::Integer(1))
        ),
        StreamRole::Content => true,
    };
    if eligible {
        streams.entry(target).or_default().insert(slot);
    }
    Ok(())
}

fn collect_map_streams(
    document: &EditDocument,
    map: DirectObjectTarget,
    role: StreamRole,
    streams: &mut StreamSlots,
) -> Result<()> {
    let Some((map, value)) = map.resolve(document)? else {
        return Ok(());
    };
    if let Some(entries) = value.dictionary_entries() {
        for (name, _) in entries {
            collect_stream(document, child(&map, name.as_ref()), role, streams)?;
        }
    }
    Ok(())
}

fn collect_appearances(
    document: &EditDocument,
    owner: &DirectObjectTarget,
    streams: &mut StreamSlots,
) -> Result<()> {
    let Some((map, value)) = child(owner, b"AP").resolve(document)? else {
        return Ok(());
    };
    for key in [b"N".as_slice(), b"R", b"D"] {
        if value.dictionary_entry(key).is_none() {
            continue;
        }
        let slot = child(&map, key);
        let Some((_, value)) = slot.clone().resolve(document)? else {
            continue;
        };
        if value.is_stream() {
            collect_stream(document, slot, StreamRole::Content, streams)?;
        } else if value.is_dictionary() {
            collect_map_streams(document, slot, StreamRole::Content, streams)?;
        }
    }
    Ok(())
}

fn annotation_targets(
    document: &EditDocument,
    pages: &[DirectObjectTarget],
) -> Result<BTreeSet<DirectObjectTarget>> {
    let mut annotations = BTreeSet::new();
    for page in pages {
        let Some((array, value)) = child(page, b"Annots").resolve(document)? else {
            continue;
        };
        if let Some(items) = value.array_items() {
            for (index, _) in items.enumerate() {
                let mut target = array.clone();
                target.path.push(DirectPathStep::ArrayIndex(index));
                if let Some((target, value)) = target.resolve(document)?
                    && value.is_dictionary()
                {
                    annotations.insert(target);
                }
            }
        }
    }
    Ok(annotations)
}

fn content_stream_slots(
    document: &EditDocument,
    pages: &[DirectObjectTarget],
) -> Result<StreamSlots> {
    let mut inventory = ContentInventory::default();
    walk_direct_output_objects(document, &mut inventory)?;
    let maps = inventory.maps.finish(document)?;
    let annotations = annotation_targets(document, pages)?;
    let mut streams = StreamSlots::new();
    for owner in inventory.owners {
        if maps.contains(&owner) {
            continue;
        }
        let Some(value) = owner.current(document)? else {
            continue;
        };
        for key in [b"Resources".as_slice(), b"DR"] {
            if value.dictionary_entry(key).is_none() {
                continue;
            }
            let Some((resources, _)) = child(&owner, key).resolve(document)? else {
                continue;
            };
            for (key, role) in [
                (b"XObject".as_slice(), StreamRole::Form),
                (b"Pattern".as_slice(), StreamRole::Pattern),
            ] {
                collect_map_streams(document, child(&resources, key), role, &mut streams)?;
            }
        }
        if value.resolved_name_is(document, b"Subtype", b"Type3")? {
            collect_map_streams(
                document,
                child(&owner, b"CharProcs"),
                StreamRole::Content,
                &mut streams,
            )?;
        }
        if value.dictionary_entry(b"AP").is_some()
            && (annotations.contains(&owner)
                || value.resolved_name_is(document, b"Type", b"Annot")?
                || value.resolved_name_is(document, b"Subtype", b"Widget")?)
        {
            collect_appearances(document, &owner, &mut streams)?;
        }
        if value.resolved_name_is(document, b"S", b"Alpha")?
            || value.resolved_name_is(document, b"S", b"Luminosity")?
        {
            collect_stream(
                document,
                child(&owner, b"G"),
                StreamRole::Content,
                &mut streams,
            )?;
        }
    }
    Ok(streams)
}

struct StreamRewrite {
    target: DirectObjectTarget,
    slots: BTreeSet<DirectObjectTarget>,
    object: OwnedObject,
    stats: InlineJpegStats,
}

/// Plan before mutating, then allocate one replacement per shared stream.
/// Redirect slots in copied enclosing streams rather than in their old
/// dictionaries, preserving unrelated consumers of the original stream.
pub fn scrub_inline_jpegs(
    document: &mut EditDocument,
    aggressive: bool,
) -> Result<InlineJpegStats> {
    let mut stats = InlineJpegStats::default();
    let (page_targets, _) = crate::preservation::preservation_page_tree_targets(document)?;
    let mut pages = Vec::new();
    for page in &page_targets {
        let Some(value) = page.current(document)? else {
            continue;
        };
        let Some(contents) = value.dictionary_entry(b"Contents") else {
            continue;
        };
        let Ok(content) = decoded_content_value(document, contents) else {
            continue;
        };
        if let Some((output, delta)) = scrub_content(document, &content, aggressive)? {
            pages.push((page.clone(), output, delta));
        }
    }
    let mut plans = Vec::new();
    for (target, slots) in content_stream_slots(document, &page_targets)? {
        let Some(value) = target.current(document)? else {
            continue;
        };
        let Ok(content) = document.content_snapshot(&value) else {
            continue;
        };
        let Some((output, delta)) = scrub_content(document, &content, aggressive)? else {
            continue;
        };
        let OwnedObject::Stream { mut dictionary, .. } = value.into_cow().into_owned() else {
            continue;
        };
        dictionary.remove(b"Filter".as_slice());
        dictionary.remove(b"DecodeParms".as_slice());
        plans.push(StreamRewrite {
            target,
            slots,
            stats: delta,
            object: OwnedObject::Stream {
                dictionary,
                data: StreamData::Owned(output.into()),
            },
        });
    }

    let mut copies = BTreeMap::new();
    let mut redirects = Vec::new();
    for plan in plans {
        let replacement = ObjectHandle::New(document.add_object(plan.object));
        if plan.target.path.is_empty() {
            copies.insert(plan.target.root, replacement);
        }
        redirects.extend(plan.slots.into_iter().map(|slot| (slot, replacement)));
        stats.add(plan.stats);
    }
    for (mut slot, replacement) in redirects {
        if let Some(&copy) = copies.get(&slot.root) {
            slot.root = copy;
        }
        let Some(value) = slot.edit(document)? else {
            return Err(crate::Error::Invalid(
                "inline JPEG content binding disappeared".into(),
            ));
        };
        *value = OwnedObject::Reference(replacement);
    }
    for (page, output, delta) in pages {
        let stream = ObjectHandle::New(document.add_object(OwnedObject::Stream {
            dictionary: OwnedDictionary::new(),
            data: StreamData::Owned(output.into()),
        }));
        let Some(dictionary) = page.dictionary_mut(document)? else {
            return Err(crate::Error::Invalid("inline JPEG page disappeared".into()));
        };
        dictionary.insert(b"Contents".to_vec(), OwnedObject::Reference(stream));
        stats.add(delta);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Error, ObjectId, PrivacyConfig, scrub::scrub_edit_document_cos_privacy,
        test_support::ClassicPdfBuilder,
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
        let mut hex = Vec::new();
        for byte in JPEG {
            use std::io::Write as _;
            write!(&mut hex, "{byte:02X}").map_err(|error| Error::Invalid(error.to_string()))?;
        }
        hex.push(b'>');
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
    fn inline_scrub_covers_direct_page_and_split_content_array() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 5 0 R >>] /Count 1 >>")?;
        pdf.stream(3, b"", b"q 1 0 0 1 0 0 cm")?;
        let image = inline(b"/F /DCT", JPEG);
        let begin = image
            .windows(2)
            .position(|bytes| bytes == b"BI")
            .ok_or_else(|| Error::Invalid("missing fixture image".into()))?;
        pdf.stream(4, b"", &image[begin..])?;
        pdf.object(5, b"[3 0 R 4 0 R]")?;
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
        assert_eq!(actual.as_slice(), inline(b"/F /DCT", CLEAN));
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
        let duplicated = fixture(&[image.as_slice(), &image].concat())?.write_compact()?;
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
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /Private 6 0 R >>")?;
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
        let stats = scrub(&mut document)?;
        assert_eq!(stats.jpeg_metadata_bytes_removed, 48);
        assert_eq!(stats.removed.get("jpeg-metadata-inline"), Some(&6));
        let original = document
            .current_value(ObjectHandle::Existing(ObjectId::new(6, 0)))?
            .ok_or_else(|| Error::Invalid("private stream missing".into()))?;
        assert_eq!(document.content_snapshot(&original)?.as_slice(), content);
        let mut rewritten = EditDocument::from_bytes(document.write_compact()?)?;
        let (pages, _) = crate::preservation::preservation_page_tree_targets(&rewritten)?;
        for (target, _) in content_stream_slots(&rewritten, &pages)? {
            let stream = target
                .current(&rewritten)?
                .ok_or_else(|| Error::Invalid("content stream missing".into()))?;
            assert_eq!(
                rewritten.content_snapshot(&stream)?.as_slice(),
                inline(b"/F /DCT", CLEAN)
            );
        }
        assert_eq!(scrub(&mut rewritten)?.jpeg_metadata_bytes_removed, 0);
        Ok(())
    }
}

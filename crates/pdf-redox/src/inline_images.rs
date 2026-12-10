use crate::{
    EditDocument, ObjectHandle, OwnedDictionary, OwnedObject, Result, StreamData,
    content::{
        PageRewriteResult, form_content, form_resources, page_content, page_resources,
        replace_page_content,
    },
    cos_fingerprint::{hash_len_prefixed, hash_resolved_owned_dictionary},
};
use hayro_syntax::{content::UntypedIter, object::Object as HayroObject};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};

type InlineImageFingerprint = [u8; 32];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DuplicateInlineImageStats {
    pub fingerprints_selected: usize,
    pub occurrences_externalized: usize,
    pub xobjects_created: usize,
    pub xobject_references_reused: usize,
    pub duplicate_payload_bytes: usize,
}

const MIN_DUPLICATE_INLINE_IMAGE_WASTE_BYTES: usize = 1024;

#[derive(Debug, Clone)]
struct DetachedInlineImage {
    name: Vec<u8>,
    dictionary: OwnedDictionary,
    data: Vec<u8>,
    fingerprint: InlineImageFingerprint,
    original_inline: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct DetachedInlineImageRewrite {
    content: Vec<u8>,
    images: Vec<DetachedInlineImage>,
    externalized_occurrences: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContentTarget {
    Page(ObjectHandle),
    Form(ObjectHandle),
}

#[derive(Debug)]
struct TargetSummary {
    target: ContentTarget,
    resources: OwnedDictionary,
    content: std::sync::Arc<Vec<u8>>,
    counts: HashMap<InlineImageFingerprint, (usize, usize)>,
}

fn direct_resource_names(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeSet<Vec<u8>>> {
    let mut names = BTreeSet::new();
    for value in resources.values() {
        let Some(value) = document.resolve_owned_value(value)? else {
            continue;
        };
        let Some(dictionary) = value.as_dictionary() else {
            continue;
        };
        names.extend(dictionary.keys().cloned());
    }
    Ok(names)
}

fn canonical_filter(name: &[u8]) -> Option<&'static [u8]> {
    Some(match name {
        b"AHx" | b"ASCIIHexDecode" => b"ASCIIHexDecode",
        b"A85" | b"ASCII85Decode" => b"ASCII85Decode",
        b"LZW" | b"LZWDecode" => b"LZWDecode",
        b"Fl" | b"FlateDecode" => b"FlateDecode",
        b"RL" | b"RunLengthDecode" => b"RunLengthDecode",
        b"CCF" | b"CCITTFaxDecode" => b"CCITTFaxDecode",
        b"DCT" | b"DCTDecode" => b"DCTDecode",
        b"JBIG2Decode" => b"JBIG2Decode",
        b"JPXDecode" => b"JPXDecode",
        _ => return None,
    })
}

fn normalize_filter(value: &mut OwnedObject) -> bool {
    fn normalize_name(value: &mut OwnedObject) -> bool {
        let OwnedObject::Name(name) = value else {
            return false;
        };
        let Some(canonical) = canonical_filter(name) else {
            return false;
        };
        *name = canonical.to_vec();
        true
    }
    match value {
        OwnedObject::Array(values) => values.iter_mut().all(normalize_name),
        _ => normalize_name(value),
    }
}

fn canonical_device_color(name: &[u8]) -> Option<&'static [u8]> {
    Some(match name {
        b"G" | b"DeviceGray" => b"DeviceGray",
        b"RGB" | b"DeviceRGB" => b"DeviceRGB",
        b"CMYK" | b"DeviceCMYK" => b"DeviceCMYK",
        _ => return None,
    })
}

/// Normalize only the slots containing color-space definitions. Names in a
/// Separation or DeviceN colorant list, for example, are not abbreviations.
fn normalize_color_space(mut value: &mut OwnedObject) -> bool {
    loop {
        match value {
            OwnedObject::Name(name) => {
                let Some(canonical) = canonical_device_color(name) else {
                    return false;
                };
                *name = canonical.to_vec();
                return true;
            }
            // Indirect nested definitions retain their original explicit
            // reference; the semantic fingerprint resolves their graph.
            OwnedObject::Reference(_) => return true,
            OwnedObject::Array(values) => {
                let len = values.len();
                let Some(OwnedObject::Name(kind)) = values.first_mut() else {
                    return false;
                };
                let base = match kind.as_slice() {
                    b"I" | b"Indexed" if len == 4 => {
                        *kind = b"Indexed".to_vec();
                        1
                    }
                    b"Separation" if len == 4 => 2,
                    b"DeviceN" if matches!(len, 4 | 5) => 2,
                    b"ICCBased" | b"CalGray" | b"CalRGB" | b"Lab" if len == 2 => return true,
                    _ => return false,
                };
                value = &mut values[base];
            }
            _ => return false,
        }
    }
}

fn converted_color_space(
    document: &EditDocument,
    resources: &OwnedDictionary,
    mut value: OwnedObject,
) -> Result<Option<OwnedObject>> {
    if let OwnedObject::Name(name) = &value
        && canonical_device_color(name).is_none()
    {
        let Some(color_spaces) = resources.get(b"ColorSpace".as_slice()) else {
            return Ok(None);
        };
        let Some(color_spaces) = document.resolve_owned_value_cow(color_spaces)? else {
            return Ok(None);
        };
        let OwnedObject::Dictionary(color_spaces) = color_spaces.as_ref() else {
            return Ok(None);
        };
        let Some(definition) = color_spaces.get(name.as_slice()) else {
            return Ok(None);
        };
        let Some(definition) = document.resolve_owned_value_cow(definition)? else {
            return Ok(None);
        };
        value = definition.into_owned();
    }
    Ok(normalize_color_space(&mut value).then_some(value))
}

fn converted_inline_dictionary(
    document: &EditDocument,
    resources: &OwnedDictionary,
    dictionary: &hayro_syntax::object::Dict<'_>,
) -> Result<Option<OwnedDictionary>> {
    let source = crate::source::owned_stream_dictionary(dictionary);
    let mut out = OwnedDictionary::new();
    for (key, mut value) in source {
        let target = match key.as_slice() {
            b"BPC" => b"BitsPerComponent".as_slice(),
            b"CS" => b"ColorSpace".as_slice(),
            b"D" => b"Decode".as_slice(),
            b"DP" => b"DecodeParms".as_slice(),
            b"F" => b"Filter".as_slice(),
            b"H" => b"Height".as_slice(),
            b"IM" => b"ImageMask".as_slice(),
            b"I" => b"Interpolate".as_slice(),
            b"W" => b"Width".as_slice(),
            _ => key.as_slice(),
        };
        // Abbreviation collisions have potentially type-dependent precedence
        // in consumers. Do not select one arbitrarily during conversion.
        if out.contains_key(target) {
            return Ok(None);
        }
        if target == b"Filter" && !normalize_filter(&mut value) {
            return Ok(None);
        }
        if target == b"ColorSpace" {
            let Some(resolved) = converted_color_space(document, resources, value)? else {
                return Ok(None);
            };
            value = resolved;
        }
        if target != b"Length" {
            out.insert(target.to_vec(), value);
        }
    }
    out.insert(b"Type".to_vec(), OwnedObject::Name(b"XObject".to_vec()));
    out.insert(b"Subtype".to_vec(), OwnedObject::Name(b"Image".to_vec()));
    Ok(Some(out))
}

fn semantic_fingerprint(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    data: &[u8],
) -> Result<Option<InlineImageFingerprint>> {
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, b"inline-image-semantic");
    if !hash_resolved_owned_dictionary(document, &mut hasher, dictionary)? {
        return Ok(None);
    }
    hash_len_prefixed(&mut hasher, data);
    Ok(Some(hasher.finalize().into()))
}

fn collect_targets(document: &EditDocument, pages: &[ObjectHandle]) -> Result<Vec<ContentTarget>> {
    let mut targets = BTreeSet::new();
    for &page in pages {
        targets.insert(ContentTarget::Page(page));
    }
    for handle in document.reachable_streams_with_subtype(b"Form")? {
        targets.insert(ContentTarget::Form(handle));
    }
    Ok(targets.into_iter().collect())
}

fn inspect_inline_images(
    document: &EditDocument,
    resources: &OwnedDictionary,
    content: &[u8],
) -> Result<HashMap<InlineImageFingerprint, (usize, usize)>> {
    let mut counts = HashMap::new();
    let mut iter = UntypedIter::new(content);
    while let Some(instruction) = iter.next() {
        if &instruction.operator[..] != b"BI" {
            continue;
        }
        let Some(HayroObject::Stream(stream)) = instruction.operands().next() else {
            continue;
        };
        let data = stream.raw_data();
        let Some(dictionary) = converted_inline_dictionary(document, resources, stream.dict())?
        else {
            continue;
        };
        if let Some(fingerprint) = semantic_fingerprint(document, &dictionary, data.as_ref())? {
            let entry = counts.entry(fingerprint).or_insert((0usize, data.len()));
            entry.0 = entry.0.saturating_add(1);
        }
    }
    Ok(counts)
}

fn next_inline_name(resource_names: &mut BTreeSet<Vec<u8>>, suffix: &mut usize) -> Vec<u8> {
    loop {
        let name = format!("IIm{}", *suffix).into_bytes();
        *suffix = suffix.saturating_add(1);
        if resource_names.insert(name.clone()) {
            return name;
        }
    }
}

fn rewrite_inline_images(
    document: &EditDocument,
    resources: &OwnedDictionary,
    content: &[u8],
    mut resource_names: BTreeSet<Vec<u8>>,
    selected: Option<&HashSet<InlineImageFingerprint>>,
) -> Result<DetachedInlineImageRewrite> {
    let mut iter = UntypedIter::new(content);
    let mut output = Vec::with_capacity(content.len());
    let mut cursor = 0usize;
    let mut local_names = HashMap::<InlineImageFingerprint, Vec<u8>>::new();
    let mut images = Vec::new();
    let mut externalized_occurrences = 0usize;
    let mut suffix = 1usize;

    while let Some(instruction) = iter.next() {
        if &instruction.operator[..] != b"BI" {
            continue;
        }
        let Some(HayroObject::Stream(stream)) = instruction.operands().next() else {
            continue;
        };
        let data = stream.raw_data();
        let Some(dictionary) = converted_inline_dictionary(document, resources, stream.dict())?
        else {
            continue;
        };
        let Some(fingerprint) = semantic_fingerprint(document, &dictionary, data.as_ref())? else {
            continue;
        };
        if selected.is_some_and(|selected| !selected.contains(&fingerprint)) {
            continue;
        }
        let span = instruction.span();
        if span.start < cursor || span.end > content.len() {
            continue;
        }
        let span_end = span.end;
        let original_inline = if selected.is_none() {
            content[span.clone()].to_vec()
        } else {
            Vec::new()
        };
        output.extend_from_slice(&content[cursor..span.start]);
        let name = local_names.get(&fingerprint).cloned().unwrap_or_else(|| {
            let name = next_inline_name(&mut resource_names, &mut suffix);
            local_names.insert(fingerprint, name.clone());
            images.push(DetachedInlineImage {
                name: name.clone(),
                dictionary,
                data: data.into_owned(),
                fingerprint,
                original_inline,
            });
            name
        });
        output.push(b'/');
        output.extend_from_slice(&name);
        output.extend_from_slice(b" Do\n");
        cursor = span_end;
        externalized_occurrences = externalized_occurrences.saturating_add(1);
    }
    output.extend_from_slice(&content[cursor..]);
    Ok(DetachedInlineImageRewrite {
        content: output,
        images,
        externalized_occurrences,
    })
}

fn summary_for_target(
    document: &EditDocument,
    target: ContentTarget,
) -> Result<Option<TargetSummary>> {
    let resources = match target {
        ContentTarget::Page(page) => page_resources(document, page)?,
        ContentTarget::Form(form) => form_resources(document, form)?,
    };
    let Some(resources) = resources else {
        return Ok(None);
    };
    let content = match target {
        ContentTarget::Page(page) => page_content(document, page)?,
        ContentTarget::Form(form) => form_content(document, form)?,
    };
    let counts = inspect_inline_images(document, &resources, &content)?;
    Ok(Some(TargetSummary {
        target,
        resources,
        content,
        counts,
    }))
}

fn image_stream(
    document: &mut EditDocument,
    dictionary: OwnedDictionary,
    data: Vec<u8>,
) -> ObjectHandle {
    ObjectHandle::New(document.add_object(OwnedObject::Stream {
        dictionary,
        data: StreamData::Owned(data.into()),
    }))
}

#[derive(Debug)]
pub struct InstalledInlineImage {
    name: Vec<u8>,
    handle: ObjectHandle,
    original_inline: Vec<u8>,
}

fn install_rewrite(
    document: &mut EditDocument,
    target: ContentTarget,
    mut resources: OwnedDictionary,
    rewrite: DetachedInlineImageRewrite,
    xobjects_by_fingerprint: &mut HashMap<InlineImageFingerprint, ObjectHandle>,
    stats: &mut DuplicateInlineImageStats,
) -> Result<Vec<InstalledInlineImage>> {
    if rewrite.externalized_occurrences == 0 {
        return Ok(Vec::new());
    }
    let mut installed = Vec::with_capacity(rewrite.images.len());
    let mut xobjects = match resources.get(b"XObject".as_slice()) {
        Some(value) => match document.resolve_owned_value(value)? {
            Some(OwnedObject::Dictionary(dictionary)) => dictionary,
            _ => OwnedDictionary::new(),
        },
        None => OwnedDictionary::new(),
    };
    for image in rewrite.images {
        let DetachedInlineImage {
            name,
            dictionary,
            data,
            fingerprint,
            original_inline,
        } = image;
        let handle = if let Some(handle) = xobjects_by_fingerprint.get(&fingerprint).copied() {
            stats.xobject_references_reused = stats.xobject_references_reused.saturating_add(1);
            handle
        } else {
            let handle = image_stream(document, dictionary, data);
            xobjects_by_fingerprint.insert(fingerprint, handle);
            stats.xobjects_created = stats.xobjects_created.saturating_add(1);
            handle
        };
        xobjects.insert(name.clone(), OwnedObject::Reference(handle));
        installed.push(InstalledInlineImage {
            name,
            handle,
            original_inline,
        });
    }
    resources.insert(b"XObject".to_vec(), OwnedObject::Dictionary(xobjects));
    match target {
        ContentTarget::Page(page) => {
            let stream = ObjectHandle::New(document.add_object(OwnedObject::Stream {
                dictionary: OwnedDictionary::new(),
                data: StreamData::Owned(rewrite.content.into()),
            }));
            let object = document.edit_handle(page)?;
            if let Some(dictionary) = object.as_dictionary_mut() {
                dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
                dictionary.insert(b"Contents".to_vec(), OwnedObject::Reference(stream));
            }
        }
        ContentTarget::Form(form) => {
            let object = document.edit_handle(form)?;
            if let OwnedObject::Stream { dictionary, data } = object {
                dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
                dictionary.remove(b"Filter".as_slice());
                dictionary.remove(b"DecodeParms".as_slice());
                dictionary.remove(b"Length".as_slice());
                *data = StreamData::Owned(rewrite.content.into());
            }
        }
    }
    stats.occurrences_externalized = stats
        .occurrences_externalized
        .saturating_add(rewrite.externalized_occurrences);
    Ok(installed)
}

pub fn externalize_duplicate_inline_images(
    document: &mut EditDocument,
    pages: &[ObjectHandle],
) -> Result<PageRewriteResult<DuplicateInlineImageStats>> {
    let mut summaries = Vec::new();
    let mut aggregate: HashMap<InlineImageFingerprint, (usize, usize, usize)> = HashMap::new();
    for target in collect_targets(document, pages)? {
        let Some(summary) = summary_for_target(document, target)? else {
            continue;
        };
        for (&fingerprint, &(count, bytes)) in &summary.counts {
            let entry = aggregate.entry(fingerprint).or_insert((0, bytes, 0));
            entry.0 = entry.0.saturating_add(count);
            entry.1 = bytes;
            entry.2 = entry.2.saturating_add(1);
        }
        summaries.push(summary);
    }
    let selected: HashSet<_> = aggregate
        .iter()
        .filter_map(|(fingerprint, &(count, bytes, scopes))| {
            let wasted = count.saturating_sub(1).saturating_mul(bytes);
            (count >= 2 && scopes >= 2 && wasted >= MIN_DUPLICATE_INLINE_IMAGE_WASTE_BYTES)
                .then_some(*fingerprint)
        })
        .collect();
    let mut result = PageRewriteResult {
        stats: DuplicateInlineImageStats {
            fingerprints_selected: selected.len(),
            duplicate_payload_bytes: selected
                .iter()
                .filter_map(|fingerprint| aggregate.get(fingerprint))
                .map(|&(count, bytes, _)| count.saturating_sub(1).saturating_mul(bytes))
                .sum(),
            ..DuplicateInlineImageStats::default()
        },
        ..PageRewriteResult::default()
    };
    if selected.is_empty() {
        return Ok(result);
    }
    let mut xobjects_by_fingerprint = HashMap::new();
    for summary in summaries {
        if !summary
            .counts
            .keys()
            .any(|fingerprint| selected.contains(fingerprint))
        {
            continue;
        }
        let names = direct_resource_names(document, &summary.resources)?;
        let rewrite = rewrite_inline_images(
            document,
            &summary.resources,
            &summary.content,
            names,
            Some(&selected),
        )?;
        let target = summary.target;
        let occurrences_before = result.stats.occurrences_externalized;
        let _ = install_rewrite(
            document,
            target,
            summary.resources,
            rewrite,
            &mut xobjects_by_fingerprint,
            &mut result.stats,
        )?;
        if result.stats.occurrences_externalized > occurrences_before
            && let ContentTarget::Page(page) = target
        {
            result.rewritten_pages.insert(page);
        }
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FragmentedInlineExternalizationStats {
    pub scopes_rewritten: usize,
    pub occurrences_externalized: usize,
    pub xobjects_created: usize,
    pub xobject_references_reused: usize,
}

#[derive(Debug)]
pub struct FragmentedInlineStaging {
    target: ContentTarget,
    images: Vec<InstalledInlineImage>,
}

impl FragmentedInlineStaging {
    pub(crate) const fn target(&self) -> ContentTarget {
        self.target
    }

    pub(crate) fn contains_resource_name(&self, name: &[u8]) -> bool {
        self.images
            .iter()
            .any(|image| image.name.as_slice() == name)
    }

    pub(crate) fn restore_all_references(&self, content: &[u8]) -> Option<Vec<u8>> {
        let replacements = self
            .images
            .iter()
            .map(|image| (image.name.clone(), image.original_inline.clone()))
            .collect::<HashMap<_, _>>();
        restore_staged_inline_references(content, &replacements).map(|(content, _)| content)
    }
}

#[derive(Debug, Default)]
pub struct FragmentedInlineExternalization {
    pub stats: FragmentedInlineExternalizationStats,
    pub(crate) staging: Option<FragmentedInlineStaging>,
}

pub fn externalize_fragmented_inline_target(
    document: &mut EditDocument,
    target: ContentTarget,
    min_occurrences: usize,
) -> Result<FragmentedInlineExternalization> {
    let mut result = FragmentedInlineExternalization::default();
    let resources = match target {
        ContentTarget::Page(page) => page_resources(document, page)?,
        ContentTarget::Form(form) => form_resources(document, form)?,
    };
    let Some(resources) = resources else {
        return Ok(result);
    };
    let content = match target {
        ContentTarget::Page(page) => page_content(document, page)?,
        ContentTarget::Form(form) => form_content(document, form)?,
    };
    let names = direct_resource_names(document, &resources)?;
    let rewrite = rewrite_inline_images(document, &resources, &content, names, None)?;
    if rewrite.externalized_occurrences < min_occurrences {
        return Ok(result);
    }
    let mut local_xobjects = HashMap::new();
    let mut stats = DuplicateInlineImageStats::default();
    let installed = install_rewrite(
        document,
        target,
        resources,
        rewrite,
        &mut local_xobjects,
        &mut stats,
    )?;
    result.staging = Some(FragmentedInlineStaging {
        target,
        images: installed,
    });
    result.stats.scopes_rewritten = 1;
    result.stats.occurrences_externalized = stats.occurrences_externalized;
    result.stats.xobjects_created = stats.xobjects_created;
    result.stats.xobject_references_reused = stats.xobject_references_reused;
    Ok(result)
}

fn used_xobject_names(content: &[u8]) -> Option<BTreeSet<Vec<u8>>> {
    let mut used = BTreeSet::new();
    let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
        if &instruction.operator[..] == b"Do"
            && let Some(name) = instruction
                .operands()
                .next()
                .and_then(crate::content_stream::operand_name)
        {
            used.insert(name.to_vec());
        }
        Ok(())
    })
    .ok()?;
    (!incomplete).then_some(used)
}

fn restore_staged_inline_references(
    content: &[u8],
    replacements: &HashMap<Vec<u8>, Vec<u8>>,
) -> Option<(Vec<u8>, usize)> {
    if replacements.is_empty() {
        return Some((content.to_vec(), 0));
    }
    let mut spans = Vec::<(usize, usize, Vec<u8>)>::new();
    let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
        if &instruction.operator[..] == b"Do"
            && let Some(name) = instruction
                .operands()
                .next()
                .and_then(crate::content_stream::operand_name)
            && let Some(original) = replacements.get(name)
        {
            let span = instruction.span();
            spans.push((span.start, span.end, original.clone()));
        }
        Ok(())
    })
    .ok()?;
    if incomplete {
        return None;
    }
    if spans.is_empty() {
        return Some((content.to_vec(), 0));
    }
    spans.sort_unstable_by_key(|(start, _, _)| *start);
    let mut output = Vec::with_capacity(content.len());
    let mut cursor = 0usize;
    for (start, end, original) in &spans {
        if *start < cursor || *end > content.len() || *start > *end {
            return None;
        }
        output.extend_from_slice(&content[cursor..*start]);
        output.extend_from_slice(original);
        cursor = *end;
    }
    output.extend_from_slice(&content[cursor..]);
    Some((output, spans.len()))
}

#[derive(Debug, Default)]
pub struct FragmentedInlineCleanup {
    pub xobject_entries_removed: usize,
    pub occurrences_restored: usize,
    pub(crate) restored_targets: BTreeSet<ContentTarget>,
}

/// Roll back fragmented-inline staging that raster reconstruction did not
/// consume, then remove the temporary `XObject` bindings. A staged `Do` that is
/// still present after all plans have run is a failed speculation; restoring
/// its original `BI ... EI` bytes keeps raster normalization from bloating the
/// output merely to discover that no safe merge exists.
pub fn cleanup_fragmented_inline_staging(
    document: &mut EditDocument,
    staging: &[FragmentedInlineStaging],
) -> Result<FragmentedInlineCleanup> {
    let mut result = FragmentedInlineCleanup::default();
    for staged in staging {
        let target = staged.target;
        let mut resources = match target {
            ContentTarget::Page(page) => page_resources(document, page)?,
            ContentTarget::Form(form) => form_resources(document, form)?,
        }
        .unwrap_or_default();
        let Some(value) = resources.get(b"XObject".as_slice()).cloned() else {
            continue;
        };
        let Some(OwnedObject::Dictionary(mut xobjects)) = document.resolve_owned_value(&value)?
        else {
            continue;
        };
        let mut replacements = HashMap::<Vec<u8>, Vec<u8>>::new();
        for image in &staged.images {
            let still_bound = matches!(
                xobjects.get(image.name.as_slice()),
                Some(OwnedObject::Reference(handle)) if *handle == image.handle
            );
            if still_bound {
                replacements.insert(image.name.clone(), image.original_inline.clone());
            }
        }
        let content = match target {
            ContentTarget::Page(page) => page_content(document, page)?,
            ContentTarget::Form(form) => form_content(document, form)?,
        };
        let Some((rewritten, restored)) = restore_staged_inline_references(&content, &replacements)
        else {
            continue;
        };
        let Some(used_xobjects) = used_xobject_names(&rewritten) else {
            continue;
        };
        let before = xobjects.len();
        xobjects.retain(|name, value| {
            let staged_binding = staged.images.iter().any(|image| {
                image.name.as_slice() == name.as_slice()
                    && matches!(value, OwnedObject::Reference(handle) if *handle == image.handle)
            });
            !staged_binding || used_xobjects.contains(name)
        });
        let removed_here = before.saturating_sub(xobjects.len());
        result.xobject_entries_removed =
            result.xobject_entries_removed.saturating_add(removed_here);
        resources.insert(b"XObject".to_vec(), OwnedObject::Dictionary(xobjects));

        match target {
            ContentTarget::Page(page) => {
                if restored != 0 {
                    replace_page_content(document, page, rewritten)?;
                    result.occurrences_restored =
                        result.occurrences_restored.saturating_add(restored);
                    result.restored_targets.insert(target);
                }
                let object = document.edit_handle(page)?;
                if let Some(dictionary) = object.as_dictionary_mut() {
                    dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
                }
            }
            ContentTarget::Form(form) => {
                let object = document.edit_handle(form)?;
                if let OwnedObject::Stream { dictionary, data } = object {
                    dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
                    if restored != 0 {
                        dictionary.remove(b"Filter".as_slice());
                        dictionary.remove(b"DecodeParms".as_slice());
                        dictionary.remove(b"Length".as_slice());
                        *data = StreamData::Owned(rewritten.into());
                        result.occurrences_restored =
                            result.occurrences_restored.saturating_add(restored);
                        result.restored_targets.insert(target);
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_externalization_reports_only_page_rewrites() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut inline = b"BI /W 40 /H 40 /CS /G /BPC 8 ID\n".to_vec();
        inline.extend(std::iter::repeat_n(0x7f, 40 * 40));
        inline.extend_from_slice(b"\nEI\n");
        let mut page_content = inline.clone();
        page_content.extend_from_slice(b"/Fm1 Do\n");

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /Fm1 5 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", &page_content)?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources <<>>",
            &inline,
        )?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;

        let result = externalize_duplicate_inline_images(&mut document, &pages)?;

        assert_eq!(result.stats.fingerprints_selected, 1);
        assert_eq!(result.stats.occurrences_externalized, 2);
        assert_eq!(result.stats.xobjects_created, 1);
        assert_eq!(result.rewritten_pages, BTreeSet::from([pages[0]]));
        Ok(())
    }

    fn inline_color_fixture() -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(
            2,
            b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] /Count 6 >>",
        )?;
        for (page, color, resources, components) in [
            (3, "/G", "<< >>", 1),
            (
                4,
                "/DeviceGray",
                "<< /ColorSpace << /DeviceGray /DeviceRGB >> >>",
                1,
            ),
            (
                5,
                "/ProfileA",
                "<< /ColorSpace << /ProfileA 30 0 R >> >>",
                3,
            ),
            (
                6,
                "/ProfileB",
                "<< /ColorSpace << /ProfileB [/ICCBased 32 0 R] >> >>",
                3,
            ),
            (
                7,
                "/ProfileC",
                "<< /ColorSpace << /ProfileC [/ICCBased 33 0 R] >> >>",
                3,
            ),
            (8, "/Unbound", "<< >>", 3),
        ] {
            let contents = page + 10;
            pdf.object(page, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 40] /Resources {resources} /Contents {contents} 0 R >>").as_bytes())?;
            let mut inline =
                format!("q 40 0 0 40 0 0 cm BI /W 40 /H 40 /CS {color} /BPC 8 ID\n").into_bytes();
            inline.extend(std::iter::repeat_n(0x7f, 1600 * components));
            inline.extend_from_slice(b"\nEI Q\n");
            pdf.stream(contents, b"", &inline)?;
        }
        pdf.object(30, b"[/ICCBased 31 0 R]")?;
        // ICC stream identity is opaque here: do not merge distinct profiles
        // merely because the image samples and alternate spaces agree.
        pdf.stream(31, b"/N 3 /Alternate /DeviceRGB", b"profile one")?;
        pdf.stream(32, b"/Alternate /DeviceRGB /N 3", b"profile one")?;
        pdf.stream(33, b"/N 3 /Alternate /DeviceRGB", b"profile two")?;
        pdf.finish(1)
    }

    #[test]
    fn inline_externalization_shares_only_equivalent_color_definitions() -> Result<()> {
        use crate::content::page_xobject_bindings;
        let mut document = EditDocument::from_bytes(inline_color_fixture()?)?;
        let pages = document.page_handles()?;
        let stats = externalize_duplicate_inline_images(&mut document, &pages)?;
        assert_eq!(stats.stats.occurrences_externalized, 4);
        assert_eq!(stats.stats.xobjects_created, 2);
        // Unbound names must not be externalized even in the raster staging path.
        let staged =
            externalize_fragmented_inline_target(&mut document, ContentTarget::Page(pages[5]), 1)?;
        assert!(staged.staging.is_none());
        let output = EditDocument::from_bytes(document.write_compact()?)?;
        let pages = output.page_handles()?;
        let bindings = pages
            .iter()
            .map(|&page| {
                Ok(page_xobject_bindings(&output, page)?
                    .handles
                    .into_values()
                    .next())
            })
            .collect::<Result<Vec<_>>>()?;
        assert!(bindings[0].is_some());
        assert_eq!(bindings[0], bindings[1]);
        assert!(bindings[2].is_some());
        assert_eq!(bindings[2], bindings[3]);
        assert_ne!(bindings[0], bindings[2]);
        assert_eq!(&bindings[4..], &[None, None]);
        let gray = bindings[0].ok_or_else(|| crate::Error::Invalid("gray image missing".into()))?;
        let image = output
            .current_value(gray)?
            .ok_or_else(|| crate::Error::Invalid("gray object missing".into()))?;
        assert!(image.resolved_name_is(&output, b"ColorSpace", b"DeviceGray")?);
        let icc = bindings[2].ok_or_else(|| crate::Error::Invalid("ICC image missing".into()))?;
        let image = output
            .current_value(icc)?
            .ok_or_else(|| crate::Error::Invalid("ICC image object missing".into()))?;
        let colorspace = image
            .resolved_entry(&output, b"ColorSpace")?
            .ok_or_else(|| crate::Error::Invalid("ICC color space missing".into()))?;
        let mut array = colorspace
            .array_items()
            .ok_or_else(|| crate::Error::Invalid("ICC color space is not an array".into()))?;
        assert!(array.next().is_some_and(|kind| kind.is_name(b"ICCBased")));
        let profile = array
            .next()
            .and_then(|value| value.reference())
            .ok_or_else(|| crate::Error::Invalid("ICC reference missing".into()))?;
        let profile = output
            .current_value(profile)?
            .ok_or_else(|| crate::Error::Invalid("ICC stream missing".into()))?;
        assert_eq!(
            profile.stream_bytes(output.source())?.as_ref(),
            b"profile one"
        );
        assert!(
            page_content(&output, pages[4])?
                .windows(2)
                .any(|bytes| bytes == b"BI")
        );
        assert!(
            page_content(&output, pages[5])?
                .windows(2)
                .any(|bytes| bytes == b"BI")
        );
        Ok(())
    }

    #[test]
    fn restores_only_matching_staged_do_references() -> Result<()> {
        let original = b"BI /W 1 /H 1 /CS /G /BPC 8 ID \x7f EI".to_vec();
        let replacements = HashMap::from([(b"IIm1".to_vec(), original.clone())]);
        let input = b"q /IIm1 Do /Other Do Q";
        let (rewritten, restored) = restore_staged_inline_references(input, &replacements)
            .ok_or_else(|| {
                crate::Error::Invalid("expected a complete content rewrite".to_owned())
            })?;
        assert_eq!(restored, 1);
        assert!(
            rewritten
                .windows(original.len())
                .any(|window| window == original)
        );
        assert!(
            rewritten
                .windows(b"/Other Do".len())
                .any(|window| window == b"/Other Do")
        );
        assert!(
            !rewritten
                .windows(b"/IIm1 Do".len())
                .any(|window| window == b"/IIm1 Do")
        );
        Ok(())
    }

    #[test]
    fn cleanup_reports_page_whose_staging_was_restored() -> Result<()> {
        use crate::{ObjectId, test_support::ClassicPdfBuilder};

        let original_inline = b"BI /W 1 /H 1 /CS /G /BPC 8 ID \x7f EI".to_vec();
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Resources << /XObject << /IIm1 5 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"/IIm1 Do\n")?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8",
            &[0x7f],
        )?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let page = ObjectHandle::Existing(ObjectId::new(3, 0));
        let image = ObjectHandle::Existing(ObjectId::new(5, 0));
        let staging = [FragmentedInlineStaging {
            target: ContentTarget::Page(page),
            images: vec![InstalledInlineImage {
                name: b"IIm1".to_vec(),
                handle: image,
                original_inline: original_inline.clone(),
            }],
        }];

        let cleanup = cleanup_fragmented_inline_staging(&mut document, &staging)?;
        assert_eq!(cleanup.xobject_entries_removed, 1);
        assert_eq!(cleanup.occurrences_restored, 1);
        assert_eq!(
            cleanup.restored_targets,
            BTreeSet::from([ContentTarget::Page(page)])
        );
        let content = page_content(&document, page)?;
        assert!(content.starts_with(&original_inline));
        assert!(
            !content
                .windows(b"IIm1".len())
                .any(|window| window == b"IIm1")
        );
        Ok(())
    }

    #[test]
    fn cleanup_reports_form_whose_staging_was_restored() -> Result<()> {
        use crate::{ObjectId, test_support::ClassicPdfBuilder};

        let original_inline = b"BI /W 1 /H 1 /CS /G /BPC 8 ID \x7f EI".to_vec();
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Resources << >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"")?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /IIm1 6 0 R >> >>",
            b"/IIm1 Do\n",
        )?;
        pdf.stream(
            6,
            b"/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8",
            &[0x7f],
        )?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let form = ObjectHandle::Existing(ObjectId::new(5, 0));
        let image = ObjectHandle::Existing(ObjectId::new(6, 0));
        let staging = [FragmentedInlineStaging {
            target: ContentTarget::Form(form),
            images: vec![InstalledInlineImage {
                name: b"IIm1".to_vec(),
                handle: image,
                original_inline: original_inline.clone(),
            }],
        }];

        let cleanup = cleanup_fragmented_inline_staging(&mut document, &staging)?;
        assert_eq!(cleanup.xobject_entries_removed, 1);
        assert_eq!(cleanup.occurrences_restored, 1);
        assert_eq!(
            cleanup.restored_targets,
            BTreeSet::from([ContentTarget::Form(form)])
        );
        let content = form_content(&document, form)?;
        assert!(content.starts_with(&original_inline));
        Ok(())
    }

    #[test]
    fn rollback_is_noop_without_matching_reference() -> Result<()> {
        let replacements = HashMap::from([(b"IIm1".to_vec(), b"BI ID x EI".to_vec())]);
        let input = b"q /Other Do Q";
        let (rewritten, restored) = restore_staged_inline_references(input, &replacements)
            .ok_or_else(|| {
                crate::Error::Invalid("expected a complete content rewrite".to_owned())
            })?;
        assert_eq!(restored, 0);
        assert_eq!(rewritten, input);
        Ok(())
    }
}

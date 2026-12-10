use crate::{
    EditDocument, ObjectHandle, OwnedDictionary, OwnedObject, Result, StreamData,
    source::{ContentDecodeMode, CurrentValue, PageBoxCoordinates, into_owned_dictionary},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Default)]
pub struct PageRewriteResult<S> {
    pub stats: S,
    pub rewritten_pages: BTreeSet<ObjectHandle>,
}

/// A decoded stream occurrence, retaining its original binding.
pub enum DecodedContentChunk<'a> {
    Indirect(ObjectHandle, Arc<Vec<u8>>),
    Direct(CurrentValue<'a>, Arc<Vec<u8>>),
}

impl DecodedContentChunk<'_> {
    pub const fn bytes(&self) -> &Arc<Vec<u8>> {
        match self {
            Self::Indirect(_, bytes) | Self::Direct(_, bytes) => bytes,
        }
    }

    fn into_bytes(self) -> Arc<Vec<u8>> {
        match self {
            Self::Indirect(_, bytes) | Self::Direct(_, bytes) => bytes,
        }
    }

    pub fn into_owned_stream(self, document: &EditDocument) -> Result<Option<OwnedObject>> {
        match self {
            Self::Indirect(handle, _) => document.current_owned_object(handle),
            Self::Direct(value, _) => Ok(Some(value.into_cow().into_owned())),
        }
    }
}

/// Decode PDF content streams and arrays in order, resolving indirect values.
/// An explicit work stack prevents deep arrays from overflowing the call stack;
/// active references detect cycles without rejecting repeated sibling streams.
pub fn visit_decoded_content_chunks<'a>(
    document: &'a EditDocument,
    value: CurrentValue<'a>,
    visit: impl FnMut(DecodedContentChunk<'a>) -> Result<()>,
) -> Result<()> {
    visit_decoded_content_chunks_with_mode(
        document,
        value,
        ContentDecodeMode::VerifiedLosslessFilters,
        visit,
    )
}

/// Bound logical content expansion before decoding any of its streams.
/// Shared arrays form a DAG, so count each indirect subtree once and reuse
/// its expansion cost without enumerating exponentially many occurrences.
/// The traversal budget accounts for per-occurrence chunk/boundary storage;
/// the concatenator independently enforces the decoded byte limit.
fn check_content_expansion(document: &EditDocument, root: &CurrentValue<'_>) -> Result<()> {
    enum Task<'a> {
        Root,
        Value(CurrentValue<'a>),
        Array(crate::source::CurrentArrayIter<'a>),
        Leave(ObjectHandle, usize),
    }
    let limit = hayro_syntax::Limits::DEFAULT
        .max_decoded_stream_size
        .bound()
        .unwrap_or(usize::MAX)
        / (size_of::<DecodedContentChunk<'_>>() + size_of::<usize>());
    let too_large =
        || crate::Error::Invalid("logical page content expansion exceeds resource limit".into());
    let mut pending = smallvec::SmallVec::<[Task<'_>; 4]>::new();
    pending.push(Task::Root);
    let mut active = BTreeSet::new();
    let mut costs = BTreeMap::<ObjectHandle, usize>::new();
    let mut visits = 0usize;
    while let Some(task) = pending.pop() {
        let owned;
        let value = match task {
            Task::Root => root,
            Task::Value(value) => {
                owned = value;
                &owned
            }
            Task::Array(mut items) => {
                if let Some(value) = items.next() {
                    pending.push(Task::Array(items));
                    pending.push(Task::Value(value));
                }
                continue;
            }
            Task::Leave(handle, start) => {
                active.remove(&handle);
                costs.insert(handle, visits - start);
                continue;
            }
        };
        visits = visits.checked_add(1).ok_or_else(too_large)?;
        if let Some(handle) = value.reference() {
            if let Some(&cost) = costs.get(&handle) {
                visits = visits.checked_add(cost).ok_or_else(too_large)?;
            } else {
                if !active.insert(handle) {
                    return Err(crate::Error::Invalid(
                        "cyclic indirect reference in page contents".into(),
                    ));
                }
                pending.push(Task::Leave(handle, visits));
                if let Some(value) = document.current_value(handle)? {
                    pending.push(Task::Value(value));
                }
            }
        } else if let Some(items) = value.array_items() {
            pending.push(Task::Array(items));
        }
        if visits > limit {
            return Err(too_large());
        }
    }
    Ok(())
}

fn visit_decoded_content_chunks_with_mode<'a>(
    document: &'a EditDocument,
    value: CurrentValue<'a>,
    mode: ContentDecodeMode,
    mut visit: impl FnMut(DecodedContentChunk<'a>) -> Result<()>,
) -> Result<()> {
    enum Task<'a> {
        Visit(CurrentValue<'a>),
        Array(crate::source::CurrentArrayIter<'a>),
    }

    // The overwhelmingly common single-stream case needs neither a graph
    // preflight nor a traversal stack. Preserve the decoded snapshot cache.
    if value.is_stream() {
        let decoded = document.content_snapshot_with_mode(&value, mode)?;
        return visit(DecodedContentChunk::Direct(value, decoded));
    }
    if let Some(handle) = value.reference() {
        match document.content_read_with_mode(handle, mode)? {
            Some(crate::source::ContentRead::Bytes(decoded)) => {
                return visit(DecodedContentChunk::Indirect(handle, decoded));
            }
            None if mode == ContentDecodeMode::VerifiedLosslessFilters => {
                return Err(crate::Error::Invalid(
                    "unresolved content stream reference".into(),
                ));
            }
            None => return Ok(()),
            Some(crate::source::ContentRead::Other(_)) => {}
        }
    }
    check_content_expansion(document, &value)?;
    // The preflight proved acyclicity and bounded expansion. The stack stores
    // one cursor per nested array, not every sibling.
    let mut pending = smallvec::SmallVec::<[Task<'_>; 4]>::new();
    pending.push(Task::Visit(value));
    while let Some(task) = pending.pop() {
        let value = match task {
            Task::Visit(value) => value,
            Task::Array(mut values) => {
                if let Some(value) = values.next() {
                    pending.push(Task::Array(values));
                    pending.push(Task::Visit(value));
                }
                continue;
            }
        };
        if let Some(handle) = value.reference() {
            match document.content_read_with_mode(handle, mode)? {
                Some(crate::source::ContentRead::Bytes(decoded)) => {
                    visit(DecodedContentChunk::Indirect(handle, decoded))?;
                }
                Some(crate::source::ContentRead::Other(resolved)) => {
                    pending.push(Task::Visit(resolved));
                }
                None if mode == ContentDecodeMode::VerifiedLosslessFilters => {
                    return Err(crate::Error::Invalid(
                        "unresolved content stream reference".into(),
                    ));
                }
                None => {}
            }
        } else if let Some(items) = value.array_items() {
            pending.push(Task::Array(items));
        } else if value.is_stream() {
            let decoded = document.content_snapshot_with_mode(&value, mode)?;
            visit(DecodedContentChunk::Direct(value, decoded))?;
        } else if mode == ContentDecodeMode::VerifiedLosslessFilters && !value.is_null() {
            return Err(crate::Error::Invalid(
                "non-stream value in page contents".into(),
            ));
        }
    }
    Ok(())
}

/// Read the logical concatenation of all page content occurrences.
pub fn decoded_content_value(
    document: &EditDocument,
    value: CurrentValue<'_>,
) -> Result<Arc<Vec<u8>>> {
    decoded_content_value_with_mode(document, value, ContentDecodeMode::Recovering)
}

pub fn decoded_content_value_with_mode(
    document: &EditDocument,
    value: CurrentValue<'_>,
    mode: ContentDecodeMode,
) -> Result<Arc<Vec<u8>>> {
    let mut output = None;
    visit_decoded_content_chunks_with_mode(document, value, mode, |chunk| {
        append_decoded_content(&mut output, chunk.into_bytes())
    })?;
    Ok(output.unwrap_or_default())
}

/// Recoverable input failures invalidate proof, without hiding overlay or
/// writer invariants. A missing proof is not an empty content stream.
pub fn content_evidence<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(crate::Error::Invalid(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn verified_content_value(
    document: &EditDocument,
    value: CurrentValue<'_>,
) -> Result<Option<Arc<Vec<u8>>>> {
    content_evidence(decoded_content_value_with_mode(
        document,
        value,
        ContentDecodeMode::VerifiedLosslessFilters,
    ))
}

pub fn append_decoded_content(out: &mut Option<Arc<Vec<u8>>>, decoded: Arc<Vec<u8>>) -> Result<()> {
    let limit = hayro_syntax::Limits::DEFAULT.max_decoded_stream_size;
    let too_large =
        || crate::Error::Invalid("logical page content exceeds decoded byte limit".into());
    if !limit.permits(decoded.len()) {
        return Err(too_large());
    }
    let Some(previous) = out else {
        *out = Some(decoded);
        return Ok(());
    };
    if previous.is_empty() {
        *previous = decoded;
        return Ok(());
    }
    let separator = previous.last() != Some(&b'\n');
    if !separator && decoded.is_empty() {
        return Ok(());
    }
    let additional = decoded
        .len()
        .checked_add(usize::from(separator))
        .ok_or_else(too_large)?;
    let total = previous
        .len()
        .checked_add(additional)
        .ok_or_else(too_large)?;
    if !limit.permits(total) {
        return Err(too_large());
    }
    let output = Arc::make_mut(previous);
    output.try_reserve(additional).map_err(|error| {
        crate::Error::Invalid(format!("logical page content allocation failed: {error}"))
    })?;
    if separator {
        output.push(b'\n');
    }
    output.extend_from_slice(&decoded);
    Ok(())
}

pub fn resolved_number_value(
    document: &EditDocument,
    value: CurrentValue<'_>,
) -> Result<Option<f64>> {
    Ok(document
        .resolve_current_value(value)?
        .and_then(|value| value.number())
        .and_then(crate::source::NumericValue::exact_f64))
}

pub fn resolved_number(
    document: &EditDocument,
    value: Option<&OwnedObject>,
) -> Result<Option<f64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    resolved_number_value(document, CurrentValue::Owned(value))
}

/// Resolve an integral COS number without rounding or saturating.
pub fn resolved_integer(
    document: &EditDocument,
    value: Option<&OwnedObject>,
) -> Result<Option<i64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    Ok(document
        .resolve_current_value(CurrentValue::Owned(value))?
        .and_then(|value| match value.number() {
            Some(crate::source::NumericValue::Integer(integer)) => Some(integer),
            _ => None,
        }))
}

/// Resolve an array containing exactly `N` numeric values.
pub fn resolved_number_array<const N: usize>(
    document: &EditDocument,
    value: CurrentValue<'_>,
) -> Result<Option<[f64; N]>> {
    let Some(value) = document.resolve_current_value(value)? else {
        return Ok(None);
    };
    let Some(mut values) = value.array_items() else {
        return Ok(None);
    };
    // Check the raw argument count before following references, including
    // malformed arrays with a deleted reference and extra operands.
    let components: [Option<CurrentValue<'_>>; N] = std::array::from_fn(|_| values.next());
    if components.iter().any(Option::is_none) || values.next().is_some() {
        return Ok(None);
    }
    let mut out = [0.0; N];
    for (number, component) in out.iter_mut().zip(components) {
        let Some(component) = component else {
            return Ok(None);
        };
        let Some(value) = resolved_number_value(document, component)? else {
            return Ok(None);
        };
        *number = value;
    }
    Ok(Some(out))
}

/// Resolve an exact-length numeric array and reject non-finite members.
pub fn resolved_finite_number_array<const N: usize>(
    document: &EditDocument,
    value: CurrentValue<'_>,
) -> Result<Option<[f64; N]>> {
    let Some(values) = resolved_number_array::<N>(document, value)? else {
        return Ok(None);
    };
    Ok(values.into_iter().all(f64::is_finite).then_some(values))
}

pub fn resolved_bool_value(document: &EditDocument, value: &OwnedObject) -> Result<Option<bool>> {
    Ok(document
        .resolve_current_value(CurrentValue::Owned(value))?
        .and_then(|value| value.boolean()))
}

pub fn resolved_bool(document: &EditDocument, value: Option<&OwnedObject>) -> Result<Option<bool>> {
    let Some(value) = value else {
        return Ok(None);
    };
    resolved_bool_value(document, value)
}

/// Resolve a PDF name value, returning `None` for missing or non-name values.
pub fn resolved_name(
    document: &EditDocument,
    value: Option<&OwnedObject>,
) -> Result<Option<Vec<u8>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    Ok(document
        .resolve_current_value(CurrentValue::Owned(value))?
        .and_then(|value| value.name().map(<[u8]>::to_vec)))
}

/// Return whether a present value resolves to something other than PDF `null`.
pub fn resolved_non_null(document: &EditDocument, value: Option<&OwnedObject>) -> Result<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    Ok(document
        .resolve_current_value(CurrentValue::Owned(value))?
        .is_some_and(|value| !value.is_null()))
}

pub fn resolved_dictionary(
    document: &EditDocument,
    value: Option<&OwnedObject>,
) -> Result<Option<OwnedDictionary>> {
    let Some(value) = value else {
        return Ok(None);
    };
    Ok(document
        .resolve_owned_value_cow(value)?
        .and_then(crate::source::into_owned_dictionary))
}

/// Return decoded page contents only if a /Contents entry is present.
///
/// An absent page or non-dictionary page is distinct from an explicitly
/// present, empty content stream. Callers that rewrite pages must preserve
/// that distinction; read-only consumers can use `page_content`.
pub fn page_content_if_present(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<Option<Arc<Vec<u8>>>> {
    let Some(page) = document.current_value(page)? else {
        return Ok(None);
    };
    let Some(contents) = page.dictionary_entry(b"Contents") else {
        return Ok(None);
    };
    Ok(Some(decoded_content_value(document, contents)?))
}

pub fn page_content(document: &EditDocument, page: ObjectHandle) -> Result<Arc<Vec<u8>>> {
    Ok(page_content_if_present(document, page)?.unwrap_or_default())
}

/// Content proof for a page with an explicit Contents entry. Absent or
/// unverified content has no rewrite candidate.
pub fn verified_page_content_if_present(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<Option<Arc<Vec<u8>>>> {
    let Some(page) = document.current_value(page)? else {
        return Ok(None);
    };
    let Some(contents) = page.dictionary_entry(b"Contents") else {
        return Ok(None);
    };
    verified_content_value(document, contents)
}

/// A valid blank page has empty verified content. An undecodable page does not.
pub fn verified_page_content(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<Option<Arc<Vec<u8>>>> {
    let Some(page) = document.current_value(page)? else {
        return Ok(None);
    };
    if !page.is_dictionary() {
        return Ok(None);
    }
    page.dictionary_entry(b"Contents").map_or_else(
        || Ok(Some(Arc::default())),
        |contents| verified_content_value(document, contents),
    )
}

/// A Form must resolve to a stream, and every byte-filter stage must complete.
pub fn verified_form_content(
    document: &EditDocument,
    form: ObjectHandle,
) -> Result<Option<Arc<Vec<u8>>>> {
    let Some(value) = document.current_value(form)? else {
        return Ok(None);
    };
    let Some(stream) = document.resolve_current_value(value)? else {
        return Ok(None);
    };
    if !stream.is_stream() {
        return Ok(None);
    }
    content_evidence(
        document.content_snapshot_with_mode(&stream, ContentDecodeMode::VerifiedLosslessFilters),
    )
}

#[cfg(test)]
pub fn form_content(document: &EditDocument, form: ObjectHandle) -> Result<Arc<Vec<u8>>> {
    document.decoded_content_stream_data(form)
}

/// Resolve the first inherited `CropBox`/`MediaBox` numeric array accepted by `accept`.
pub fn page_box_numbers_matching(
    document: &EditDocument,
    page: ObjectHandle,
    mut accept: impl FnMut([f64; 4]) -> bool,
) -> Result<Option<[f64; 4]>> {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        let Some(PageBoxCoordinates::Exact(values)) = document.inherited_page_box(page, key)?
        else {
            continue;
        };
        if accept(values) {
            return Ok(Some(values));
        }
    }
    Ok(None)
}

/// Resolve the first inherited numeric `CropBox`/`MediaBox`.
pub fn page_box_numbers(document: &EditDocument, page: ObjectHandle) -> Result<Option<[f64; 4]>> {
    page_box_numbers_matching(document, page, |_| true)
}

fn resolved_current_dictionary(
    document: &EditDocument,
    value: Option<CurrentValue<'_>>,
) -> Result<Option<OwnedDictionary>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(value) = document.resolve_current_value(value)? else {
        return Ok(None);
    };
    if !value.is_dictionary() {
        return Ok(None);
    }
    Ok(into_owned_dictionary(value.into_cow()))
}

pub fn page_resources(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<Option<OwnedDictionary>> {
    Ok(document
        .inherited_page_resources(page)?
        .and_then(|resources| into_owned_dictionary(resources.into_cow())))
}

#[derive(Debug, PartialEq, Eq)]
pub struct XObjectBindings {
    pub handles: BTreeMap<Vec<u8>, ObjectHandle>,
    pub complete: bool,
}

fn xobject_dictionary_bindings(
    document: &EditDocument,
    value: Option<CurrentValue<'_>>,
    mut complete: bool,
) -> Result<XObjectBindings> {
    let mut handles = BTreeMap::new();
    if let Some(value) = value {
        match document.resolve_current_value(value)? {
            Some(value) if value.is_null() => {}
            Some(value) if value.is_dictionary() => {
                if let Some(entries) = value.dictionary_entries() {
                    for (name, value) in entries {
                        let Some(handle) = value.reference() else {
                            complete = false;
                            continue;
                        };
                        match document.resolve_current_handle(handle)? {
                            Some((handle, stream)) if stream.is_stream() => {
                                handles.insert(name.as_ref().to_vec(), handle);
                            }
                            _ => complete = false,
                        }
                    }
                }
            }
            _ => complete = false,
        }
    }
    Ok(XObjectBindings { handles, complete })
}

/// Inspect only a resource scope's `XObject` category; completeness is separate
/// from the mapping so callers that require a proof can reject invalid values.
/// Missing resources have no local bindings; explicit malformed resources
/// are incomplete, not equivalent to an inherited Form scope.
pub fn resource_xobject_bindings(
    document: &EditDocument,
    resources: Option<CurrentValue<'_>>,
) -> Result<XObjectBindings> {
    let Some(resources) = resources else {
        return Ok(XObjectBindings {
            handles: BTreeMap::new(),
            complete: true,
        });
    };
    let Some(resources) = document.resolve_current_value(resources)? else {
        return Ok(XObjectBindings {
            handles: BTreeMap::new(),
            complete: false,
        });
    };
    xobject_dictionary_bindings(
        document,
        resources.dictionary_entry(b"XObject"),
        resources.is_dictionary(),
    )
}

/// Inspect the XObject category of an already materialized resource dictionary.
pub fn owned_resource_xobject_bindings(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<XObjectBindings> {
    xobject_dictionary_bindings(
        document,
        resources
            .get(b"XObject".as_slice())
            .map(CurrentValue::Owned),
        true,
    )
}

#[cfg(test)]
pub fn xobject_handles(
    document: &EditDocument,
    resources: &OwnedDictionary,
) -> Result<BTreeMap<Vec<u8>, ObjectHandle>> {
    Ok(owned_resource_xobject_bindings(document, resources)?.handles)
}

/// Read only the effective inherited resource dictionary's `XObject` category.
pub fn page_xobject_bindings(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<XObjectBindings> {
    resource_xobject_bindings(document, document.inherited_page_resources(page)?)
}

pub fn object_subtype(document: &EditDocument, handle: ObjectHandle) -> Result<Option<Vec<u8>>> {
    let Some(object) = document.current_value(handle)? else {
        return Ok(None);
    };
    Ok(object
        .resolved_entry(document, b"Subtype")?
        .and_then(|value| value.name().map(<[u8]>::to_vec)))
}

pub fn form_resources(
    document: &EditDocument,
    form: ObjectHandle,
) -> Result<Option<OwnedDictionary>> {
    let Some(object) = document.current_value(form)? else {
        return Ok(None);
    };
    resolved_current_dictionary(document, object.dictionary_entry(b"Resources"))
}

pub fn effective_page_resources(
    document: &EditDocument,
    page: ObjectHandle,
) -> Result<OwnedDictionary> {
    Ok(page_resources(document, page)?.unwrap_or_default())
}

pub fn page_user_unit(document: &EditDocument, page: ObjectHandle) -> Result<Option<f64>> {
    let Some(object) = document.current_value(page)? else {
        return Ok(None);
    };
    if !object.has_dictionary() {
        return Ok(None);
    }
    let Some(value) = object.dictionary_entry(b"UserUnit") else {
        return Ok(Some(1.0));
    };
    let Some(value) = resolved_number_value(document, value)? else {
        return Ok(None);
    };
    Ok((value.is_finite() && value > 0.0).then_some(value))
}

/// Install a category of resource bindings in one transaction per page.
/// Repeated names on a page use the last binding in input order. Existing
/// inherited resources and unrelated categories are preserved.
pub fn install_page_resource_bindings<'a>(
    document: &mut EditDocument,
    resource_type: &[u8],
    bindings: impl IntoIterator<Item = (ObjectHandle, &'a [u8], ObjectHandle)>,
) -> Result<()> {
    let mut grouped = BTreeMap::<ObjectHandle, BTreeMap<&[u8], ObjectHandle>>::new();
    for (page, name, target) in bindings {
        grouped.entry(page).or_default().insert(name, target);
    }
    for (page, bindings) in grouped {
        let mut resources = effective_page_resources(document, page)?;
        let existing = resources.remove(resource_type);
        let mut entries = match existing {
            Some(OwnedObject::Dictionary(entries)) => entries,
            other => resolved_dictionary(document, other.as_ref())?.unwrap_or_default(),
        };
        entries.extend(
            bindings
                .into_iter()
                .map(|(name, target)| (name.to_vec(), OwnedObject::Reference(target))),
        );
        resources.insert(resource_type.to_vec(), OwnedObject::Dictionary(entries));
        let object = document.edit_handle(page)?;
        let OwnedObject::Dictionary(dictionary) = object else {
            return Err(crate::Error::Invalid(
                "resource target is not a page dictionary".into(),
            ));
        };
        dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
    }
    Ok(())
}

pub fn replace_page_content_with_handle(
    document: &mut EditDocument,
    page: ObjectHandle,
    bytes: Vec<u8>,
) -> Result<ObjectHandle> {
    document.install_page_content_stream(
        page,
        OwnedDictionary::new(),
        StreamData::Owned(bytes.into()),
        None,
    )
}

pub fn replace_page_content(
    document: &mut EditDocument,
    page: ObjectHandle,
    bytes: Vec<u8>,
) -> Result<()> {
    replace_page_content_with_handle(document, page, bytes).map(|_| ())
}

/// Replace page contents with a new Flate-encoded stream instead of leaving
/// entire page commands uncompressed after semantic-only transformations.
pub fn replace_page_content_flate(
    document: &mut EditDocument,
    page: ObjectHandle,
    decoded: &[u8],
    level: crate::FlateLevel,
) -> Result<()> {
    let encoded = crate::stream_codec::encode_flate(decoded, level)?;
    let mut dictionary = OwnedDictionary::new();
    dictionary.insert(
        b"Filter".to_vec(),
        OwnedObject::Name(b"FlateDecode".to_vec()),
    );
    document
        .install_page_content_stream(page, dictionary, StreamData::Owned(encoded.into()), None)
        .map(|_| ())
}

pub fn normalize_page_contents(document: &mut EditDocument, pages: &[ObjectHandle]) -> Result<()> {
    for &page in pages {
        let Some(decoded) = verified_page_content_if_present(document, page)? else {
            continue;
        };
        let Some(normalized) = crate::content_stream::normalize_content_stream(&decoded, |_, _| {})
        else {
            continue;
        };
        if normalized.as_slice() != decoded.as_slice() {
            replace_page_content(document, page, normalized)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectId;
    use crate::test_support::ClassicPdfBuilder;

    fn content_reference(number: u32) -> OwnedObject {
        OwnedObject::Reference(ObjectHandle::Existing(ObjectId::new(number, 0)))
    }

    #[test]
    fn scalar_and_array_projection_preserves_source_overlay_equivalence() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /UserUnit 4 0 R >>",
        )?;
        pdf.object(4, b"9223372036854775808.0")?;
        pdf.object(5, b"[4 0 R -0.0 9007199254740994 1.25]")?;
        pdf.object(6, b"[4 0 R 9007199254740993]")?;
        pdf.object(7, b"[4 0 R 1 2]")?;
        pdf.object(8, b"true")?;
        pdf.object(9, b"/Example")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let existing = |number| ObjectHandle::Existing(ObjectId::new(number, 0));
        let exact = content_reference(5);
        let inexact = content_reference(6);
        let too_long = content_reference(7);
        let number = content_reference(4);
        let boolean = content_reference(8);
        let name = content_reference(9);
        let expected = Some([
            9_223_372_036_854_775_808.0,
            0.0,
            9_007_199_254_740_994.0,
            1.25,
        ]);
        for _ in 0..2 {
            assert_eq!(
                resolved_number_value(&document, CurrentValue::Owned(&number))?,
                expected.map(|numbers| numbers[0])
            );
            assert_eq!(
                page_user_unit(&document, existing(3))?,
                expected.map(|numbers| numbers[0])
            );
            assert_eq!(
                resolved_finite_number_array::<4>(&document, CurrentValue::Owned(&exact))?,
                expected
            );
            assert_eq!(
                resolved_number_array::<2>(&document, CurrentValue::Owned(&inexact))?,
                None
            );
            assert_eq!(
                resolved_number_array::<2>(&document, CurrentValue::Owned(&too_long))?,
                None
            );
            assert_eq!(resolved_bool_value(&document, &boolean)?, Some(true));
            assert_eq!(
                resolved_name(&document, Some(&name))?,
                Some(b"Example".to_vec())
            );
            assert!(resolved_non_null(&document, Some(&name))?);
            for number in 3..=9 {
                let _ = document.edit_handle(existing(number))?;
            }
        }
        let cycle = document.add_object(OwnedObject::Null);
        *document.edit_handle(ObjectHandle::New(cycle))? =
            OwnedObject::Reference(ObjectHandle::New(cycle));
        let cycle = OwnedObject::Reference(ObjectHandle::New(cycle));
        assert_eq!(
            resolved_number_value(&document, CurrentValue::Owned(&cycle))?,
            None
        );
        assert!(!resolved_non_null(&document, Some(&cycle))?);
        *document.edit_handle(existing(4))? = OwnedObject::Real(f64::INFINITY);
        assert_eq!(
            resolved_finite_number_array::<4>(&document, CurrentValue::Owned(&exact))?,
            None
        );
        Ok(())
    }

    #[test]
    fn content_traversal_follows_reference_chains_and_preserves_repeated_streams() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        pdf.stream(4, b"", b"q Q")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let alias = document.add_object(content_reference(4));
        let second_alias = document.add_object(OwnedObject::Reference(ObjectHandle::New(alias)));
        let array = document.add_object(OwnedObject::array(vec![
            content_reference(4),
            OwnedObject::Reference(ObjectHandle::New(second_alias)),
        ]));
        let contents = OwnedObject::array(vec![
            OwnedObject::Reference(ObjectHandle::New(array)),
            OwnedObject::Reference(ObjectHandle::New(second_alias)),
            OwnedObject::Stream {
                dictionary: OwnedDictionary::new(),
                data: StreamData::Owned(b"BT ET".to_vec().into()),
            },
        ]);
        let decoded = decoded_content_value(&document, CurrentValue::Owned(&contents))?;
        assert_eq!(decoded.as_slice(), b"q Q\nq Q\nq Q\nBT ET");
        Ok(())
    }

    #[test]
    fn content_traversal_borrows_source_arrays_and_resolves_current_parameters() -> Result<()> {
        use crate::source::ContentRead;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents [4 0 R [5 0 R 4 0 R] 6 0 R] >>",
        )?;
        pdf.stream(4, b"", b"q Q")?;
        pdf.object(5, b"[7 0 R 4 0 R]")?;
        pdf.stream(6, b"", b"BT ET")?;
        let encoded = crate::stream_codec::encode_flate(b"1 0 m", crate::FlateLevel::PROCESSING)?;
        pdf.stream(
            7,
            b"/Filter /FlateDecode /DecodeParms 8 0 R /Unrelated << /A [1 2 3] >>",
            &encoded,
        )?;
        pdf.object(8, b"<< /Predictor 1 /Extra [(test) true 4.5 /Name null] >>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let existing = |number| ObjectHandle::Existing(ObjectId::new(number, 0));
        let page = existing(3);
        let expected = b"q Q\n1 0 m\nq Q\nq Q\nBT ET";
        assert!(matches!(
            document.content_read(existing(5))?,
            Some(ContentRead::Other(CurrentValue::Source(..)))
        ));
        assert_eq!(page_content(&document, page)?.as_slice(), expected);
        let direct = document.decoded_content_stream_data(existing(4))?;
        assert!(Arc::ptr_eq(
            &direct,
            &document.decoded_content_stream_data(existing(4))?
        ));
        let indirect = document.decoded_content_stream_data(existing(7))?;
        assert!(!Arc::ptr_eq(
            &indirect,
            &document.decoded_content_stream_data(existing(7))?
        ));
        assert!(document.overlay().is_empty());

        for number in [3, 5, 7, 8] {
            let _ = document.edit_handle(existing(number))?;
        }
        assert!(matches!(
            document.content_read(existing(5))?,
            Some(ContentRead::Other(CurrentValue::Owned(_)))
        ));
        assert_eq!(page_content(&document, page)?.as_slice(), expected);
        *document.edit_handle(existing(8))? = OwnedObject::Stream {
            dictionary: OwnedDictionary::new(),
            data: StreamData::Owned(Vec::new().into()),
        };
        assert!(matches!(
            page_content(&document, page),
            Err(crate::Error::Invalid(_))
        ));
        Ok(())
    }

    #[test]
    fn content_traversal_rejects_reference_cycles() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        pdf.object(4, b"[5 0 R]")?;
        pdf.object(5, b"[4 0 R]")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        assert!(matches!(
            decoded_content_value(&document, CurrentValue::Owned(&content_reference(4))),
            Err(crate::Error::Invalid(message)) if message.contains("cyclic indirect reference")
        ));
        Ok(())
    }

    #[test]
    fn content_traversal_rejects_exponential_empty_stream_expansion() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 70 0 R >>",
        )?;
        pdf.stream(4, b"", b"")?;
        for number in 5..=70 {
            let previous = number - 1;
            pdf.object(
                number,
                format!("[{previous} 0 R {previous} 0 R]").as_bytes(),
            )?;
        }
        let bytes = pdf.finish(1)?;
        let document = EditDocument::from_bytes(bytes.clone())?;
        let page = document.page_handles()?[0];
        // The entire graph contains only 67 objects, but its logical stream
        // occurrence count is larger than usize. Empty bytes do not hide it.
        assert!(verified_page_content(&document, page)?.is_none());
        assert!(
            matches!(page_content(&document, page), Err(crate::Error::Invalid(message)) if message.contains("expansion"))
        );
        let value = document
            .current_value(page)?
            .ok_or_else(|| crate::Error::Invalid("fixture page missing".into()))?;
        let contents = value
            .dictionary_entry(b"Contents")
            .ok_or_else(|| crate::Error::Invalid("fixture content missing".into()))?;
        let mut occurrences = 0usize;
        assert!(
            visit_decoded_content_chunks(&document, contents, |_| {
                occurrences += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(occurrences, 0);
        let report = crate::analyze_pdf_preflight(&bytes)?.into_report();
        assert_eq!(report.page_content_incomplete_parse_pages, 1);
        assert_eq!(
            report
                .page_representation_unknown_reasons
                .get("unavailable-content"),
            Some(&1)
        );
        Ok(())
    }

    #[test]
    fn content_traversal_handles_deep_direct_arrays_iteratively() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let mut content = OwnedObject::Stream {
            dictionary: OwnedDictionary::new(),
            data: StreamData::Owned(b"q Q".to_vec().into()),
        };
        for _ in 0..2048 {
            content = OwnedObject::array(vec![content]);
        }
        let decoded = decoded_content_value(&document, CurrentValue::Owned(&content))?;
        assert_eq!(decoded.as_slice(), b"q Q");
        Ok(())
    }

    #[test]
    fn page_content_install_rejects_non_dictionary_without_allocating() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q Q")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let page = ObjectHandle::Existing(ObjectId::new(3, 0));
        let stream = ObjectHandle::Existing(ObjectId::new(4, 0));
        let checkpoint = document.new_object_checkpoint();
        let before = document.write_compact()?;
        for target in [stream, ObjectHandle::Existing(ObjectId::new(99, 0))] {
            assert!(
                replace_page_content_with_handle(&mut document, target, b"BT ET".to_vec()).is_err()
            );
            assert!(
                replace_page_content_flate(
                    &mut document,
                    target,
                    b"BT ET",
                    crate::FlateLevel::SIZE
                )
                .is_err()
            );
        }
        assert_eq!(document.new_object_checkpoint(), checkpoint);
        assert!(document.overlay().is_empty());
        assert_eq!(document.write_compact()?, before);
        assert_eq!(page_content(&document, page)?.as_slice(), b"q Q");
        Ok(())
    }

    #[test]
    fn page_content_install_updates_overlay_added_page_and_resource_binding() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let mut dictionary = OwnedDictionary::new();
        dictionary.insert(b"Type".to_vec(), OwnedObject::Name(b"Page".to_vec()));
        let page = ObjectHandle::New(document.add_object(OwnedObject::Dictionary(dictionary)));
        let mut resources = OwnedDictionary::new();
        resources.insert(
            b"ProcSet".to_vec(),
            OwnedObject::array(vec![OwnedObject::Name(b"PDF".to_vec())]),
        );
        let installed = document.install_page_content_stream(
            page,
            OwnedDictionary::new(),
            StreamData::Owned(b"q Q".to_vec().into()),
            Some(resources),
        )?;
        assert_eq!(page_content(&document, page)?.as_slice(), b"q Q");
        assert_eq!(document.decoded_stream_data(installed)?, b"q Q");
        let page_value = document
            .current_value(page)?
            .ok_or_else(|| crate::Error::Invalid("installed page missing".into()))?;
        assert_eq!(
            page_value
                .dictionary_entry(b"Contents")
                .and_then(|value| value.reference()),
            Some(installed)
        );
        assert!(page_value.dictionary_entry(b"Resources").is_some());
        Ok(())
    }

    #[test]
    fn page_content_snapshot_shares_single_stream_and_copies_only_for_concatenation() -> Result<()>
    {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q Q")?;
        pdf.object(
            5,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents [4 0 R 6 0 R 4 0 R] >>",
        )?;
        pdf.stream(6, b"", b"")?;
        let mut doc = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = doc.page_handles()?;
        let first = page_content(&doc, pages[0])?;
        let again = page_content(&doc, pages[0])?;
        let source =
            doc.decoded_content_stream_data(ObjectHandle::Existing(ObjectId::new(4, 0)))?;
        assert!(Arc::ptr_eq(&first, &again));
        assert!(Arc::ptr_eq(&first, &source));
        let joined = page_content(&doc, pages[1])?;
        assert_eq!(joined.as_slice(), b"q Q\nq Q");
        assert_eq!(first.as_slice(), b"q Q");
        replace_page_content(&mut doc, pages[0], b"BT ET".to_vec())?;
        let rewritten = page_content(&doc, pages[0])?;
        assert!(Arc::ptr_eq(&rewritten, &page_content(&doc, pages[0])?));
        assert_eq!(rewritten.as_slice(), b"BT ET");
        assert_eq!(first.as_slice(), b"q Q");
        Ok(())
    }

    #[test]
    fn resource_binding_batch_preserves_inheritance_and_last_binding() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources << /Font << /F 5 0 R >> /XObject 6 0 R >> >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        pdf.object(4, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>")?;
        pdf.object(5, b"<< /Type /Font >>")?;
        pdf.object(6, b"<< /Existing 5 0 R /NonReference 42 >>")?;
        let mut doc = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = doc.page_handles()?;
        let inherited = effective_page_resources(&doc, pages[1])?;
        let first = ObjectHandle::New(doc.add_object(OwnedObject::Null));
        let last = ObjectHandle::New(doc.add_object(OwnedObject::Null));
        install_page_resource_bindings(
            &mut doc,
            b"XObject",
            [
                (pages[0], b"Added".as_slice(), first),
                (pages[0], b"Other".as_slice(), first),
                (pages[0], b"Added".as_slice(), last),
            ],
        )?;
        let resources = effective_page_resources(&doc, pages[0])?;
        assert_eq!(
            resources.get(b"Font".as_slice()),
            inherited.get(b"Font".as_slice())
        );
        let entries = resolved_dictionary(&doc, resources.get(b"XObject".as_slice()))?
            .ok_or_else(|| crate::Error::Invalid("missing resource category".into()))?;
        assert_eq!(
            entries.get(b"Existing".as_slice()),
            Some(&content_reference(5))
        );
        assert_eq!(
            entries.get(b"NonReference".as_slice()),
            Some(&OwnedObject::Integer(42))
        );
        assert_eq!(
            entries.get(b"Added".as_slice()),
            Some(&OwnedObject::Reference(last))
        );
        assert_eq!(
            entries.get(b"Other".as_slice()),
            Some(&OwnedObject::Reference(first))
        );
        assert_eq!(effective_page_resources(&doc, pages[1])?, inherited);
        Ok(())
    }

    #[test]
    fn resource_aliases_resolve_terminal_streams_and_missing_edges_invalidate_proof() -> Result<()>
    {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(
            2,
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources 5 0 R >>",
        )?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"/Image Do")?;
        pdf.object(5, b"<< /XObject 6 0 R >>")?;
        pdf.object(6, b"<< /Image 7 0 R >>")?;
        pdf.stream(
            7,
            b"/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8",
            &[127],
        )?;
        pdf.object(8, b"null")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let existing = |number| ObjectHandle::Existing(crate::ObjectId::new(number, 0));
        let page = existing(3);
        let target = existing(7);
        let map = existing(6);
        let alias = existing(8);
        *document.edit_handle(alias)? = OwnedObject::Reference(target);
        let entries = document
            .edit_handle(map)?
            .as_dictionary_mut()
            .ok_or_else(|| crate::Error::Invalid("fixture map missing".into()))?;
        entries.insert(b"Image".to_vec(), OwnedObject::Reference(alias));
        let bindings = page_xobject_bindings(&document, page)?;
        assert!(bindings.complete);
        assert_eq!(bindings.handles[b"Image".as_slice()], target);
        // Cyclic and missing entries do not establish a resource binding.
        for value in [
            OwnedObject::Reference(alias),
            OwnedObject::Reference(existing(99)),
            OwnedObject::Integer(1),
        ] {
            *document.edit_handle(alias)? = value;
            let bindings = page_xobject_bindings(&document, page)?;
            assert!(!bindings.complete);
            assert!(bindings.handles.is_empty());
            assert!(
                crate::print::plan_print_downsampling(&document, &[page], 72)?
                    .resize_targets
                    .is_empty()
            );
        }
        // A missing category is valid, an unresolved category reference is not.
        *document.edit_handle(map)? = OwnedObject::Reference(existing(99));
        assert!(!page_xobject_bindings(&document, page)?.complete);
        Ok(())
    }

    #[test]
    fn missing_content_reference_is_not_a_verified_blank_page() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 99 0 R >>",
        )?;
        pdf.object(
            4,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents [6 0 R 99 0 R] >>",
        )?;
        pdf.object(
            5,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents null >>",
        )?;
        pdf.stream(6, b"", b"q Q")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;
        assert!(verified_page_content(&document, pages[0])?.is_none());
        assert!(verified_page_content(&document, pages[1])?.is_none());
        assert_eq!(
            verified_page_content(&document, pages[2])?,
            Some(Arc::default())
        );
        assert_eq!(page_content(&document, pages[1])?.as_slice(), b"q Q");
        Ok(())
    }

    #[test]
    fn page_content_presence_and_inherited_xobjects_preserve_resource_semantics() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(
            2,
            b"<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 /Resources << /XObject 7 0 R >> >>",
        )?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"")?;
        pdf.stream(5, b"/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray", &[0])?;
        pdf.object(
            6,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        pdf.object(7, b"<< /Im 5 0 R /Ignored 42 /Null null >>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;
        assert_eq!(
            page_content_if_present(&document, pages[0])?,
            Some(Arc::default())
        );
        assert_eq!(page_content_if_present(&document, pages[1])?, None);
        assert_eq!(page_content(&document, pages[1])?.as_slice(), b"");

        let first = page_xobject_bindings(&document, pages[0])?;
        assert_eq!(first, page_xobject_bindings(&document, pages[1])?);
        assert_eq!(
            first.handles,
            BTreeMap::from([(
                b"Im".to_vec(),
                ObjectHandle::Existing(crate::ObjectId::new(5, 0))
            )])
        );
        assert!(!first.complete);
        // Direct and indirect resource views share the same binding evidence.
        let root = ObjectHandle::Existing(crate::ObjectId::new(2, 0));
        let map = ObjectHandle::Existing(crate::ObjectId::new(7, 0));
        let _ = document.edit_handle(root)?;
        let _ = document.edit_handle(map)?;
        assert_eq!(page_xobject_bindings(&document, pages[0])?, first);
        *document.edit_handle(map)? = OwnedObject::Dictionary(OwnedDictionary::from([(
            b"Im".to_vec(),
            content_reference(5),
        )]));
        let complete = page_xobject_bindings(&document, pages[1])?;
        assert_eq!(complete.handles, first.handles);
        assert!(complete.complete);
        *document.edit_handle(map)? = OwnedObject::Name(b"Invalid".to_vec());
        assert_eq!(
            page_xobject_bindings(&document, pages[0])?,
            XObjectBindings {
                handles: BTreeMap::new(),
                complete: false,
            }
        );
        *document.edit_handle(map)? = OwnedObject::Null;
        assert_eq!(
            page_xobject_bindings(&document, pages[0])?,
            XObjectBindings {
                handles: BTreeMap::new(),
                complete: true,
            }
        );
        // Explicit malformed form Resources must not become an inherited scope.
        assert!(
            !resource_xobject_bindings(&document, Some(CurrentValue::Owned(&OwnedObject::Null)))?
                .complete
        );
        assert!(resource_xobject_bindings(&document, None)?.complete);

        normalize_page_contents(&mut document, &pages)?;
        assert_eq!(
            page_content_if_present(&document, pages[0])?,
            Some(Arc::default())
        );
        assert_eq!(page_content_if_present(&document, pages[1])?, None);
        Ok(())
    }

    #[test]
    fn recovered_content_is_not_rewritten_or_used_as_absence_evidence() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(
            2,
            b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 >>",
        )?;
        let resources = "/Resources << /XObject << /Im 10 0 R /Unused 11 0 R /Borrow 12 0 R >> >>";
        for (page, contents) in [(3, "7 0 R"), (4, "8 0 R"), (5, "9 0 R"), (6, "[7 0 R 42]")] {
            pdf.object(page, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] {resources} /Contents {contents} >>").as_bytes())?;
        }
        let paint = b"q  1 0 0 1 0 0 cm  /Im Do  Q";
        let encoded = crate::stream_codec::encode_flate(paint, crate::FlateLevel::SIZE)?;
        let corrupt = &encoded[..encoded.len() - 4];
        pdf.stream(7, b"/Filter /FlateDecode", corrupt)?;
        pdf.stream(8, b"/Filter /FlateDecode", &encoded)?;
        pdf.stream(9, b"", b"/Borrow Do")?;
        let samples = vec![128_u8; 100 * 100];
        let image = crate::stream_codec::encode_flate(&samples, crate::FlateLevel::SIZE)?;
        let dict = b"/Type /XObject /Subtype /Image /Width 100 /Height 100 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode";
        pdf.stream(10, dict, &image)?;
        pdf.stream(11, dict, &image)?;
        let form = crate::stream_codec::encode_flate(b"q Q", crate::FlateLevel::SIZE)?;
        pdf.stream(
            12,
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Filter /FlateDecode",
            &form[..form.len() - 4],
        )?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;

        // A warmed recovery cache must not upgrade to transformation evidence.
        assert_eq!(page_content(&document, pages[0])?.as_slice(), paint);
        assert!(verified_page_content(&document, pages[0])?.is_none());
        assert!(verified_page_content(&document, pages[3])?.is_none());
        assert_eq!(
            verified_page_content(&document, pages[1])?
                .as_deref()
                .map(Vec::as_slice),
            Some(paint.as_slice())
        );

        normalize_page_contents(&mut document, &pages)?;
        let stats = crate::prune::prune_resources(&mut document, &pages)?;
        assert_eq!(stats.xobjects, 2);
        let placement = crate::print::plan_print_downsampling(&document, &pages, 72)?;
        assert!(!placement.stats.geometry_complete);
        assert!(placement.resize_targets.is_empty());

        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let pages = output.page_handles()?;
        assert_eq!(page_content(&output, pages[0])?.as_slice(), paint);
        assert!(verified_page_content(&output, pages[0])?.is_none());
        assert_eq!(
            page_content(&output, pages[1])?.as_slice(),
            b"q\n1 0 0 1 0 0 cm\n/Im Do\nQ"
        );
        for (index, expected) in [(0, 3), (1, 1), (2, 3), (3, 3)] {
            assert_eq!(
                page_xobject_bindings(&output, pages[index])?.handles.len(),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn page_boxes_project_the_same_numeric_prefix_used_for_inheritance() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 /CropBox [1 2 101 202] /MediaBox [0 0 300 400] >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /CropBox 4 0 R >>")?;
        pdf.object(4, b"[10 20 5 0 R 220 /Extra]")?;
        pdf.object(5, b"110")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let existing = |number| ObjectHandle::Existing(crate::ObjectId::new(number, 0));
        let page = existing(3);
        let crop = document.source().syntax().pages()[0].crop_box();
        assert_eq!(
            [crop.x0, crop.y0, crop.x1, crop.y1],
            [10.0, 20.0, 110.0, 220.0]
        );
        assert_eq!(
            page_box_numbers(&document, page)?,
            Some([10.0, 20.0, 110.0, 220.0])
        );
        // Invalidating a coordinate through the overlay makes the parent CropBox effective.
        *document.edit_handle(existing(5))? = OwnedObject::Null;
        assert_eq!(
            page_box_numbers(&document, page)?,
            Some([1.0, 2.0, 101.0, 202.0])
        );
        // An inexact but numeric local box still shadows the ancestor; proof
        // clients retain the established MediaBox fallback instead.
        *document.edit_handle(existing(5))? = OwnedObject::Integer(9_007_199_254_740_993);
        assert_eq!(
            document.inherited_page_value(page, b"CropBox")?,
            Some(OwnedObject::Reference(existing(4)))
        );
        assert!(matches!(
            document.inherited_page_box(page, b"CropBox")?,
            Some(PageBoxCoordinates::Inexact)
        ));
        assert_eq!(
            page_box_numbers(&document, page)?,
            Some([0.0, 0.0, 300.0, 400.0])
        );
        // A wholly owned array uses identical prefix and reference semantics.
        *document.edit_handle(existing(4))? = OwnedObject::array(vec![
            OwnedObject::Integer(-4),
            OwnedObject::Integer(6),
            OwnedObject::Integer(70),
            OwnedObject::Integer(80),
            OwnedObject::Name(b"Trailing".to_vec()),
        ]);
        assert_eq!(
            page_box_numbers(&document, page)?,
            Some([-4.0, 6.0, 70.0, 80.0])
        );
        Ok(())
    }

    #[test]
    #[expect(
        clippy::float_cmp,
        reason = "the test intentionally models exact zero-area page-box rejection"
    )]
    fn page_box_matching_falls_back_after_rejected_crop_box() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /CropBox [0 0 0 0] /MediaBox [0 0 100 200] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let page = document.page_handles()?[0];

        let values = page_box_numbers_matching(&document, page, |values| {
            values[0] != values[2] && values[1] != values[3]
        })?;
        assert_eq!(values, Some([0.0, 0.0, 100.0, 200.0]));
        Ok(())
    }
}

//! Canonical transient COS identity, fingerprint projection and collision proof.
//!
//! Values are visited through the editable source/overlay view. Policies may
//! redirect raw references or resolve them without materializing the graph.
//! Hashes are internal candidate keys, independent of writer serialization.

use crate::{
    EditDocument, ObjectHandle as CowObjectHandle, OwnedDictionary, Result,
    source::{
        CosScalar, CurrentArrayIter, CurrentChildKey, CurrentChildren, CurrentDictionaryIter,
        CurrentValue, NumericValue, StreamIdentity,
    },
};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    collections::{BTreeMap, HashMap, HashSet},
};

pub fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

// Fingerprints are in-memory equivalence keys, not a persisted format.
// Containers are prefix-free sequences: a value tag or dictionary-entry tag
// starts each element, and a reserved end tag closes the container. Scalar
// lengths are still explicit. This permits a single pass over lazy COS cursors.
const COS_END: [u8; 1] = [0x09];
const COS_DICTIONARY_ENTRY: [u8; 1] = [0x0a];

fn hash_dictionary_key(hasher: &mut Sha256, key: &[u8]) {
    hasher.update(COS_DICTIONARY_ENTRY);
    hash_len_prefixed(hasher, key);
}

fn hash_cow_handle(hasher: &mut Sha256, handle: CowObjectHandle) {
    match handle {
        CowObjectHandle::Existing(id) => {
            hasher.update([0x70]);
            hasher.update(id.number().to_le_bytes());
            hasher.update(id.generation().to_le_bytes());
        }
        CowObjectHandle::New(id) => {
            hasher.update([0x71]);
            hasher.update((id.index() as u64).to_le_bytes());
        }
    }
}

/// Reference projection is independent of COS encoding. Recursive resource
/// fingerprints have a distinct reference tag; top-level stream projections
/// only redirect direct dictionary values, not references nested beneath them.
#[derive(Clone, Copy)]
pub enum FingerprintReferences<'a> {
    Exact,
    Recursive(&'a HashMap<CowObjectHandle, CowObjectHandle>),
    TopLevel(&'a HashMap<CowObjectHandle, CowObjectHandle>),
}

impl FingerprintReferences<'_> {
    fn hash(self, hasher: &mut Sha256, handle: CowObjectHandle, is_root: bool) {
        let handle = match self {
            Self::Recursive(redirects) => {
                hasher.update([0x70]);
                canonical_cow_redirect(handle, redirects)
            }
            Self::TopLevel(redirects) if is_root => canonical_cow_redirect(handle, redirects),
            Self::Exact | Self::TopLevel(_) => handle,
        };
        hash_cow_handle(hasher, handle);
    }
}

fn hash_stream_identity(hasher: &mut Sha256, data: StreamIdentity<'_>) {
    match data {
        StreamIdentity::Source(id) => {
            hasher.update([0x80]);
            hasher.update(id.number().to_le_bytes());
            hasher.update(id.generation().to_le_bytes());
        }
        StreamIdentity::Inline(bytes) => {
            hasher.update([0x81]);
            hash_len_prefixed(hasher, bytes.as_ref());
        }
    }
}

// A frame holds only unvisited siblings. Stream identities are emitted after
// the dictionary, not before it, preserving the unambiguous COS encoding.
enum FingerprintFrame<'a> {
    Array(CurrentArrayIter<'a>),
    Dictionary {
        entries: CurrentDictionaryIter<'a>,
        data: Option<StreamIdentity<'a>>,
    },
}

impl<'a> FingerprintFrame<'a> {
    fn next_value(&mut self, hasher: &mut Sha256) -> Option<CurrentValue<'a>> {
        match self {
            Self::Array(values) => {
                let next = values.next();
                if next.is_none() {
                    hasher.update(COS_END);
                }
                next
            }
            Self::Dictionary { entries, data } => {
                if let Some((key, value)) = entries.next() {
                    hash_dictionary_key(hasher, key.as_ref());
                    Some(value)
                } else {
                    hasher.update(COS_END);
                    if let Some(data) = data.take() {
                        hash_stream_identity(hasher, data);
                    }
                    None
                }
            }
        }
    }
}

fn hash_cos_header<'a>(
    hasher: &mut Sha256,
    object: &CurrentValue<'a>,
    references: FingerprintReferences<'_>,
    is_root: bool,
) -> Option<FingerprintFrame<'a>> {
    if let Some(scalar) = object.scalar() {
        match scalar {
            CosScalar::Null => hasher.update([0x00]),
            CosScalar::Boolean(value) => hasher.update([0x01, u8::from(value)]),
            CosScalar::Number(NumericValue::Integer(value)) => {
                hasher.update([0x02]);
                hasher.update(value.to_le_bytes());
            }
            CosScalar::Number(NumericValue::Real(value)) => {
                hasher.update([0x03]);
                hasher.update(value.to_bits().to_le_bytes());
            }
            CosScalar::Name(value) => {
                hasher.update([0x04]);
                hash_len_prefixed(hasher, value);
            }
            CosScalar::String(value) => {
                hasher.update([0x05]);
                hash_len_prefixed(hasher, value);
            }
            CosScalar::Reference(handle) => references.hash(hasher, handle, is_root),
        }
        None
    } else if let Some(values) = object.array_items() {
        hasher.update([0x06]);
        Some(FingerprintFrame::Array(values))
    } else if let Some(entries) = object.dictionary_entries() {
        let data = object.stream_identity();
        hasher.update([if data.is_some() { 0x08 } else { 0x07 }]);
        Some(FingerprintFrame::Dictionary { entries, data })
    } else {
        unreachable!("non-scalar COS value must be a container")
    }
}

pub fn hash_cos_value(
    hasher: &mut Sha256,
    root: &CurrentValue<'_>,
    references: FingerprintReferences<'_>,
) {
    let mut frames = SmallVec::<[FingerprintFrame<'_>; 4]>::new();
    if let Some(frame) = hash_cos_header(hasher, root, references, true) {
        frames.push(frame);
    }
    while let Some(frame) = frames.last_mut() {
        let Some(value) = frame.next_value(hasher) else {
            frames.pop();
            continue;
        };
        if let Some(child) = hash_cos_header(hasher, &value, references, false) {
            frames.push(child);
        }
    }
}

type ResolvedDigest = [u8; 32];

const COS_RESOLVED_REFERENCE: [u8; 1] = [0x72];

fn indirect_digest(digest: ResolvedDigest) -> ResolvedDigest {
    let mut hasher = Sha256::new();
    hasher.update(COS_RESOLVED_REFERENCE);
    hasher.update(digest);
    hasher.finalize().into()
}

struct ResolvedFrame<'a> {
    children: CurrentChildren<'a>,
    hasher: Sha256,
    alias_start: usize,
}

/// Memoize the terminal digest, not a fully expanded encoding of the
/// referenced graph. Alias chains are semantically one reference. Active
/// handles remain active until their entire subtree has been consumed.
#[derive(Default)]
struct ResolvedFingerprints {
    complete: HashMap<CowObjectHandle, ResolvedDigest>,
    active: HashSet<CowObjectHandle>,
    aliases: SmallVec<[CowObjectHandle; 4]>,
}

impl ResolvedFingerprints {
    fn finish(&mut self, start: usize, digest: ResolvedDigest) -> ResolvedDigest {
        if start == self.aliases.len() {
            return digest;
        }
        for handle in self.aliases.drain(start..) {
            self.active.remove(&handle);
            self.complete.insert(handle, digest);
        }
        indirect_digest(digest)
    }

    fn digest<'a>(
        &mut self,
        document: &'a EditDocument,
        root: CurrentValue<'a>,
    ) -> Result<Option<ResolvedDigest>> {
        let mut frames = SmallVec::<[ResolvedFrame<'a>; 4]>::new();
        let mut next = Some(root);
        let mut completed = None;
        loop {
            if let Some(mut value) = next.take() {
                let start = self.aliases.len();
                let mut cached = None;
                while let Some(handle) = value.reference() {
                    if let Some(&digest) = self.complete.get(&handle) {
                        cached = Some(digest);
                        break;
                    }
                    if !self.active.insert(handle) {
                        return Ok(None);
                    }
                    self.aliases.push(handle);
                    let Some(resolved) = document.current_value(handle)? else {
                        return Ok(None);
                    };
                    value = resolved;
                }
                if let Some(digest) = cached {
                    // Even when the first alias was already memoized, this
                    // occurrence still carries an indirect-reference tag.
                    completed = Some(if start == self.aliases.len() {
                        indirect_digest(digest)
                    } else {
                        self.finish(start, digest)
                    });
                } else {
                    let mut hasher = Sha256::new();
                    if let Some(children) = value.children(true) {
                        if value.is_stream() {
                            if [b"F".as_slice(), b"FFilter", b"FDecodeParms"]
                                .iter()
                                .any(|key| value.dictionary_entry(key).is_some())
                            {
                                return Ok(None);
                            }
                            hasher.update([0x08]);
                            hash_len_prefixed(
                                &mut hasher,
                                value.stream_bytes(document.source())?.as_ref(),
                            );
                        } else {
                            hasher.update([if value.is_dictionary() { 0x07 } else { 0x06 }]);
                        }
                        frames.push(ResolvedFrame {
                            children,
                            hasher,
                            alias_start: start,
                        });
                    } else {
                        let _ = hash_cos_header(
                            &mut hasher,
                            &value,
                            FingerprintReferences::Exact,
                            false,
                        );
                        completed = Some(self.finish(start, hasher.finalize().into()));
                    }
                }
            }

            if let Some(digest) = completed.take() {
                let Some(frame) = frames.last_mut() else {
                    return Ok(Some(digest));
                };
                frame.hasher.update(digest);
            }
            let Some(frame) = frames.last_mut() else {
                unreachable!("uncompleted fingerprint must have a container");
            };
            if let Some((key, child)) = frame.children.next() {
                if let CurrentChildKey::Dictionary(name) = key {
                    hash_dictionary_key(&mut frame.hasher, name.as_ref());
                }
                next = Some(child);
            } else {
                let Some(mut frame) = frames.pop() else {
                    unreachable!("active fingerprint frame");
                };
                frame.hasher.update(COS_END);
                completed = Some(self.finish(frame.alias_start, frame.hasher.finalize().into()));
            }
        }
    }
}

/// Hash a detached dictionary by resolving its references against the current
/// graph. Acyclic shared subgraphs are hashed once; cycles, missing objects
/// and external-file streams cannot establish semantic equivalence.
/// Embedded streams include their actual bytes and resolved dictionary.
pub fn hash_resolved_owned_dictionary(
    document: &EditDocument,
    hasher: &mut Sha256,
    dictionary: &OwnedDictionary,
) -> Result<bool> {
    let mut resolver = ResolvedFingerprints::default();
    hasher.update([0x07]);
    for (key, value) in dictionary {
        hash_dictionary_key(hasher, key);
        let Some(digest) = resolver.digest(document, CurrentValue::Owned(value))? else {
            return Ok(false);
        };
        hasher.update(digest);
    }
    hasher.update(COS_END);
    Ok(true)
}

type EqualityFrame<'a, 'b> = (CurrentChildren<'a>, CurrentChildren<'b>);

fn compare_cos_node<'a, 'b>(
    left: &CurrentValue<'a>,
    right: &CurrentValue<'b>,
    frames: &mut SmallVec<[EqualityFrame<'a, 'b>; 4]>,
) -> bool {
    match (left.scalar(), right.scalar()) {
        (Some(left), Some(right)) => return left == right,
        (None, None) => {}
        _ => return false,
    }
    if left.stream_identity() != right.stream_identity()
        || left.is_dictionary() != right.is_dictionary()
    {
        return false;
    }
    match (left.editable_children(), right.editable_children()) {
        (Some(left), Some(right)) => {
            frames.push((left, right));
            true
        }
        _ => false,
    }
}

/// Compare the exact editable COS structures, regardless of storage.
/// Hash equality is only a candidate filter; equality never follows references.
pub fn exact_cos_equal(left: &CurrentValue<'_>, right: &CurrentValue<'_>) -> bool {
    let mut frames = SmallVec::<[EqualityFrame<'_, '_>; 4]>::new();
    if !compare_cos_node(left, right, &mut frames) {
        return false;
    }
    compare_cos_frames(frames)
}

fn compare_cos_frames(mut frames: SmallVec<[EqualityFrame<'_, '_>; 4]>) -> bool {
    while let Some((left, right)) = frames.last_mut() {
        match (left.next(), right.next()) {
            (None, None) => {
                frames.pop();
            }
            (Some((left_key, left)), Some((right_key, right))) => {
                let keys_match = match (left_key, right_key) {
                    (CurrentChildKey::Array(left), CurrentChildKey::Array(right)) => left == right,
                    (CurrentChildKey::Dictionary(left), CurrentChildKey::Dictionary(right)) => {
                        left.as_ref() == right.as_ref()
                    }
                    _ => false,
                };
                if !keys_match || !compare_cos_node(&left, &right, &mut frames) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

pub fn hash_dictionary_entries<'a>(
    hasher: &mut Sha256,
    object: &CurrentValue<'a>,
    include: impl Fn(&(crate::source::CurrentKey<'a>, CurrentValue<'a>)) -> bool,
    mut hash_value: impl FnMut(&mut Sha256, &[u8], CurrentValue<'a>) -> Result<()>,
) -> Result<()> {
    let Some(entries) = object.dictionary_entries() else {
        return Err(crate::Error::Invalid(
            "expected dictionary projection".to_owned(),
        ));
    };
    hasher.update([0x07]);
    for (key, value) in entries.filter(include) {
        hash_dictionary_key(hasher, key.as_ref());
        hash_value(hasher, key.as_ref(), value)?;
    }
    hasher.update(COS_END);
    Ok(())
}

pub fn canonical_cow_redirect(
    mut handle: CowObjectHandle,
    redirects: &HashMap<CowObjectHandle, CowObjectHandle>,
) -> CowObjectHandle {
    let mut seen = HashSet::new();
    while let Some(next) = redirects.get(&handle).copied() {
        if next == handle || !seen.insert(handle) {
            break;
        }
        handle = next;
    }
    handle
}

pub fn exact_dictionary_fingerprint(object: &CurrentValue<'_>, domain: &[u8]) -> Option<[u8; 32]> {
    if !object.is_dictionary() {
        return None;
    }
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, domain);
    hash_cos_value(&mut hasher, object, FingerprintReferences::Exact);
    Some(hasher.finalize().into())
}

/// Fingerprint a synthetic dictionary of borrowed values, such as an
/// immutable page identity whose effective properties span multiple nodes.
pub fn exact_projected_dictionary_fingerprint<'a, K, V>(
    entries: impl IntoIterator<Item = (K, V)>,
    domain: &[u8],
) -> [u8; 32]
where
    K: AsRef<[u8]>,
    V: Borrow<CurrentValue<'a>>,
{
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, domain);
    hasher.update([0x07]);
    for (key, value) in entries {
        hash_dictionary_key(&mut hasher, key.as_ref());
        hash_cos_value(&mut hasher, value.borrow(), FingerprintReferences::Exact);
    }
    hasher.update(COS_END);
    hasher.finalize().into()
}

pub fn exact_projected_dictionary_equal(
    left: &BTreeMap<Vec<u8>, CurrentValue<'_>>,
    right: &BTreeMap<Vec<u8>, CurrentValue<'_>>,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|((left_key, left), (right_key, right))| {
                left_key == right_key && exact_cos_equal(left, right)
            })
}

pub fn optional_cos_equal(left: Option<CurrentValue<'_>>, right: Option<CurrentValue<'_>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => exact_cos_equal(&left, &right),
        (None, None) => true,
        _ => false,
    }
}

pub fn dictionary_projection_equal(left: &CurrentValue<'_>, right: &CurrentValue<'_>) -> bool {
    let (Some(left), Some(right)) = (left.dictionary_entries(), right.dictionary_entries()) else {
        return false;
    };
    let mut frames = SmallVec::new();
    frames.push((
        CurrentChildren::Dictionary(left),
        CurrentChildren::Dictionary(right),
    ));
    compare_cos_frames(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ObjectId, OwnedObject, test_support::ClassicPdfBuilder};

    fn resolved_digest(
        document: &EditDocument,
        dictionary: &OwnedDictionary,
    ) -> Result<Option<[u8; 32]>> {
        let mut hasher = Sha256::new();
        Ok(
            hash_resolved_owned_dictionary(document, &mut hasher, dictionary)?
                .then(|| hasher.finalize().into()),
        )
    }

    #[test]
    fn resolved_fingerprint_handles_deep_shared_dags_without_expanding_them() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [] /Count 0 >>")?;
        for base in [10, 110] {
            for id in base..base + 80 {
                let next = id + 1;
                pdf.object(id, format!("[{next} 0 R {next} 0 R]").as_bytes())?;
            }
            pdf.object(base + 80, b"42")?;
        }
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let dictionary = |id| {
            OwnedDictionary::from([(
                b"Graph".to_vec(),
                OwnedObject::Reference(CowObjectHandle::Existing(ObjectId::new(id, 0))),
            )])
        };
        let left = resolved_digest(&document, &dictionary(10))?;
        assert!(left.is_some());
        assert_eq!(left, resolved_digest(&document, &dictionary(110))?);
        *document.edit_object(ObjectId::new(190, 0))? = OwnedObject::Integer(43);
        assert_ne!(left, resolved_digest(&document, &dictionary(110))?);
        Ok(())
    }

    #[test]
    fn resolving_fingerprints_preserve_reference_semantics_and_reject_cycles() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [] /Count 0 >>")?;
        pdf.object(3, b"<< /Value [1 /RGB] >>")?;
        pdf.object(4, b"<< /Value [1 /RGB] >>")?;
        pdf.stream(5, b"", b"stream")?;
        pdf.object(6, b"<< /Cycle 6 0 R >>")?;
        pdf.stream(7, b"", b"stream")?;
        pdf.stream(8, b"", b"different")?;
        pdf.object(9, b"null")?;
        pdf.object(10, b"[11 0 R]")?;
        pdf.object(11, b"null")?;
        pdf.stream(12, b"/F (external)", b"stream")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let handle = |id| CowObjectHandle::Existing(ObjectId::new(id, 0));
        let reference = |id| OwnedObject::Reference(handle(id));
        let dict = |value| OwnedDictionary::from([(b"Value".to_vec(), value)]);
        let a = dict(reference(3));
        let b = dict(reference(4));
        let original = resolved_digest(&document, &a)?;
        assert!(original.is_some());
        assert_eq!(original, resolved_digest(&document, &b)?);
        let direct = document
            .current_owned_object(handle(3))?
            .ok_or_else(|| crate::Error::Invalid("missing fixture object".into()))?;
        assert_ne!(original, resolved_digest(&document, &dict(direct))?);
        assert!(
            resolved_digest(
                &document,
                &dict(OwnedObject::array(vec![reference(3), reference(3)]))
            )?
            .is_some()
        );
        for id in [6, 99] {
            assert!(resolved_digest(&document, &dict(reference(id)))?.is_none());
        }
        // Source indirect objects cannot contain a bare reference as their
        // object body. Exercise alias chains in the editable COS graph.
        *document.edit_handle(handle(9))? = reference(3);
        *document.edit_handle(handle(11))? = reference(10);
        assert_eq!(original, resolved_digest(&document, &dict(reference(9)))?);
        assert!(resolved_digest(&document, &dict(reference(10)))?.is_none());
        assert!(resolved_digest(&document, &dict(reference(12)))?.is_none());
        let stream = resolved_digest(&document, &dict(reference(5)))?;
        assert!(stream.is_some());
        assert_eq!(stream, resolved_digest(&document, &dict(reference(7)))?);
        assert_ne!(stream, resolved_digest(&document, &dict(reference(8)))?);
        *document.edit_handle(handle(4))? = OwnedObject::Integer(42);
        assert_ne!(original, resolved_digest(&document, &b)?);
        let nested = |depth| {
            let mut value = OwnedObject::Null;
            for _ in 0..depth {
                value = OwnedObject::array(vec![value]);
            }
            dict(value)
        };
        assert!(resolved_digest(&document, &nested(20_000))?.is_some());
        Ok(())
    }
}

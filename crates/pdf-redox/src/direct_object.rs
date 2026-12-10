use crate::{
    EditDocument, ObjectHandle as CowObjectHandle, OwnedDictionary, OwnedObject, Result,
    source::{CurrentChildKey, CurrentChildren, CurrentDictionaryIter, CurrentValue},
};
use hayro_syntax::object::{
    Array as HayroArray, Dict as HayroDict, MaybeRef as HayroMaybeRef, Object as HayroObject,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DirectPathStep {
    DictKey(Vec<u8>),
    ArrayIndex(usize),
}

pub fn object_at_direct_path_mut<'a>(
    mut object: &'a mut OwnedObject,
    path: &[DirectPathStep],
) -> Option<&'a mut OwnedObject> {
    for step in path {
        object = match step {
            DirectPathStep::DictKey(key) => object.as_dictionary_mut()?.get_mut(key.as_slice())?,
            DirectPathStep::ArrayIndex(index) => match object {
                OwnedObject::Array(values) => values.get_mut(*index)?,
                _ => return None,
            },
        };
    }
    Some(object)
}

/// Project a current value onto a direct child without resolving indirect
/// references or materializing the enclosing object.
pub fn value_at_direct_path<'a>(
    mut value: CurrentValue<'a>,
    path: &[DirectPathStep],
) -> Option<CurrentValue<'a>> {
    for step in path {
        value = match step {
            DirectPathStep::DictKey(key) => value.dictionary_entry(key)?,
            DirectPathStep::ArrayIndex(index) => value.array_items()?.nth(*index)?,
        };
    }
    Some(value)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DirectObjectTarget {
    pub root: CowObjectHandle,
    pub path: Vec<DirectPathStep>,
}

impl DirectObjectTarget {
    pub fn from_dictionary_property(
        root: CowObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
        key: &[u8],
    ) -> Option<Self> {
        Self::from_property_value(root, path, key, &dictionary.raw_value(key)?)
    }

    fn from_property_value(
        root: CowObjectHandle,
        path: &[DirectPathStep],
        key: &[u8],
        value: &CurrentValue<'_>,
    ) -> Option<Self> {
        if let Some(target) = value.reference() {
            return Some(Self {
                root: target,
                path: Vec::new(),
            });
        }
        value.is_dictionary().then(|| {
            let mut path = path.to_vec();
            path.push(DirectPathStep::DictKey(key.to_vec()));
            Self { root, path }
        })
    }

    pub fn current<'a>(&self, document: &'a EditDocument) -> Result<Option<CurrentValue<'a>>> {
        Ok(document
            .current_value(self.root)?
            .and_then(|root| value_at_direct_path(root, &self.path)))
    }

    /// Follow an indirect reference chain, retaining the actual editable
    /// location of the final value rather than the location of its alias.
    pub fn resolve(mut self, document: &EditDocument) -> Result<Option<(Self, CurrentValue<'_>)>> {
        let Some(mut value) = self.current(document)? else {
            return Ok(None);
        };
        let mut seen = BTreeSet::new();
        while let Some(handle) = value.reference() {
            if !seen.insert(handle) {
                return Ok(None);
            }
            let Some(next) = document.current_value(handle)? else {
                return Ok(None);
            };
            self.root = handle;
            self.path.clear();
            value = next;
        }
        Ok(Some((self, value)))
    }

    pub fn dictionary<'a>(&self, document: &'a EditDocument) -> Result<Option<CurrentValue<'a>>> {
        Ok(self.current(document)?.filter(CurrentValue::has_dictionary))
    }

    pub fn dictionary_entries<'a>(
        &self,
        document: &'a EditDocument,
    ) -> Result<Option<CurrentDictionaryIter<'a>>> {
        Ok(self
            .dictionary(document)?
            .and_then(|dictionary| dictionary.dictionary_entries()))
    }

    pub fn edit<'a>(&self, document: &'a mut EditDocument) -> Result<Option<&'a mut OwnedObject>> {
        let root = document.edit_handle(self.root)?;
        Ok(object_at_direct_path_mut(root, &self.path))
    }

    pub fn dictionary_mut<'a>(
        &self,
        document: &'a mut EditDocument,
    ) -> Result<Option<&'a mut OwnedDictionary>> {
        Ok(self
            .edit(document)?
            .and_then(OwnedObject::as_dictionary_mut))
    }
}

/// Dictionary keys in PDF name maps are identifiers, not semantic properties.
/// Record the locations independently of their direct/indirect representation
/// before applying property-based edits to the graph.
#[derive(Default)]
pub struct NameMapTargets {
    maps: BTreeSet<(DirectObjectTarget, DirectObjectTarget)>,
    resources: BTreeSet<(DirectObjectTarget, DirectObjectTarget)>,
    appearances: BTreeSet<(DirectObjectTarget, DirectObjectTarget)>,
}

impl NameMapTargets {
    pub fn record(
        &mut self,
        root: CowObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) {
        let owner = || DirectObjectTarget {
            root,
            path: path.to_vec(),
        };
        for key in [
            b"CharProcs".as_slice(),
            b"Colorants",
            b"RoleMap",
            b"ClassMap",
            b"Dests",
            b"Extensions",
        ] {
            if let Some(target) =
                DirectObjectTarget::from_dictionary_property(root, path, dictionary, key)
            {
                self.maps.insert((owner(), target));
            }
        }
        for key in [b"Resources".as_slice(), b"DR"] {
            if let Some(target) =
                DirectObjectTarget::from_dictionary_property(root, path, dictionary, key)
            {
                self.resources.insert((owner(), target));
            }
        }
        if let Some(target) =
            DirectObjectTarget::from_dictionary_property(root, path, dictionary, b"AP")
        {
            self.appearances.insert((owner(), target));
        }
    }

    pub fn finish(mut self, document: &EditDocument) -> Result<BTreeSet<DirectObjectTarget>> {
        for (containers, keys) in [
            (
                self.resources,
                [
                    b"Font".as_slice(),
                    b"XObject",
                    b"ExtGState",
                    b"ColorSpace",
                    b"Pattern",
                    b"Shading",
                    b"Properties",
                ]
                .as_slice(),
            ),
            (self.appearances, [b"N".as_slice(), b"R", b"D"].as_slice()),
        ] {
            for (owner, target) in containers {
                let Some((target, dictionary)) = target.resolve(document)? else {
                    continue;
                };
                if !dictionary.is_dictionary() {
                    continue;
                }
                for key in keys {
                    if let Some(child) = dictionary.dictionary_entry(key)
                        && let Some(map) = DirectObjectTarget::from_property_value(
                            target.root,
                            &target.path,
                            key,
                            &child,
                        )
                    {
                        self.maps.insert((owner.clone(), map));
                    }
                }
            }
        }
        // A name map may itself contain a name such as /Dests or /CharProcs.
        // Such keys must not classify their values as another map. Resolve
        // roles from the property-owner graph, not traversal order.
        let mut incoming = BTreeMap::<DirectObjectTarget, usize>::new();
        let mut outgoing = BTreeMap::<DirectObjectTarget, Vec<DirectObjectTarget>>::new();
        for (owner, target) in self.maps {
            // An appearance entry may reference a stream, whose dictionary
            // still contains semantic properties.
            let Some((target, value)) = target.resolve(document)? else {
                continue;
            };
            if !value.is_dictionary() {
                continue;
            }
            *incoming.entry(target.clone()).or_default() += 1;
            incoming.entry(owner.clone()).or_default();
            outgoing.entry(owner).or_default().push(target);
        }

        let mut queue: VecDeque<_> = incoming
            .iter()
            .filter(|&(_, count)| *count == 0)
            .map(|(target, _)| (target.clone(), false))
            .collect();
        let mut roles = BTreeMap::new();
        while let Some((owner, is_map)) = queue.pop_front() {
            if roles.contains_key(&owner) {
                continue;
            }
            roles.insert(owner.clone(), is_map);
            for target in outgoing.remove(&owner).into_iter().flatten() {
                if roles.contains_key(&target) {
                    continue;
                }
                if !is_map {
                    queue.push_back((target, true));
                } else if let Some(count) = incoming.get_mut(&target) {
                    *count -= 1;
                    if *count == 0 {
                        queue.push_back((target, false));
                    }
                }
            }
        }

        // If a malformed graph gives a cycle no independently established
        // semantic owner, preserve its names rather than guess their role.
        Ok(incoming
            .into_keys()
            .filter(|target| roles.get(target).copied().unwrap_or(true))
            .collect())
    }
}

#[derive(Clone, Copy)]
pub enum DirectDictionaryView<'a, 'pdf> {
    Source(&'a HayroDict<'pdf>),
    Owned(&'a OwnedDictionary),
}

impl<'a, 'pdf: 'a> DirectDictionaryView<'a, 'pdf> {
    pub fn raw_value(self, key: &[u8]) -> Option<CurrentValue<'a>> {
        match self {
            Self::Source(dictionary) => dictionary
                .get_raw(key)
                .map(|value| CurrentValue::Source(value, None)),
            Self::Owned(dictionary) => dictionary.get(key).map(CurrentValue::Owned),
        }
    }

    pub fn reference(self, key: &[u8]) -> Option<CowObjectHandle> {
        self.raw_value(key).and_then(|value| value.reference())
    }

    pub fn resolved_name(self, document: &EditDocument, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(value) = self.raw_value(key) else {
            return Ok(None);
        };
        Ok(document
            .resolve_current_value(value)?
            .and_then(|value| value.name().map(<[u8]>::to_vec)))
    }

    pub fn resolved_name_is(
        self,
        document: &EditDocument,
        key: &[u8],
        expected: &[u8],
    ) -> Result<bool> {
        let Some(value) = self.raw_value(key) else {
            return Ok(false);
        };
        Ok(document
            .resolve_current_value(value)?
            .is_some_and(|value| value.is_name(expected)))
    }

    pub fn direct_dictionary_reference(
        self,
        dictionary_key: &[u8],
        reference_key: &[u8],
    ) -> Option<CowObjectHandle> {
        let dictionary = self.raw_value(dictionary_key)?;
        if !dictionary.is_dictionary() {
            return None;
        }
        dictionary.dictionary_entry(reference_key)?.reference()
    }
}

#[derive(Clone, Copy)]
pub enum DirectArrayView<'a, 'pdf> {
    Source(&'a HayroArray<'pdf>),
    Owned(&'a [OwnedObject]),
}

impl<'a, 'pdf: 'a> DirectArrayView<'a, 'pdf> {
    fn raw_value(self, index: usize) -> Option<CurrentValue<'a>> {
        match self {
            Self::Source(array) => array
                .raw_iter()
                .nth(index)
                .map(|value| CurrentValue::Source(value, None)),
            Self::Owned(values) => values.get(index).map(CurrentValue::Owned),
        }
    }

    pub fn resolved_name_is(
        self,
        document: &EditDocument,
        index: usize,
        expected: &[u8],
    ) -> Result<bool> {
        let Some(value) = self.raw_value(index) else {
            return Ok(false);
        };
        Ok(document
            .resolve_current_value(value)?
            .is_some_and(|value| value.is_name(expected)))
    }

    /// Match a directly stored name without resolving indirect references.
    pub fn direct_name_matches(self, index: usize, predicate: impl FnOnce(&[u8]) -> bool) -> bool {
        self.raw_value(index)
            .is_some_and(|value| value.name().is_some_and(predicate))
    }

    pub fn reference(self, index: usize) -> Option<CowObjectHandle> {
        self.raw_value(index).and_then(|value| value.reference())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectWalkControl {
    Descend,
    /// Omit direct subtrees under these keys for this dictionary only.
    /// Raw references are still reported.
    DescendExcept(&'static [&'static [u8]]),
    SkipChildren,
}

pub trait DirectObjectVisitor {
    fn visit_dictionary(
        &mut self,
        _document: &EditDocument,
        _root: CowObjectHandle,
        _path: &[DirectPathStep],
        _dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        Ok(DirectWalkControl::Descend)
    }

    /// Stream dictionaries participate in the ordinary dictionary walk,
    /// but visitors that need stream-specific semantics can distinguish them.
    fn visit_stream_dictionary(
        &mut self,
        document: &EditDocument,
        root: CowObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        self.visit_dictionary(document, root, path, dictionary)
    }

    fn visit_array(
        &mut self,
        _document: &EditDocument,
        _root: CowObjectHandle,
        _path: &[DirectPathStep],
        _array: DirectArrayView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        Ok(DirectWalkControl::Descend)
    }

    fn visit_reference(
        &mut self,
        _root: CowObjectHandle,
        _path: &[DirectPathStep],
        _target: CowObjectHandle,
    ) -> Result<()> {
        Ok(())
    }

    // The owned stream representation omits source /Length, which the
    // writer generates. Visitors planning edits to that representation
    // can opt out of visiting this source-only entry.
    fn visit_source_stream_length(&self) -> bool {
        true
    }

    fn descend_dictionary_value(&self, _key: &[u8]) -> bool {
        true
    }
}

struct DirectFrame<'a> {
    children: CurrentChildren<'a>,
    excluded_keys: &'static [&'static [u8]],
}

fn visit_current_object<'a>(
    document: &EditDocument,
    root: CowObjectHandle,
    object: &CurrentValue<'a>,
    path: &[DirectPathStep],
    visitor: &mut impl DirectObjectVisitor,
) -> Result<Option<DirectFrame<'a>>> {
    if let Some(target) = object.reference() {
        visitor.visit_reference(root, path, target)?;
        return Ok(None);
    }
    let control = match object {
        CurrentValue::Source(HayroMaybeRef::NotRef(HayroObject::Dict(dictionary)), _) => visitor
            .visit_dictionary(
                document,
                root,
                path,
                DirectDictionaryView::Source(dictionary),
            )?,
        CurrentValue::Source(HayroMaybeRef::NotRef(HayroObject::Stream(stream)), _) => visitor
            .visit_stream_dictionary(
                document,
                root,
                path,
                DirectDictionaryView::Source(stream.dict()),
            )?,
        CurrentValue::Owned(OwnedObject::Stream { dictionary, .. }) => visitor
            .visit_stream_dictionary(
                document,
                root,
                path,
                DirectDictionaryView::Owned(dictionary),
            )?,
        CurrentValue::Owned(OwnedObject::Dictionary(dictionary)) => visitor.visit_dictionary(
            document,
            root,
            path,
            DirectDictionaryView::Owned(dictionary),
        )?,
        CurrentValue::Source(HayroMaybeRef::NotRef(HayroObject::Array(array)), _) => {
            visitor.visit_array(document, root, path, DirectArrayView::Source(array))?
        }
        CurrentValue::Owned(OwnedObject::Array(array)) => {
            visitor.visit_array(document, root, path, DirectArrayView::Owned(array))?
        }
        _ => return Ok(None),
    };
    let skip_length = matches!(
        object,
        CurrentValue::Source(HayroMaybeRef::NotRef(HayroObject::Stream(_)), _)
    ) && !visitor.visit_source_stream_length();
    let excluded_keys = match control {
        DirectWalkControl::Descend => &[][..],
        DirectWalkControl::DescendExcept(keys) => keys,
        DirectWalkControl::SkipChildren => return Ok(None),
    };
    Ok(object.children(skip_length).map(|children| DirectFrame {
        children,
        excluded_keys,
    }))
}

pub fn walk_direct_object(
    document: &EditDocument,
    root: CowObjectHandle,
    object: &CurrentValue<'_>,
    visitor: &mut impl DirectObjectVisitor,
) -> Result<()> {
    let mut path = Vec::new();
    let Some(children) = visit_current_object(document, root, object, &path, visitor)? else {
        return Ok(());
    };
    let mut frames = vec![children];
    while let Some(frame) = frames.last_mut() {
        if let Some((key, child)) = frame.children.next() {
            let step = match key {
                CurrentChildKey::Dictionary(key) => {
                    if child.reference().is_none()
                        && (frame.excluded_keys.contains(&key.as_ref())
                            || !visitor.descend_dictionary_value(key.as_ref()))
                    {
                        continue;
                    }
                    DirectPathStep::DictKey(key.as_ref().to_vec())
                }
                CurrentChildKey::Array(index) => DirectPathStep::ArrayIndex(index),
            };
            path.push(step);
            if let Some(children) = visit_current_object(document, root, &child, &path, visitor)? {
                frames.push(children);
            } else {
                path.pop();
            }
        } else {
            frames.pop();
            path.pop();
        }
    }
    Ok(())
}

pub fn walk_direct_output_objects(
    document: &EditDocument,
    visitor: &mut impl DirectObjectVisitor,
) -> Result<()> {
    document
        .walk_output_objects(|root, object| walk_direct_object(document, root, &object, visitor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, ObjectId, test_support::ClassicPdfBuilder};

    #[derive(Debug, PartialEq, Eq)]
    enum Visit {
        Dictionary(Vec<DirectPathStep>),
        Array(Vec<DirectPathStep>),
        Reference(Vec<DirectPathStep>, CowObjectHandle),
    }

    #[derive(Default)]
    struct Trace {
        events: Vec<Visit>,
        include_source_length: bool,
    }

    impl DirectObjectVisitor for Trace {
        fn visit_dictionary(
            &mut self,
            _: &EditDocument,
            _: CowObjectHandle,
            path: &[DirectPathStep],
            _: DirectDictionaryView<'_, '_>,
        ) -> Result<DirectWalkControl> {
            self.events.push(Visit::Dictionary(path.to_vec()));
            if matches!(path.last(), Some(DirectPathStep::DictKey(key)) if key == b"Stop") {
                Ok(DirectWalkControl::SkipChildren)
            } else {
                Ok(DirectWalkControl::Descend)
            }
        }

        fn visit_array(
            &mut self,
            _: &EditDocument,
            _: CowObjectHandle,
            path: &[DirectPathStep],
            _: DirectArrayView<'_, '_>,
        ) -> Result<DirectWalkControl> {
            self.events.push(Visit::Array(path.to_vec()));
            Ok(DirectWalkControl::Descend)
        }

        fn visit_reference(
            &mut self,
            _: CowObjectHandle,
            path: &[DirectPathStep],
            target: CowObjectHandle,
        ) -> Result<()> {
            self.events.push(Visit::Reference(path.to_vec(), target));
            Ok(())
        }

        fn visit_source_stream_length(&self) -> bool {
            self.include_source_length
        }

        fn descend_dictionary_value(&self, key: &[u8]) -> bool {
            key != b"Ignore"
        }
    }

    #[test]
    fn current_traversal_preserves_paths_filters_and_source_length_policy() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>")?;
        pdf.object(4, b"<< /Length 5 0 R /Z [<< /Length 7 0 R /Ignore [8 0 R] >> 6 0 R] /A << /Stop << /Ref 9 0 R >> /Ignore 6 0 R >> >>
stream
q Q
endstream")?;
        pdf.object(5, b"3")?;
        for id in 6..=9 {
            pdf.object(id, b"null")?;
        }
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let id = ObjectId::new(4, 0);
        let handle = CowObjectHandle::Existing(id);
        let Some(source) = document.current_value(handle)? else {
            return Err(Error::Invalid("missing source stream fixture".to_owned()));
        };
        let owned = document.source().materialize(id)?;
        let mut source_trace = Trace::default();
        walk_direct_object(&document, handle, &source, &mut source_trace)?;
        let mut owned_trace = Trace::default();
        walk_direct_object(
            &document,
            handle,
            &CurrentValue::Owned(&owned),
            &mut owned_trace,
        )?;
        let key = |key: &[u8]| DirectPathStep::DictKey(key.to_vec());
        let reference = |id| CowObjectHandle::Existing(ObjectId::new(id, 0));
        let expected = vec![
            Visit::Dictionary(vec![]),
            Visit::Dictionary(vec![key(b"A")]),
            Visit::Reference(vec![key(b"A"), key(b"Ignore")], reference(6)),
            Visit::Dictionary(vec![key(b"A"), key(b"Stop")]),
            Visit::Array(vec![key(b"Z")]),
            Visit::Dictionary(vec![key(b"Z"), DirectPathStep::ArrayIndex(0)]),
            Visit::Reference(
                vec![key(b"Z"), DirectPathStep::ArrayIndex(0), key(b"Length")],
                reference(7),
            ),
            Visit::Reference(vec![key(b"Z"), DirectPathStep::ArrayIndex(1)], reference(6)),
        ];
        assert_eq!(source_trace.events, expected);
        assert_eq!(source_trace.events, owned_trace.events);
        let mut inclusive = Trace {
            include_source_length: true,
            ..Trace::default()
        };
        let Some(source) = document.current_value(handle)? else {
            return Err(Error::Invalid("missing source stream fixture".to_owned()));
        };
        walk_direct_object(&document, handle, &source, &mut inclusive)?;
        assert_eq!(
            inclusive.events.remove(4),
            Visit::Reference(vec![key(b"Length")], reference(5))
        );
        assert_eq!(inclusive.events, expected);
        assert_eq!(
            document.source().references(id)?,
            [6, 7, 8, 9].map(|id| ObjectId::new(id, 0))
        );
        assert_eq!(owned.references(), [6, 7, 8, 9].map(reference));
        Ok(())
    }

    #[test]
    fn direct_object_target_projects_and_edits_the_same_source_or_overlay_location() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(
            1,
            b"<< /Type /Catalog /Pages 2 0 R /Direct << /N 1 >> /Indirect 4 0 R /Array [4 0 R] >>",
        )?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R >>")?;
        pdf.object(4, b"<< /N 2 >>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let existing = |number| CowObjectHandle::Existing(ObjectId::new(number, 0));
        let root = existing(1);
        let (direct, indirect) = {
            let HayroObject::Dict(dictionary) = document.source().object(ObjectId::new(1, 0))?
            else {
                return Err(Error::Invalid(
                    "missing target fixture dictionary".to_owned(),
                ));
            };
            let view = DirectDictionaryView::Source(&dictionary);
            assert!(
                DirectObjectTarget::from_dictionary_property(root, &[], view, b"Array").is_none()
            );
            let target = |key: &[u8]| {
                DirectObjectTarget::from_dictionary_property(root, &[], view, key)
                    .ok_or_else(|| Error::Invalid("missing property target".to_owned()))
            };
            (target(b"Direct")?, target(b"Indirect")?)
        };
        assert_eq!(direct.root, root);
        assert_eq!(indirect.root, existing(4));
        assert_eq!(indirect.path, []);
        assert!(matches!(
            direct.current(&document)?,
            Some(CurrentValue::Source(..))
        ));
        for target in [&direct, &indirect] {
            let Some(dictionary) = target.dictionary_mut(&mut document)? else {
                return Err(Error::Invalid("missing target dictionary".to_owned()));
            };
            dictionary.insert(b"N".to_vec(), OwnedObject::Integer(42));
            assert!(matches!(
                target.current(&document)?,
                Some(CurrentValue::Owned(..))
            ));
        }
        let raw_reference = DirectObjectTarget {
            root,
            path: vec![
                DirectPathStep::DictKey(b"Array".to_vec()),
                DirectPathStep::ArrayIndex(0),
            ],
        };
        assert_eq!(
            raw_reference
                .current(&document)?
                .and_then(|value| value.reference()),
            Some(existing(4))
        );
        assert!(raw_reference.dictionary(&document)?.is_none());
        let Some(value) = raw_reference.edit(&mut document)? else {
            return Err(Error::Invalid("missing direct reference target".to_owned()));
        };
        *value = OwnedObject::Null;
        assert!(matches!(
            raw_reference.current(&document)?,
            Some(CurrentValue::Owned(OwnedObject::Null))
        ));
        Ok(())
    }

    #[test]
    fn direct_views_resolve_overlay_names_without_changing_raw_reference_semantics() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /Mode 4 0 R /Array [4 0 R /Fit] >>",
        )?;
        pdf.object(4, b"/Fit")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        *document.edit_handle(CowObjectHandle::Existing(ObjectId::new(4, 0)))? =
            OwnedObject::Name(b"XYZ".to_vec());
        let id = ObjectId::new(3, 0);
        let HayroObject::Dict(dictionary) = document.source().object(id)? else {
            return Err(Error::Invalid("missing fixture dictionary".to_owned()));
        };
        let view = DirectDictionaryView::Source(&dictionary);
        assert!(view.resolved_name_is(&document, b"Mode", b"XYZ")?);
        assert_eq!(
            view.reference(b"Mode"),
            Some(CowObjectHandle::Existing(ObjectId::new(4, 0)))
        );
        let Some(HayroMaybeRef::NotRef(HayroObject::Array(array))) = dictionary.get_raw(b"Array")
        else {
            return Err(Error::Invalid("missing fixture array".to_owned()));
        };
        let view = DirectArrayView::Source(&array);
        assert!(view.resolved_name_is(&document, 0, b"XYZ")?);
        assert!(!view.direct_name_matches(0, |name| name == b"XYZ"));
        assert!(view.direct_name_matches(1, |name| name == b"Fit"));
        let object = document.source().materialize(id)?;
        let Some(dictionary) = object.as_dictionary() else {
            return Err(Error::Invalid("missing owned dictionary".to_owned()));
        };
        assert!(
            DirectDictionaryView::Owned(dictionary).resolved_name_is(&document, b"Mode", b"XYZ")?
        );
        Ok(())
    }
}

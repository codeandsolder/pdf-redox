use crate::jpeg::strip_jpeg_metadata;
use crate::{
    EditDocument, ObjectHandle as CowObjectHandle, OwnedDictionary, OwnedObject, PrivacyConfig,
    PrivacyLevel, Result, StreamData,
};
use crate::{
    direct_object::{
        DirectDictionaryView, DirectObjectTarget, DirectObjectVisitor, DirectPathStep,
        DirectWalkControl, NameMapTargets, walk_direct_output_objects,
    },
    source::CurrentValue,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct ScrubStats {
    pub removed: BTreeMap<String, usize>,
    pub jpeg_metadata_bytes_removed: usize,
}

impl ScrubStats {
    fn bump(&mut self, key: &str) {
        self.add(key, 1);
    }

    fn add(&mut self, key: &str, count: usize) {
        if count != 0 {
            let total = self.removed.entry(key.to_owned()).or_default();
            *total = total.saturating_add(count);
        }
    }
}

const METADATA_PRIVACY_KEYS: [(&[u8], &str); 3] = [
    (b"Metadata", "xmp-reference"),
    (b"PieceInfo", "piece-info"),
    (b"LastModified", "last-modified"),
];

const FORM_VALUE_KEYS: [&[u8]; 3] = [b"V", b"DV", b"RV"];

const DANGEROUS_ACTION_NAMES: [&[u8]; 6] = [
    b"JavaScript",
    b"Launch",
    b"SubmitForm",
    b"ImportData",
    b"Rendition",
    b"RichMediaExecute",
];

fn action_is_dangerous(document: &EditDocument, action: CurrentValue<'_>) -> Result<bool> {
    // /Next can be a single action or an array of actions, with indirect
    // references at either level. An /OpenAction destination array is not
    // a list of actions. Keep source/overlay values borrowed throughout.
    let mut pending = vec![(action, false)];
    let mut seen = BTreeSet::new();
    while let Some((value, allow_array)) = pending.pop() {
        if let Some(handle) = value.reference() {
            if seen.insert((handle, allow_array))
                && let Some(target) = document.current_value(handle)?
            {
                pending.push((target, allow_array));
            }
        } else if value.is_dictionary() {
            if let Some(kind) = value.resolved_entry(document, b"S")?
                && kind
                    .name()
                    .is_some_and(|name| DANGEROUS_ACTION_NAMES.contains(&name))
            {
                return Ok(true);
            }
            if let Some(next) = value.dictionary_entry(b"Next") {
                pending.push((next, true));
            }
        } else if allow_array && let Some(actions) = value.array_items() {
            pending.extend(actions.map(|action| (action, false)));
        }
    }
    Ok(false)
}

struct PrivacyRemovalVisitor<'a> {
    cfg: &'a PrivacyConfig,
    maps: NameMapTargets,
    removals: BTreeMap<DirectObjectTarget, Vec<(&'static [u8], &'static str)>>,
}

impl DirectObjectVisitor for PrivacyRemovalVisitor<'_> {
    fn visit_dictionary(
        &mut self,
        document: &EditDocument,
        root: CowObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        self.maps.record(root, path, dictionary);
        let mut keys = Vec::new();
        for (key, label) in METADATA_PRIVACY_KEYS {
            if dictionary.raw_value(key).is_some() {
                keys.push((key, label));
            }
        }
        if self.cfg.level == PrivacyLevel::BestEffort {
            if dictionary.raw_value(b"Thumb").is_some() {
                keys.push((b"Thumb", "thumbnail"));
            }
            if self.cfg.remove_active_content {
                if dictionary.raw_value(b"AA").is_some() {
                    keys.push((b"AA", "additional-actions"));
                }
                for (key, label) in [
                    (b"A".as_slice(), "dangerous-action"),
                    (b"OpenAction".as_slice(), "dangerous-open-action"),
                ] {
                    if let Some(action) = dictionary.raw_value(key)
                        && action_is_dangerous(document, action)?
                    {
                        keys.push((key, label));
                    }
                }
            }
        }
        if !keys.is_empty() {
            self.removals.insert(
                DirectObjectTarget {
                    root,
                    path: path.to_vec(),
                },
                keys,
            );
        }
        Ok(DirectWalkControl::Descend)
    }

    fn visit_source_stream_length(&self) -> bool {
        false
    }
}

fn scrub_reachable_cos_privacy(
    document: &mut EditDocument,
    cfg: &PrivacyConfig,
    stats: &mut ScrubStats,
) -> Result<()> {
    // Plan from the original output graph, including direct descendants.
    // Materialize only roots containing a property that must be removed.
    let mut visitor = PrivacyRemovalVisitor {
        cfg,
        maps: NameMapTargets::default(),
        removals: BTreeMap::new(),
    };
    walk_direct_output_objects(document, &mut visitor)?;
    let maps = visitor.maps.finish(document)?;
    for (target, keys) in visitor.removals {
        if maps.contains(&target) {
            continue;
        }
        let Some(dictionary) = target.dictionary_mut(document)? else {
            // A parent property was already removed with this subtree.
            continue;
        };
        for (key, label) in keys {
            if dictionary.remove(key).is_some() {
                stats.bump(label);
            }
        }
    }
    Ok(())
}

/// Apply COS-level privacy cleanup directly to the Hayro/COW graph without
/// materializing unaffected source objects.
///
/// Metadata cleanup removes `/Info`, `/ID`, `/Metadata`, `/PieceInfo`, and
/// `/LastModified`. `BestEffort` can additionally remove thumbnails and form
/// values, active content, attachment roots, signature values, and JPEG metadata.
pub fn scrub_edit_document_cos_privacy(
    document: &mut EditDocument,
    cfg: &PrivacyConfig,
) -> Result<ScrubStats> {
    let mut stats = ScrubStats::default();
    if cfg.level == PrivacyLevel::None {
        if cfg.strip_jpeg_metadata {
            scrub_jpeg_metadata(document, false, &mut stats)?;
        }
        return Ok(stats);
    }

    for (key, label) in [
        (b"Info".as_slice(), "info-dictionary"),
        (b"ID".as_slice(), "document-id"),
    ] {
        if document.trailer_mut().remove(key).is_some() {
            stats.bump(label);
        }
    }

    scrub_reachable_cos_privacy(document, cfg, &mut stats)?;

    if cfg.level == PrivacyLevel::BestEffort && cfg.remove_active_content {
        scrub_catalog_javascript_name_tree(document, &mut stats)?;
    }
    if cfg.level == PrivacyLevel::BestEffort && cfg.remove_attachments {
        scrub_catalog_attachments(document, &mut stats)?;
    }
    if cfg.level == PrivacyLevel::BestEffort && (cfg.remove_signatures || cfg.remove_form_values) {
        scrub_form_values(document, cfg, &mut stats)?;
    }
    if cfg.strip_jpeg_metadata {
        scrub_jpeg_metadata(
            document,
            cfg.level == PrivacyLevel::BestEffort && cfg.aggressive_jpeg_app_scrub,
            &mut stats,
        )?;
    }

    Ok(stats)
}

fn count_embedded_file_name_tree_entries(
    document: &EditDocument,
    value: &OwnedObject,
) -> Result<usize> {
    let mut pending = vec![CurrentValue::Owned(value)];
    let mut seen = BTreeSet::new();
    let mut count = 0usize;
    while let Some(node) = pending.pop() {
        if let Some(handle) = node.reference() {
            if seen.insert(handle)
                && let Some(target) = document.current_value(handle)?
            {
                pending.push(target);
            }
            continue;
        }
        if !node.is_dictionary() {
            continue;
        }
        if let Some(names) = node.resolved_entry(document, b"Names")?
            && let Some(items) = names.array_items()
        {
            count = count.saturating_add(items.count() / 2);
        }
        if let Some(kids) = node.resolved_entry(document, b"Kids")?
            && let Some(items) = kids.array_items()
        {
            pending.extend(items);
        }
    }
    Ok(count)
}

fn scrub_catalog_attachments(document: &mut EditDocument, stats: &mut ScrubStats) -> Result<()> {
    let catalog_handle = CowObjectHandle::Existing(document.source().catalog_id());
    let Some(snapshot) = document.current_owned_object(catalog_handle)? else {
        return Ok(());
    };
    let Some(catalog) = snapshot.as_dictionary() else {
        return Ok(());
    };
    let names = catalog.get(b"Names".as_slice()).cloned();
    let associated = catalog.contains_key(b"AF".as_slice());

    if let Some(names) = names {
        let embedded_value = match &names {
            OwnedObject::Reference(handle) => {
                document.current_owned_object(*handle)?.and_then(|object| {
                    object
                        .as_dictionary()
                        .and_then(|dict| dict.get(b"EmbeddedFiles".as_slice()).cloned())
                })
            }
            OwnedObject::Dictionary(dict) => dict.get(b"EmbeddedFiles".as_slice()).cloned(),
            _ => None,
        };
        let embedded_count = if let Some(value) = embedded_value.as_ref() {
            count_embedded_file_name_tree_entries(document, value)?
        } else {
            0
        };
        match names {
            OwnedObject::Reference(handle) => match handle {
                CowObjectHandle::Existing(id) => {
                    if let Some(dictionary) = document.edit_object(id)?.as_dictionary_mut()
                        && dictionary.remove(b"EmbeddedFiles".as_slice()).is_some()
                    {
                        stats.bump("embedded-file-name-tree");
                        stats.add("embedded-file", embedded_count);
                    }
                }
                CowObjectHandle::New(id) => {
                    if let Ok(object) = document.edit_added_object(id)
                        && let Some(dictionary) = object.as_dictionary_mut()
                        && dictionary.remove(b"EmbeddedFiles".as_slice()).is_some()
                    {
                        stats.bump("embedded-file-name-tree");
                        stats.add("embedded-file", embedded_count);
                    }
                }
            },
            OwnedObject::Dictionary(_) => {
                let catalog_id = document.source().catalog_id();
                if let Some(catalog) = document.edit_object(catalog_id)?.as_dictionary_mut()
                    && let Some(OwnedObject::Dictionary(names)) =
                        catalog.get_mut(b"Names".as_slice())
                    && names.remove(b"EmbeddedFiles".as_slice()).is_some()
                {
                    stats.bump("embedded-file-name-tree");
                    stats.add("embedded-file", embedded_count);
                }
            }
            _ => {}
        }
    }
    if associated {
        let catalog_id = document.source().catalog_id();
        if let Some(catalog) = document.edit_object(catalog_id)?.as_dictionary_mut()
            && catalog.remove(b"AF".as_slice()).is_some()
        {
            stats.bump("associated-files");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FormScope {
    AcroForm,
    Fields { signature: bool },
    Field { signature: bool },
}

struct FormNode<'a> {
    target: DirectObjectTarget,
    value: CurrentValue<'a>,
    scope: FormScope,
}

impl<'a> FormNode<'a> {
    fn property(&self, key: &[u8], scope: FormScope) -> Option<Self> {
        let value = self.value.dictionary_entry(key)?;
        let mut target = self.target.clone();
        target.path.push(DirectPathStep::DictKey(key.to_vec()));
        Some(Self {
            target,
            value,
            scope,
        })
    }
}

/// Plan field edits against the actual AcroForm hierarchy. Direct field
/// dictionaries and indirect field arrays use the same path representation.
/// An inherited /FT applies until overridden by a descendant; track that
/// finite context on indirect edges so cycles and aliased fields terminate.
fn form_value_targets(
    document: &EditDocument,
    cfg: &PrivacyConfig,
) -> Result<BTreeMap<DirectObjectTarget, bool>> {
    let root = CowObjectHandle::Existing(document.source().catalog_id());
    let Some(catalog) = document.current_value(root)? else {
        return Ok(BTreeMap::new());
    };
    let Some(acroform) = catalog.dictionary_entry(b"AcroForm") else {
        return Ok(BTreeMap::new());
    };
    let mut pending = vec![FormNode {
        target: DirectObjectTarget {
            root,
            path: vec![DirectPathStep::DictKey(b"AcroForm".to_vec())],
        },
        value: acroform,
        scope: FormScope::AcroForm,
    }];
    let mut seen = BTreeSet::new();
    let mut targets = BTreeMap::new();
    while let Some(node) = pending.pop() {
        if let Some(handle) = node.value.reference() {
            if seen.insert((handle, node.scope))
                && let Some(value) = document.current_value(handle)?
            {
                pending.push(FormNode {
                    target: DirectObjectTarget {
                        root: handle,
                        path: Vec::new(),
                    },
                    value,
                    scope: node.scope,
                });
            }
            continue;
        }
        match node.scope {
            FormScope::AcroForm if node.value.is_dictionary() => {
                pending.extend(node.property(b"Fields", FormScope::Fields { signature: false }));
            }
            FormScope::Fields { signature } => {
                if let Some(items) = node.value.array_items() {
                    for (index, value) in items.enumerate() {
                        let mut target = node.target.clone();
                        target.path.push(DirectPathStep::ArrayIndex(index));
                        pending.push(FormNode {
                            target,
                            value,
                            scope: FormScope::Field { signature },
                        });
                    }
                }
            }
            FormScope::Field { signature } if node.value.is_dictionary() => {
                let signature = node
                    .value
                    .resolved_entry(document, b"FT")?
                    .as_ref()
                    .and_then(CurrentValue::name)
                    .map_or(signature, |name| name == b"Sig");
                let has_value = if cfg.remove_form_values {
                    FORM_VALUE_KEYS
                        .iter()
                        .any(|key| node.value.dictionary_entry(key).is_some())
                } else {
                    signature && node.value.dictionary_entry(b"V").is_some()
                };
                if has_value {
                    targets
                        .entry(node.target.clone())
                        .and_modify(|previous| *previous |= signature)
                        .or_insert(signature);
                }
                pending.extend(node.property(b"Kids", FormScope::Fields { signature }));
            }
            _ => {}
        }
    }
    Ok(targets)
}

fn scrub_form_values(
    document: &mut EditDocument,
    cfg: &PrivacyConfig,
    stats: &mut ScrubStats,
) -> Result<()> {
    for (target, signature) in form_value_targets(document, cfg)? {
        let Some(dictionary) = target.dictionary_mut(document)? else {
            continue;
        };
        for key in FORM_VALUE_KEYS {
            let label = if key == b"V" && signature && cfg.remove_signatures {
                "signature-values"
            } else if cfg.remove_form_values {
                "form-value"
            } else {
                continue;
            };
            if dictionary.remove(key).is_some() {
                stats.bump(label);
            }
        }
    }
    if cfg.remove_signatures {
        // Document permissions and the document security store contain
        // signature dictionaries and validation data independently of fields.
        let catalog = document.source().catalog_id();
        let properties = [
            (b"Perms".as_slice(), "signature-permissions"),
            (b"DSS".as_slice(), "signature-validation-data"),
        ];
        let Some(value) = document.current_value(CowObjectHandle::Existing(catalog))? else {
            return Ok(());
        };
        if properties
            .iter()
            .any(|(key, _)| value.dictionary_entry(key).is_some())
            && let Some(dictionary) = document.edit_object(catalog)?.as_dictionary_mut()
        {
            for (key, label) in properties {
                if dictionary.remove(key).is_some() {
                    stats.bump(label);
                }
            }
        }
    }
    Ok(())
}

fn scrub_jpeg_metadata(
    document: &mut EditDocument,
    aggressive: bool,
    stats: &mut ScrubStats,
) -> Result<()> {
    for handle in document.reachable_streams()? {
        let Some(stream) = document.current_value(handle)? else {
            continue;
        };
        // A DCT filter can be a name or the sole entry of a filter array.
        // Do not interpret external-file stream bytes as inline JPEG data.
        if crate::stream_codec::InlineFilterConfiguration::from_stream(&stream).is_err() {
            continue;
        }
        let Some(mut filter) = stream.resolved_entry(document, b"Filter")? else {
            continue;
        };
        if let Some(mut filters) = filter.array_items() {
            let Some(first) = filters.next() else {
                continue;
            };
            if filters.next().is_some() {
                continue;
            }
            let Some(resolved) = document.resolve_current_value(first)? else {
                continue;
            };
            filter = resolved;
        }
        if !matches!(filter.name(), Some(b"DCTDecode" | b"DCT")) {
            continue;
        }
        let raw = stream.stream_bytes(document.source())?;
        let Some((clean, removed)) = strip_jpeg_metadata(raw.as_ref(), aggressive) else {
            continue;
        };
        let object = document.edit_handle(handle)?;
        if let OwnedObject::Stream { data, .. } = object {
            *data = StreamData::Owned(clean.into());
            stats.bump("jpeg-metadata-stream");
            stats.jpeg_metadata_bytes_removed += removed;
        }
    }
    Ok(())
}

fn scrub_catalog_javascript_name_tree(
    document: &mut EditDocument,
    stats: &mut ScrubStats,
) -> Result<()> {
    let catalog = CowObjectHandle::Existing(document.source().catalog_id());
    let Some(catalog_object) = document.current_owned_object(catalog)? else {
        return Ok(());
    };
    let Some(catalog_dictionary) = catalog_object.as_dictionary() else {
        return Ok(());
    };
    let Some(names) = catalog_dictionary.get(b"Names".as_slice()).cloned() else {
        return Ok(());
    };

    match names {
        OwnedObject::Reference(handle) => {
            let Some(names_object) = document.current_owned_object(handle)? else {
                return Ok(());
            };
            let Some(names_dictionary) = names_object.as_dictionary() else {
                return Ok(());
            };
            if !names_dictionary.contains_key(b"JavaScript".as_slice()) {
                return Ok(());
            }
            match handle {
                CowObjectHandle::Existing(id) => {
                    if let Some(dictionary) = document.edit_object(id)?.as_dictionary_mut()
                        && dictionary.remove(b"JavaScript".as_slice()).is_some()
                    {
                        stats.bump("javascript-name-tree");
                    }
                }
                CowObjectHandle::New(id) => {
                    if let Ok(object) = document.edit_added_object(id)
                        && let Some(dictionary) = object.as_dictionary_mut()
                        && dictionary.remove(b"JavaScript".as_slice()).is_some()
                    {
                        stats.bump("javascript-name-tree");
                    }
                }
            }
        }
        OwnedObject::Dictionary(_) => {
            let catalog_id = document.source().catalog_id();
            if let Some(catalog_dictionary) = document.edit_object(catalog_id)?.as_dictionary_mut()
                && let Some(OwnedObject::Dictionary(names_dictionary)) =
                    catalog_dictionary.get_mut(b"Names".as_slice())
                && names_dictionary.remove(b"JavaScript".as_slice()).is_some()
            {
                stats.bump("javascript-name-tree");
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, SourcePdf, test_support::ClassicPdfBuilder};

    fn privacy_fixture() -> Result<Vec<u8>> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(
            1,
            b"<< /Type /Catalog /Pages 2 0 R /Metadata 5 0 R /OpenAction 6 0 R >>",
        )?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources <<>> /Contents 4 0 R /PieceInfo << /Private true >> /LastModified (today) >>")?;
        pdf.stream(4, b"", b"q Q")?;
        pdf.stream(5, b"/Type /Metadata /Subtype /XML", b"<xmp/>")?;
        pdf.object(6, b"<< /S /JavaScript /JS (app.alert('x')) >>")?;
        pdf.finish(1)
    }

    fn chained_actions_fixture() -> Result<Vec<u8>> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /OpenAction 6 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Annots [7 0 R 16 0 R] >>",
        )?;
        pdf.stream(4, b"", b"q Q")?;
        // The first actions are benign. Only a subsequent chained action is
        // executable. Both chains contain an indirect-reference cycle.
        pdf.object(6, b"<< /S /URI /URI (https://example.org/) /Next 9 0 R >>")?;
        pdf.object(
            7,
            b"<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /A 8 0 R >>",
        )?;
        pdf.object(8, b"<< /S /GoTo /D [3 0 R /Fit] /Next [10 0 R 11 0 R] >>")?;
        pdf.object(9, b"<< /S /JavaScript /JS (app.alert('x')) /Next 6 0 R >>")?;
        pdf.object(10, b"<< /S /URI /URI (https://example.org/) /Next 8 0 R >>")?;
        pdf.object(11, b"<< /S /Launch /F (calc) >>")?;
        // A benign cycle must terminate and must not cause its /A to be
        // removed simply because it has a /Next chain.
        pdf.object(
            12,
            b"<< /S /URI /URI (https://example.org/) /Next [13 0 R] >>",
        )?;
        pdf.object(13, b"<< /S /GoTo /D [3 0 R /Fit] /Next 12 0 R >>")?;
        pdf.object(
            16,
            b"<< /Type /Annot /Subtype /Link /Rect [20 20 30 30] /A 12 0 R >>",
        )?;
        pdf.finish(1)
    }

    #[test]
    fn best_effort_scrub_follows_indirect_next_actions_and_cycles() -> Result<()> {
        let mut document = EditDocument::from_bytes(chained_actions_fixture()?)?;
        let cfg = PrivacyConfig {
            level: PrivacyLevel::BestEffort,
            remove_active_content: true,
            ..PrivacyConfig::default()
        };
        let stats = scrub_edit_document_cos_privacy(&mut document, &cfg)?;
        assert_eq!(stats.removed.get("dangerous-open-action"), Some(&1));
        assert_eq!(stats.removed.get("dangerous-action"), Some(&1));

        let catalog = document
            .current_owned_object(CowObjectHandle::Existing(document.source().catalog_id()))?
            .ok_or_else(|| Error::Invalid("missing catalog".to_owned()))?;
        assert!(
            !catalog
                .as_dictionary()
                .is_some_and(|dictionary| dictionary.contains_key(b"OpenAction".as_slice()))
        );
        let dangerous_link = document
            .current_owned_object(CowObjectHandle::Existing(crate::ObjectId::new(7, 0)))?
            .ok_or_else(|| Error::Invalid("missing link".to_owned()))?;
        assert!(
            !dangerous_link
                .as_dictionary()
                .is_some_and(|dictionary| dictionary.contains_key(b"A".as_slice()))
        );
        let benign_link = document
            .current_owned_object(CowObjectHandle::Existing(crate::ObjectId::new(16, 0)))?
            .ok_or_else(|| Error::Invalid("missing benign link".to_owned()))?;
        assert!(
            benign_link
                .as_dictionary()
                .is_some_and(|dictionary| dictionary.contains_key(b"A".as_slice()))
        );

        let compact = SourcePdf::from_bytes(document.write_compact()?)?;
        let catalog = compact.materialize(compact.catalog_id())?;
        assert!(
            !catalog
                .as_dictionary()
                .is_some_and(|dictionary| dictionary.contains_key(b"OpenAction".as_slice()))
        );
        Ok(())
    }

    #[test]
    fn action_scanner_handles_destination_arrays_and_owned_next_references() -> Result<()> {
        let mut document = EditDocument::from_bytes(chained_actions_fixture()?)?;
        let page = CowObjectHandle::Existing(crate::ObjectId::new(3, 0));
        let destination = OwnedObject::array(vec![
            OwnedObject::Reference(page),
            OwnedObject::Name(b"Fit".to_vec()),
        ]);
        assert!(!action_is_dangerous(
            &document,
            CurrentValue::Owned(&destination)
        )?);
        let first = CowObjectHandle::New(document.add_object(OwnedObject::Dictionary(
            OwnedDictionary::from([(b"S".to_vec(), OwnedObject::Name(b"URI".to_vec()))]),
        )));
        let second = CowObjectHandle::New(document.add_object(OwnedObject::Dictionary(
            OwnedDictionary::from([(b"S".to_vec(), OwnedObject::Name(b"JavaScript".to_vec()))]),
        )));
        let next_actions = CowObjectHandle::New(document.add_object(OwnedObject::array(vec![
            OwnedObject::Reference(first),
            OwnedObject::Reference(second),
        ])));
        let OwnedObject::Dictionary(root) = document.edit_handle(first)? else {
            return Err(Error::Invalid("missing owned first action".to_owned()));
        };
        root.insert(b"Next".to_vec(), OwnedObject::Reference(next_actions));
        assert!(action_is_dangerous(
            &document,
            CurrentValue::Owned(&OwnedObject::Reference(first))
        )?);
        let direct_chained_action = OwnedObject::Dictionary(OwnedDictionary::from([
            (b"S".to_vec(), OwnedObject::Name(b"URI".to_vec())),
            (
                b"Next".to_vec(),
                OwnedObject::Dictionary(OwnedDictionary::from([(
                    b"S".to_vec(),
                    OwnedObject::Name(b"Launch".to_vec()),
                )])),
            ),
        ]));
        assert!(action_is_dangerous(
            &document,
            CurrentValue::Owned(&direct_chained_action)
        )?);

        // The destination must remain a destination when stored as
        // /OpenAction, even if it references a page object.
        let catalog_id = document.source().catalog_id();
        let catalog = document.edit_object(catalog_id)?;
        let catalog = catalog
            .as_dictionary_mut()
            .ok_or_else(|| Error::Invalid("catalog not a dictionary".to_owned()))?;
        catalog.insert(b"OpenAction".to_vec(), destination);
        let cfg = PrivacyConfig {
            level: PrivacyLevel::BestEffort,
            remove_active_content: true,
            ..PrivacyConfig::default()
        };
        let _ = scrub_edit_document_cos_privacy(&mut document, &cfg)?;
        let catalog = document
            .current_owned_object(CowObjectHandle::Existing(document.source().catalog_id()))?
            .ok_or_else(|| Error::Invalid("missing catalog".to_owned()))?;
        assert!(
            catalog
                .as_dictionary()
                .is_some_and(|dictionary| dictionary.contains_key(b"OpenAction".as_slice()))
        );
        Ok(())
    }

    #[test]
    fn form_scrub_follows_inheritance_and_direct_fields_beyond_old_depth_limit() -> Result<()> {
        struct FieldProbe {
            values: BTreeMap<Vec<u8>, [bool; 3]>,
            signature_dictionaries: usize,
        }
        impl DirectObjectVisitor for FieldProbe {
            fn visit_dictionary(
                &mut self,
                document: &EditDocument,
                _: CowObjectHandle,
                _: &[DirectPathStep],
                dictionary: DirectDictionaryView<'_, '_>,
            ) -> Result<DirectWalkControl> {
                if let Some(name) = dictionary.raw_value(b"T")
                    && let Some(name) = name.string()
                {
                    self.values.insert(
                        name.to_vec(),
                        FORM_VALUE_KEYS.map(|key| dictionary.raw_value(key).is_some()),
                    );
                }
                if dictionary.resolved_name_is(document, b"Type", b"Sig")? {
                    self.signature_dictionaries += 1;
                }
                Ok(DirectWalkControl::Descend)
            }
        }

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields 4 0 R >> /Perms << /DocMDP 145 0 R >> /DSS << /Certs [146 0 R] >> /Extra << /T (unrelated) /FT /Tx /V (keep) >> >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        pdf.object(4, b"[10 0 R << /FT /Tx /Kids [<< /T (text) /V (text) /DV (default) /RV (rich) >>] >> << /FT /Sig /T (direct signature) /V 144 0 R >>]")?;
        pdf.object(10, b"<< /FT /Sig /Kids [11 0 R] >>")?;
        for id in 11..140 {
            pdf.object(id, format!("<< /Kids [{} 0 R] >>", id + 1).as_bytes())?;
        }
        pdf.object(140, b"<< /Kids 141 0 R >>")?;
        pdf.object(
            141,
            b"[10 0 R << /T (deep signature) /V 144 0 R >> << /FT /Tx /T (override) /V (value) >>]",
        )?;
        pdf.object(144, b"<< /Type /Sig /Contents (signature contents) >>")?;
        pdf.object(145, b"<< /Type /Sig /Contents (certification signature) >>")?;
        pdf.stream(146, b"", b"certificate")?;
        let input = pdf.finish(1)?;
        for (remove_signatures, remove_form_values) in [(true, false), (false, true), (true, true)]
        {
            let mut document = EditDocument::from_bytes(input.clone())?;
            let stats = scrub_edit_document_cos_privacy(
                &mut document,
                &PrivacyConfig {
                    level: PrivacyLevel::BestEffort,
                    remove_signatures,
                    remove_form_values,
                    ..PrivacyConfig::default()
                },
            )?;
            let rewritten = EditDocument::from_bytes(document.write_compact()?)?;
            let catalog = rewritten
                .current_value(CowObjectHandle::Existing(rewritten.source().catalog_id()))?
                .ok_or_else(|| Error::Invalid("missing catalog".into()))?;
            assert_eq!(
                catalog.dictionary_entry(b"Perms").is_none(),
                remove_signatures
            );
            assert_eq!(
                catalog.dictionary_entry(b"DSS").is_none(),
                remove_signatures
            );
            let mut probe = FieldProbe {
                values: BTreeMap::new(),
                signature_dictionaries: 0,
            };
            walk_direct_output_objects(&rewritten, &mut probe)?;
            for name in [b"direct signature".as_slice(), b"deep signature"] {
                assert_eq!(probe.values.get(name), Some(&[false, false, false]));
            }
            assert_eq!(
                probe.values.get(b"text".as_slice()),
                Some(&[!remove_form_values; 3])
            );
            assert_eq!(
                probe.values.get(b"override".as_slice()),
                Some(&[!remove_form_values, false, false])
            );
            assert_eq!(
                probe.values.get(b"unrelated".as_slice()),
                Some(&[true, false, false])
            );
            assert_eq!(
                probe.signature_dictionaries,
                usize::from(!remove_signatures)
            );
            assert_eq!(
                stats
                    .removed
                    .get("signature-values")
                    .copied()
                    .unwrap_or_default(),
                if remove_signatures { 2 } else { 0 }
            );
            assert_eq!(
                stats.removed.get("form-value").copied().unwrap_or_default(),
                if remove_form_values {
                    if remove_signatures { 4 } else { 6 }
                } else {
                    0
                }
            );
        }
        Ok(())
    }

    #[test]
    fn attachment_removal_counts_deep_shared_and_cyclic_name_tree_once() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R /Dests << /Names [(keep) [3 0 R /Fit]] >> >> >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        for id in 4..256 {
            let body = format!("<< /Kids [{} 0 R] >>", id + 1);
            pdf.object(id, body.as_bytes())?;
        }
        pdf.object(256, b"<< /Kids [4 0 R 257 0 R 258 0 R] >>")?;
        pdf.object(257, b"<< /Names [(one) 259 0 R (two) 259 0 R] >>")?;
        pdf.object(258, b"<< /Kids [257 0 R] >>")?;
        pdf.object(
            259,
            b"<< /Type /Filespec /F (private.txt) /EF << /F 260 0 R >> >>",
        )?;
        pdf.stream(260, b"/Type /EmbeddedFile", b"private attachment contents")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let stats = scrub_edit_document_cos_privacy(
            &mut document,
            &PrivacyConfig {
                level: PrivacyLevel::BestEffort,
                remove_attachments: true,
                ..PrivacyConfig::default()
            },
        )?;
        assert_eq!(stats.removed.get("embedded-file-name-tree"), Some(&1));
        assert_eq!(stats.removed.get("embedded-file"), Some(&2));
        let rewritten_bytes = document.write_compact()?;
        assert!(
            !rewritten_bytes
                .windows(b"private attachment contents".len())
                .any(|window| window == b"private attachment contents")
        );
        let rewritten = EditDocument::from_bytes(rewritten_bytes)?;
        let catalog = rewritten
            .current_value(CowObjectHandle::Existing(rewritten.source().catalog_id()))?
            .ok_or_else(|| Error::Invalid("missing catalog".to_owned()))?;
        let names = catalog
            .resolved_entry(&rewritten, b"Names")?
            .ok_or_else(|| Error::Invalid("missing names".to_owned()))?;
        assert!(names.dictionary_entry(b"EmbeddedFiles").is_none());
        assert!(names.dictionary_entry(b"Dests").is_some());
        Ok(())
    }

    #[test]
    fn explicit_jpeg_scrub_handles_single_filters_without_removing_document_metadata() -> Result<()>
    {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe1, 0, 6, b'E', b'X', b'I', b'F', 0xff, 0xda, 0, 2, 0x11, 0x22,
            0xff, 0xd9,
        ];
        let clean = [0xff, 0xd8, 0xff, 0xda, 0, 2, 0x11, 0x22, 0xff, 0xd9];
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /Extra [4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] /Metadata 10 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        pdf.stream(4, b"/Filter /DCTDecode", &jpeg)?;
        pdf.stream(5, b"/Filter /DCT", &jpeg)?;
        pdf.stream(6, b"/Filter [9 0 R]", &jpeg)?;
        pdf.stream(7, b"/Filter [/FlateDecode /DCTDecode]", &jpeg)?;
        pdf.stream(8, b"/Filter /DCTDecode /F (external.jpg)", &jpeg)?;
        pdf.object(9, b"/DCTDecode")?;
        pdf.stream(10, b"/Type /Metadata /Subtype /XML", b"<private/>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let stats = scrub_edit_document_cos_privacy(
            &mut document,
            &PrivacyConfig {
                strip_jpeg_metadata: true,
                ..PrivacyConfig::default()
            },
        )?;
        assert_eq!(stats.jpeg_metadata_bytes_removed, 24);
        assert_eq!(stats.removed.get("jpeg-metadata-stream"), Some(&3));
        let rewritten = EditDocument::from_bytes(document.write_compact()?)?;
        let catalog = rewritten
            .current_value(CowObjectHandle::Existing(rewritten.source().catalog_id()))?
            .ok_or_else(|| Error::Invalid("missing catalog".to_owned()))?;
        assert!(catalog.dictionary_entry(b"Metadata").is_some());
        let extras = catalog
            .resolved_entry(&rewritten, b"Extra")?
            .and_then(|value| value.array_items())
            .ok_or_else(|| Error::Invalid("missing extra streams".to_owned()))?;
        let mut checked = 0;
        for (index, reference) in extras.enumerate() {
            let stream = rewritten
                .resolve_current_value(reference)?
                .ok_or_else(|| Error::Invalid("missing extra stream".to_owned()))?;
            let payload = stream.stream_bytes(rewritten.source())?;
            assert_eq!(
                payload.as_ref(),
                if index < 3 {
                    clean.as_slice()
                } else {
                    jpeg.as_slice()
                }
            );
            checked += 1;
        }
        assert_eq!(checked, 5);
        Ok(())
    }

    #[test]
    fn nested_privacy_properties_are_removed_without_deleting_named_resources() -> Result<()> {
        use crate::content::{effective_page_resources, resolved_dictionary};
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Font << /Metadata 5 0 R /PieceInfo 5 0 R /Dests 5 0 R >> /ExtGState 6 0 R /XObject << /Thumb 8 0 R >> >> /Contents 4 0 R /Extra [<< /Metadata 9 0 R /PieceInfo << /Private (secret) >> /LastModified (today) /A << /S /URI /Next << /S /JavaScript /JS (bad) >> >> /AA << /O << /S /Launch /F (bad) >> >> >>] >>")?;
        pdf.stream(4, b"", b"BT /Metadata 12 Tf (Hello) Tj ET /AA gs /Thumb Do")?;
        pdf.object(
            5,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Metadata 9 0 R >>",
        )?;
        pdf.object(6, b"<< /AA 7 0 R >>")?;
        pdf.object(7, b"<< /Type /ExtGState /CA 1 >>")?;
        pdf.stream(
            8,
            b"/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << >> /Metadata 9 0 R",
            b"q Q",
        )?;
        pdf.stream(9, b"/Type /Metadata /Subtype /XML", b"<private/>")?;
        let input = pdf.finish(1)?;
        for preserve_first in [false, true] {
            let mut document = EditDocument::from_bytes(input.clone())?;
            if preserve_first {
                crate::preservation::drop_private_authoring_data(
                    &mut document,
                    &mut crate::report::PreservationStats::default(),
                )?;
            }
            let stats = scrub_edit_document_cos_privacy(
                &mut document,
                &PrivacyConfig {
                    level: PrivacyLevel::BestEffort,
                    remove_active_content: true,
                    ..PrivacyConfig::default()
                },
            )?;
            assert_eq!(stats.removed.get("xmp-reference"), Some(&3));
            assert_eq!(stats.removed.get("dangerous-action"), Some(&1));
            assert_eq!(stats.removed.get("additional-actions"), Some(&1));
            let rewritten = EditDocument::from_bytes(document.write_compact()?)?;
            let pages = rewritten.page_handles()?;
            let resources = effective_page_resources(&rewritten, pages[0])?;
            let fonts = resolved_dictionary(&rewritten, resources.get(b"Font".as_slice()))?
                .ok_or_else(|| Error::Invalid("missing fonts".into()))?;
            for name in [b"Metadata".as_slice(), b"PieceInfo", b"Dests"] {
                let font = resolved_dictionary(&rewritten, fonts.get(name))?
                    .ok_or_else(|| Error::Invalid("missing named font".into()))?;
                assert!(!font.contains_key(b"Metadata".as_slice()));
            }
            let graphics_resources =
                resolved_dictionary(&rewritten, resources.get(b"ExtGState".as_slice()))?
                    .ok_or_else(|| Error::Invalid("missing graphics states".into()))?;
            assert!(graphics_resources.contains_key(b"AA".as_slice()));
            let xobjects = resolved_dictionary(&rewritten, resources.get(b"XObject".as_slice()))?
                .ok_or_else(|| Error::Invalid("missing XObjects".into()))?;
            assert!(xobjects.contains_key(b"Thumb".as_slice()));
            let page = rewritten
                .current_value(pages[0])?
                .ok_or_else(|| Error::Invalid("missing page".into()))?;
            let extra = page
                .dictionary_entry(b"Extra")
                .and_then(|array| array.array_items()?.next())
                .ok_or_else(|| Error::Invalid("missing retained direct dictionary".into()))?;
            for key in [
                b"Metadata".as_slice(),
                b"PieceInfo",
                b"LastModified",
                b"A",
                b"AA",
            ] {
                assert!(extra.dictionary_entry(key).is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn best_effort_scrub_removes_metadata_and_dangerous_open_action() -> Result<()> {
        let mut document = EditDocument::from_bytes(privacy_fixture()?)?;
        let stats = scrub_edit_document_cos_privacy(
            &mut document,
            &PrivacyConfig {
                level: PrivacyLevel::BestEffort,
                remove_active_content: true,
                ..PrivacyConfig::default()
            },
        )?;
        assert!(!stats.removed.is_empty());
        let source = SourcePdf::from_bytes(document.write_compact()?)?;
        let catalog = source.materialize(source.catalog_id())?;
        let catalog = catalog
            .as_dictionary()
            .ok_or_else(|| Error::Invalid("rewritten catalog is not a dictionary".to_owned()))?;
        assert!(!catalog.contains_key(b"Metadata".as_slice()));
        assert!(!catalog.contains_key(b"OpenAction".as_slice()));
        let page_id = source
            .page_ids()
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("rewritten fixture lost its page".to_owned()))?;
        let page = source.materialize(page_id)?;
        let page = page
            .as_dictionary()
            .ok_or_else(|| Error::Invalid("rewritten page is not a dictionary".to_owned()))?;
        assert!(!page.contains_key(b"PieceInfo".as_slice()));
        assert!(!page.contains_key(b"LastModified".as_slice()));
        Ok(())
    }
}

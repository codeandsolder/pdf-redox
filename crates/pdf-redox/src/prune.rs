use crate::{
    EditDocument, ObjectHandle, OwnedDictionary, OwnedObject, Result,
    content::{
        content_evidence, form_resources, page_resources, resolved_dictionary,
        verified_form_content, verified_page_content,
    },
    content_stream::resource_type_for_operator,
    raster_layout::RasterLayoutStats,
    source::{ContentDecodeMode, CurrentValue},
};
use std::collections::{BTreeMap, BTreeSet};

type ResourceNamesByType = BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>;

type ResourceUsageByTarget = BTreeMap<ObjectHandle, ResourceNamesByType>;

/// A resource-name inventory proven complete by the raster scanner. The
/// owned maps cannot be detached from the proof or reconstructed by callers.
/// Any intervening resource-affecting mutation must discard the entire value.
pub struct VerifiedResourceUsage {
    page_names_by_type: ResourceUsageByTarget,
    form_names_by_type: ResourceUsageByTarget,
}

impl VerifiedResourceUsage {
    /// Consume the inventory from the raster scan only when the scanner
    /// completed every relevant scope. Otherwise the caller must rescan.
    pub(crate) fn take_from_layout(layout: &mut RasterLayoutStats, enabled: bool) -> Option<Self> {
        if !enabled || !layout.resource_inventory_complete {
            return None;
        }
        Some(Self {
            page_names_by_type: std::mem::take(&mut layout.page_resource_names_by_type),
            form_names_by_type: std::mem::take(&mut layout.form_resource_names_by_type),
        })
    }

    pub(crate) fn prune(
        &self,
        document: &mut EditDocument,
        generated_page_xobjects: &BTreeMap<ObjectHandle, BTreeSet<Vec<u8>>>,
    ) -> Result<ResourcePruneStats> {
        prune_resources_with_usage(
            document,
            &self.page_names_by_type,
            &self.form_names_by_type,
            generated_page_xobjects,
        )
    }
}

#[derive(Debug, Clone, Default)]
struct DetachedResourceUsage {
    names_by_resource_type: ResourceNamesByType,
    paints_text: bool,
}

fn scan(content: &[u8]) -> Option<DetachedResourceUsage> {
    let mut usage = DetachedResourceUsage::default();
    let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
        usage.paints_text |= matches!(&instruction.operator[..], b"Tj" | b"TJ" | b"'" | b"\"");
        let Some(resource_type) = resource_type_for_operator(&instruction.operator[..]) else {
            return Ok(());
        };
        let mut last_name = None;
        for operand in instruction.operands() {
            if let Some(name) = crate::content_stream::operand_name(operand) {
                last_name = Some(name);
            }
        }
        if let Some(name) = last_name {
            let name = name.to_vec();
            usage
                .names_by_resource_type
                .entry(resource_type.to_vec())
                .or_default()
                .insert(name);
        }
        Ok(())
    })
    .ok()?;
    (!incomplete).then_some(usage)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourcePruneStats {
    pub entries_removed: usize,
    pub fonts: usize,
    pub xobjects: usize,
    pub ext_gstates: usize,
    pub patterns: usize,
    pub properties: usize,
    pub shadings: usize,
}

impl ResourcePruneStats {
    const fn record_category(&mut self, category: &[u8], count: usize) {
        self.entries_removed = self.entries_removed.saturating_add(count);
        let slot = match category {
            b"Font" => &mut self.fonts,
            b"XObject" => &mut self.xobjects,
            b"ExtGState" => &mut self.ext_gstates,
            b"Pattern" => &mut self.patterns,
            b"Properties" => &mut self.properties,
            b"Shading" => &mut self.shadings,
            _ => return,
        };
        *slot = slot.saturating_add(count);
    }

    const fn merge(&mut self, other: Self) {
        self.entries_removed = self.entries_removed.saturating_add(other.entries_removed);
        self.fonts = self.fonts.saturating_add(other.fonts);
        self.xobjects = self.xobjects.saturating_add(other.xobjects);
        self.ext_gstates = self.ext_gstates.saturating_add(other.ext_gstates);
        self.patterns = self.patterns.saturating_add(other.patterns);
        self.properties = self.properties.saturating_add(other.properties);
        self.shadings = self.shadings.saturating_add(other.shadings);
    }
}

/// A scope's resource use is a finite closure over typed names, not merely
/// the names present in its root content. A Form, glyph program, soft mask,
/// or appearance without a local resource dictionary may use its caller's
/// bindings. Each newly discovered typed name is processed once.
struct BorrowedResourceUsage<'a> {
    document: &'a EditDocument,
    resources: &'a OwnedDictionary,
    names: ResourceNamesByType,
    pending: Vec<(Vec<u8>, Vec<u8>)>,
    paints_text: bool,
}

impl<'a> BorrowedResourceUsage<'a> {
    fn new(
        document: &'a EditDocument,
        resources: &'a OwnedDictionary,
        usage: DetachedResourceUsage,
    ) -> Self {
        let DetachedResourceUsage {
            names_by_resource_type: names,
            paints_text,
        } = usage;
        let pending = names
            .iter()
            .flat_map(|(category, names)| names.iter().map(|name| (category.clone(), name.clone())))
            .collect();
        Self {
            document,
            resources,
            names,
            pending,
            paints_text,
        }
    }

    fn extend(&mut self, usage: DetachedResourceUsage) {
        self.paints_text |= usage.paints_text;
        for (category, names) in usage.names_by_resource_type {
            let used = self.names.entry(category.clone()).or_default();
            for name in names {
                if used.insert(name.clone()) {
                    self.pending.push((category.clone(), name));
                }
            }
        }
    }

    fn has_local_resources(&self, value: &CurrentValue<'a>) -> Result<bool> {
        Ok(value
            .resolved_entry(self.document, b"Resources")?
            .is_some_and(|resources| resources.is_dictionary()))
    }

    fn stream(&mut self, stream: &CurrentValue<'a>) -> Result<bool> {
        if !stream.is_stream() {
            return Ok(false);
        }
        if self.has_local_resources(stream)? {
            return Ok(true);
        }
        let Some(content) = content_evidence(
            self.document
                .content_snapshot_with_mode(stream, ContentDecodeMode::VerifiedLosslessFilters),
        )?
        else {
            return Ok(false);
        };
        let Some(usage) = scan(&content) else {
            return Ok(false);
        };
        self.extend(usage);
        Ok(true)
    }

    fn font(&mut self, font: &CurrentValue<'a>) -> Result<bool> {
        let document = self.document;
        if !font.resolved_name_is(document, b"Subtype", b"Type3")? {
            return Ok(true);
        }
        if self.has_local_resources(font)? {
            return Ok(true);
        }
        let Some(charprocs) = font.resolved_entry(document, b"CharProcs")? else {
            return Ok(false);
        };
        let Some(entries) = charprocs.dictionary_entries() else {
            return Ok(false);
        };
        for (_, value) in entries {
            let Some(stream) = document.resolve_current_value(value)? else {
                return Ok(false);
            };
            if !self.stream(&stream)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn graphics_state(&mut self, state: &CurrentValue<'a>) -> Result<bool> {
        let document = self.document;
        if let Some(font) = state.resolved_entry(document, b"Font")?
            && !font.is_null()
        {
            let Some(value) = font.array_items().and_then(|mut items| items.next()) else {
                return Ok(false);
            };
            let Some(font) = document.resolve_current_value(value)? else {
                return Ok(false);
            };
            if !self.font(&font)? {
                return Ok(false);
            }
        }
        if let Some(mask) = state.resolved_entry(document, b"SMask")?
            && !mask.is_null()
            && !mask.is_name(b"None")
        {
            let Some(group) = mask.resolved_entry(document, b"G")? else {
                return Ok(false);
            };
            if !self.stream(&group)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn appearances(&mut self, page: ObjectHandle) -> Result<bool> {
        let document = self.document;
        let Some(page) = document.current_value(page)? else {
            return Ok(false);
        };
        let Some(annotations) = page.resolved_entry(document, b"Annots")? else {
            return Ok(true);
        };
        if annotations.is_null() {
            return Ok(true);
        }
        let Some(items) = annotations.array_items() else {
            return Ok(false);
        };
        for item in items {
            let Some(annotation) = document.resolve_current_value(item)? else {
                continue;
            };
            let Some(appearances) = annotation.resolved_entry(document, b"AP")? else {
                continue;
            };
            if appearances.is_null() {
                continue;
            }
            for mode in [b"N".as_slice(), b"R", b"D"] {
                let Some(value) = appearances.resolved_entry(document, mode)? else {
                    continue;
                };
                if value.is_stream() {
                    if !self.stream(&value)? {
                        return Ok(false);
                    }
                } else if let Some(entries) = value.dictionary_entries() {
                    for (_, value) in entries {
                        let Some(stream) = document.resolve_current_value(value)? else {
                            return Ok(false);
                        };
                        if !self.stream(&stream)? {
                            return Ok(false);
                        }
                    }
                } else if !value.is_null() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn finish(
        mut self,
        page: Option<ObjectHandle>,
        inherited_glyphs: &mut InheritedGlyphUsage,
    ) -> Result<Option<ResourceNamesByType>> {
        let document = self.document;
        let resources = self.resources;
        if let Some(page) = page
            && !self.appearances(page)?
        {
            return Ok(None);
        }
        let mut inherited_checked = page.is_some();
        loop {
            // A Form inherits text state even when its resources are local.
            // Any Type3 program selected by its caller can borrow this scope.
            if !inherited_checked && self.paints_text {
                inherited_checked = true;
                let Some(usage) = inherited_glyphs.get(document)? else {
                    return Ok(None);
                };
                self.extend(usage.clone());
            }
            let Some((category, name)) = self.pending.pop() else {
                break;
            };
            if !matches!(
                category.as_slice(),
                b"XObject" | b"Font" | b"ExtGState" | b"Pattern"
            ) {
                continue;
            }
            let Some(map) = resources.get(category.as_slice()) else {
                continue;
            };
            let Some(map) = document.resolve_current_value(CurrentValue::Owned(map))? else {
                return Ok(None);
            };
            if map.is_null() {
                continue;
            }
            if !map.is_dictionary() {
                return Ok(None);
            }
            let Some(value) = map.resolved_entry(document, &name)? else {
                continue;
            };
            let complete = match category.as_slice() {
                b"XObject" if value.resolved_name_is(document, b"Subtype", b"Form")? => {
                    self.stream(&value)?
                }
                b"Font" => self.font(&value)?,
                b"ExtGState" => self.graphics_state(&value)?,
                b"Pattern" if value.is_dictionary() => {
                    // Shading patterns can have their own graphics state,
                    // including a soft-mask Form that borrows this scope.
                    match value.resolved_entry(document, b"ExtGState")? {
                        Some(state) if !state.is_null() => self.graphics_state(&state)?,
                        _ => true,
                    }
                }
                _ => true,
            };
            if !complete {
                return Ok(None);
            }
        }
        Ok(Some(self.names))
    }
}

/// Compute the symbolic dependencies of Type3 programs that may inherit
/// their resources at paint time. A local Form may inherit an arbitrary font
/// selection from its callers, including a font not bound in its own map.
#[derive(Default)]
enum InheritedGlyphUsage {
    #[default]
    Uncomputed,
    Incomplete,
    Complete(DetachedResourceUsage),
}

impl InheritedGlyphUsage {
    fn get(&mut self, document: &EditDocument) -> Result<Option<&DetachedResourceUsage>> {
        if matches!(self, Self::Uncomputed) {
            *self = Self::collect(document)?.map_or(Self::Incomplete, Self::Complete);
        }
        Ok(match self {
            Self::Complete(usage) => Some(usage),
            Self::Uncomputed | Self::Incomplete => None,
        })
    }

    fn collect(document: &EditDocument) -> Result<Option<DetachedResourceUsage>> {
        let (pages, nodes) = crate::preservation::preservation_page_tree_targets(document)?;
        let scopes = crate::content_scopes::ContentScopes::collect(document, &pages, &nodes)?;
        let empty = OwnedDictionary::new();
        let mut usage =
            BorrowedResourceUsage::new(document, &empty, DetachedResourceUsage::default());
        for target in scopes.type3_fonts() {
            let Some(font) = target.current(document)? else {
                return Ok(None);
            };
            if !usage.font(&font)? {
                return Ok(None);
            }
        }
        Ok(Some(DetachedResourceUsage {
            names_by_resource_type: usage.names,
            paints_text: usage.paints_text,
        }))
    }
}

fn resource_entry_used(
    category: &[u8],
    name: &[u8],
    used_by_type: &ResourceNamesByType,
    extra_xobjects: Option<&BTreeSet<Vec<u8>>>,
) -> bool {
    used_by_type
        .get(category)
        .is_some_and(|names| names.contains(name))
        || (category == b"XObject" && extra_xobjects.is_some_and(|names| names.contains(name)))
}

fn pruned_resources(
    document: &EditDocument,
    mut resources: OwnedDictionary,
    used_by_type: &ResourceNamesByType,
    extra_xobjects: Option<&BTreeSet<Vec<u8>>>,
) -> Result<(OwnedDictionary, ResourcePruneStats)> {
    let mut stats = ResourcePruneStats::default();
    for category in [
        b"Font".as_slice(),
        b"XObject".as_slice(),
        b"ExtGState".as_slice(),
        b"Pattern".as_slice(),
        b"Properties".as_slice(),
        b"Shading".as_slice(),
    ] {
        let Some(value) = resources.get(category).cloned() else {
            continue;
        };
        let Some(mut dictionary) = resolved_dictionary(document, Some(&value))? else {
            continue;
        };
        let before = dictionary.len();
        dictionary
            .retain(|name, _| resource_entry_used(category, name, used_by_type, extra_xobjects));
        stats.record_category(category, before.saturating_sub(dictionary.len()));
        resources.insert(category.to_vec(), OwnedObject::Dictionary(dictionary));
    }
    Ok((resources, stats))
}

fn install_page_resources(
    document: &mut EditDocument,
    page: ObjectHandle,
    resources: OwnedDictionary,
) -> Result<()> {
    let object = document.edit_handle(page)?;
    if let Some(dictionary) = object.as_dictionary_mut() {
        dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
    }
    Ok(())
}

fn install_form_resources(
    document: &mut EditDocument,
    form: ObjectHandle,
    resources: OwnedDictionary,
) -> Result<()> {
    let object = document.edit_handle(form)?;
    if let Some(dictionary) = object.as_dictionary_mut() {
        dictionary.insert(b"Resources".to_vec(), OwnedObject::Dictionary(resources));
    }
    Ok(())
}

pub fn prune_xobject_candidates_for_content(
    document: &EditDocument,
    mut resources: OwnedDictionary,
    content: &[u8],
    candidates: &BTreeSet<Vec<u8>>,
    page: Option<ObjectHandle>,
) -> Result<(OwnedDictionary, usize)> {
    if candidates.is_empty() {
        return Ok((resources, 0));
    }
    let Some(usage) = scan(content) else {
        return Ok((resources, 0));
    };
    let Some(names_by_type) = BorrowedResourceUsage::new(document, &resources, usage)
        .finish(page, &mut InheritedGlyphUsage::default())?
    else {
        return Ok((resources, 0));
    };

    let Some(value) = resources.get(b"XObject".as_slice()).cloned() else {
        return Ok((resources, 0));
    };
    let Some(mut xobjects) = resolved_dictionary(document, Some(&value))? else {
        return Ok((resources, 0));
    };
    let before = xobjects.len();
    xobjects.retain(|name, _| {
        !candidates.contains(name) || resource_entry_used(b"XObject", name, &names_by_type, None)
    });
    let removed = before.saturating_sub(xobjects.len());
    if removed != 0 {
        resources.insert(b"XObject".to_vec(), OwnedObject::Dictionary(xobjects));
    }
    Ok((resources, removed))
}

fn prune_resources_with_usage(
    document: &mut EditDocument,
    page_names_by_type: &BTreeMap<ObjectHandle, ResourceNamesByType>,
    form_names_by_type: &BTreeMap<ObjectHandle, ResourceNamesByType>,
    generated_page_xobjects: &BTreeMap<ObjectHandle, BTreeSet<Vec<u8>>>,
) -> Result<ResourcePruneStats> {
    let mut stats = ResourcePruneStats::default();
    let mut inherited_glyphs = InheritedGlyphUsage::default();

    // Reuse the root operator inventory, but extend it through implicit
    // resource dependencies that the root scanner cannot observe.
    for (&form, names_by_type) in form_names_by_type {
        let Some(resources) = form_resources(document, form)? else {
            continue;
        };
        let Some(names_by_type) = BorrowedResourceUsage::new(
            document,
            &resources,
            DetachedResourceUsage {
                names_by_resource_type: names_by_type.clone(),
                // Cached operator inventories do not carry text-state information.
                paints_text: true,
            },
        )
        .finish(None, &mut inherited_glyphs)?
        else {
            continue;
        };
        let (resources, pruned) = pruned_resources(document, resources, &names_by_type, None)?;
        stats.merge(pruned);
        install_form_resources(document, form, resources)?;
    }

    for (&page, names_by_type) in page_names_by_type {
        let Some(resources) = page_resources(document, page)? else {
            continue;
        };
        let mut usage = DetachedResourceUsage {
            names_by_resource_type: names_by_type.clone(),
            paints_text: false,
        };
        if let Some(generated) = generated_page_xobjects.get(&page) {
            usage
                .names_by_resource_type
                .entry(b"XObject".to_vec())
                .or_default()
                .extend(generated.iter().cloned());
        }
        let Some(names_by_type) = BorrowedResourceUsage::new(document, &resources, usage)
            .finish(Some(page), &mut inherited_glyphs)?
        else {
            continue;
        };
        let (resources, pruned) = pruned_resources(
            document,
            resources,
            &names_by_type,
            generated_page_xobjects.get(&page),
        )?;
        stats.merge(pruned);
        install_page_resources(document, page, resources)?;
    }
    Ok(stats)
}

pub fn prune_resources(
    document: &mut EditDocument,
    pages: &[ObjectHandle],
) -> Result<ResourcePruneStats> {
    let mut stats = ResourcePruneStats::default();
    let mut inherited_glyphs = InheritedGlyphUsage::default();
    // Prune forms with local resource scopes first. Resource-less forms are
    // intentionally accounted against their caller's scope below.
    let mut forms = BTreeSet::new();
    for handle in document.reachable_streams_with_subtype(b"Form")? {
        if form_resources(document, handle)?.is_some() {
            forms.insert(handle);
        }
    }
    for form in forms {
        let Some(resources) = form_resources(document, form)? else {
            continue;
        };
        let Some(content) = verified_form_content(document, form)? else {
            continue;
        };
        let Some(usage) = scan(&content) else {
            continue;
        };
        let Some(names_by_type) = BorrowedResourceUsage::new(document, &resources, usage)
            .finish(None, &mut inherited_glyphs)?
        else {
            continue;
        };
        let (resources, pruned) = pruned_resources(document, resources, &names_by_type, None)?;
        stats.merge(pruned);
        install_form_resources(document, form, resources)?;
    }

    for &page in pages {
        let Some(resources) = page_resources(document, page)? else {
            continue;
        };
        let Some(content) = verified_page_content(document, page)? else {
            continue;
        };
        let Some(usage) = scan(&content) else {
            continue;
        };
        let Some(names_by_type) = BorrowedResourceUsage::new(document, &resources, usage)
            .finish(Some(page), &mut inherited_glyphs)?
        else {
            continue;
        };
        let (resources, pruned) = pruned_resources(document, resources, &names_by_type, None)?;
        stats.merge(pruned);
        install_page_resources(document, page, resources)?;
    }
    Ok(stats)
}

#[cfg(test)]
mod resource_retention_tests {
    use super::*;
    use crate::{ObjectId, test_support::ClassicPdfBuilder};

    fn borrowed_scope_fixture(corrupt_glyph: bool, shading: bool) -> Result<Vec<u8>> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        let paint = if shading {
            pdf.object(18, b"<< /Type /Pattern /PatternType 2 /ExtGState 8 0 R /Shading << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 1 1] /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>")?;
            b"BT /F3 12 Tf (A) Tj ET q /Pattern cs /P scn 0 0 10 10 re f Q /LocalForm Do".as_slice()
        } else {
            b"BT /F3 12 Tf (A) Tj ET q /GS gs 0 0 10 10 re f Q /LocalForm Do".as_slice()
        };
        let pattern = if shading {
            "/Pattern << /P 18 0 R >>"
        } else {
            ""
        };
        pdf.object(3, format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Annots [13 0 R] /Resources << /Font << /F3 5 0 R >> /ExtGState << /GS 8 0 R >> {pattern} /XObject << /GlyphImage 10 0 R /MaskImage 11 0 R /AnnotImage 12 0 R /LocalForm 15 0 R /Unused 16 0 R >> >> >>").as_bytes())?;
        pdf.stream(4, b"", paint)?;
        pdf.object(5, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FontMatrix [1 0 0 1 0 0] /FirstChar 65 /LastChar 65 /Widths [1] /Encoding << /Differences [65 /A] >> /CharProcs << /A 6 0 R >> >>")?;
        let glyph =
            crate::stream_codec::encode_flate(b"1 0 d0 /GlyphImage Do", crate::FlateLevel::SIZE)?;
        let glyph = if corrupt_glyph {
            &glyph[..glyph.len() - 4]
        } else {
            &glyph
        };
        pdf.stream(6, b"/Filter /FlateDecode", glyph)?;
        pdf.object(8, b"<< /Type /ExtGState /SMask << /S /Alpha /G 9 0 R >> >>")?;
        pdf.stream(
            9,
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >>",
            b"/MaskImage Do",
        )?;
        let image = b"/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8";
        for number in [10, 11, 12, 16, 17] {
            pdf.stream(number, image, &[127])?;
        }
        pdf.object(
            13,
            b"<< /Type /Annot /Subtype /Stamp /Rect [0 0 10 10] /AP << /N 14 0 R >> >>",
        )?;
        pdf.stream(
            14,
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1]",
            b"/AnnotImage Do",
        )?;
        // Font state can be inherited even by a Form with its own resources.
        pdf.stream(15, b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /XObject << /GlyphImage 17 0 R /Unused 16 0 R >> >>", b"BT (A) Tj ET")?;
        pdf.finish(1)
    }

    #[test]
    fn pruning_retains_implicit_resource_bindings_in_all_paths() -> Result<()> {
        for corrupt in [false, true] {
            for cached in [false, true] {
                let mut document =
                    EditDocument::from_bytes(borrowed_scope_fixture(corrupt, false)?)?;
                let pages = document.page_handles()?;
                let page = pages[0];
                let form = ObjectHandle::Existing(ObjectId::new(15, 0));
                if cached {
                    let content = verified_page_content(&document, page)?
                        .ok_or_else(|| crate::Error::Invalid("fixture page missing".into()))?;
                    let usage = scan(&content)
                        .ok_or_else(|| crate::Error::Invalid("fixture scan incomplete".into()))?;
                    let form_content = verified_form_content(&document, form)?
                        .ok_or_else(|| crate::Error::Invalid("fixture form missing".into()))?;
                    let form_usage = scan(&form_content).ok_or_else(|| {
                        crate::Error::Invalid("fixture form scan incomplete".into())
                    })?;
                    prune_resources_with_usage(
                        &mut document,
                        &BTreeMap::from([(page, usage.names_by_resource_type)]),
                        &BTreeMap::from([(form, form_usage.names_by_resource_type)]),
                        &BTreeMap::new(),
                    )?;
                } else {
                    prune_resources(&mut document, &pages)?;
                }
                let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
                let page = output.page_handles()?[0];
                let bindings = crate::content::page_xobject_bindings(&output, page)?.handles;
                for name in [
                    b"GlyphImage".as_slice(),
                    b"MaskImage",
                    b"AnnotImage",
                    b"LocalForm",
                ] {
                    assert!(
                        bindings.contains_key(name),
                        "implicit resource was pruned: {name:?}"
                    );
                }
                assert_eq!(bindings.contains_key(b"Unused".as_slice()), corrupt);
                let local = bindings[b"LocalForm".as_slice()];
                let resources = form_resources(&output, local)?
                    .ok_or_else(|| crate::Error::Invalid("local resources missing".into()))?;
                let names = crate::content::xobject_handles(&output, &resources)?;
                assert!(names.contains_key(b"GlyphImage".as_slice()));
                assert_eq!(names.contains_key(b"Unused".as_slice()), corrupt);
            }
            let document = EditDocument::from_bytes(borrowed_scope_fixture(corrupt, false)?)?;
            let page = document.page_handles()?[0];
            let resources = page_resources(&document, page)?
                .ok_or_else(|| crate::Error::Invalid("page resources missing".into()))?;
            let names = crate::content::xobject_handles(&document, &resources)?
                .into_keys()
                .collect();
            let content = verified_page_content(&document, page)?
                .ok_or_else(|| crate::Error::Invalid("page content missing".into()))?;
            let (resources, removed) = prune_xobject_candidates_for_content(
                &document,
                resources,
                &content,
                &names,
                Some(page),
            )?;
            assert_eq!(removed, usize::from(!corrupt));
            assert_eq!(
                crate::content::xobject_handles(&document, &resources)?.len(),
                if corrupt { 5 } else { 4 }
            );
        }
        Ok(())
    }

    #[test]
    fn pruning_preserves_streams_masquerading_as_resource_maps() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /XObject 5 0 R /ExtGState << /Unused 7 0 R >> >> >>")?;
        pdf.stream(4, b"", b"q Q")?;
        // A stream has dictionary properties, but is not a resource dictionary.
        pdf.stream(5, b"/Im 6 0 R", b"private opaque bytes")?;
        pdf.stream(
            6,
            b"/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8",
            &[127],
        )?;
        pdf.object(7, b"<< /Type /ExtGState /ca 1 >>")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;
        let stats = prune_resources(&mut document, &pages)?;
        assert_eq!(stats.ext_gstates, 1);
        assert_eq!(stats.xobjects, 0);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let resources = page_resources(&output, output.page_handles()?[0])?
            .ok_or_else(|| crate::Error::Invalid("resources missing".into()))?;
        let stream = resources
            .get(b"XObject".as_slice())
            .ok_or_else(|| crate::Error::Invalid("malformed map was removed".into()))?;
        let Some(OwnedObject::Stream { dictionary, data }) = output.resolve_owned_value(stream)?
        else {
            return Err(crate::Error::Invalid(
                "malformed map was converted into a dictionary".into(),
            ));
        };
        assert!(dictionary.contains_key(b"Im".as_slice()));
        assert_eq!(
            data.bytes(output.source())?.as_ref(),
            b"private opaque bytes"
        );
        assert!(
            !crate::content::page_xobject_bindings(&output, output.page_handles()?[0])?.complete
        );
        Ok(())
    }

    #[test]
    fn pruning_retains_mask_bindings_used_only_by_shading_patterns() -> Result<()> {
        let mut document = EditDocument::from_bytes(borrowed_scope_fixture(false, true)?)?;
        let pages = document.page_handles()?;
        let stats = prune_resources(&mut document, &pages)?;
        assert_eq!(stats.ext_gstates, 1);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let bindings =
            crate::content::page_xobject_bindings(&output, output.page_handles()?[0])?.handles;
        assert!(bindings.contains_key(b"MaskImage".as_slice()));
        assert!(!bindings.contains_key(b"Unused".as_slice()));
        Ok(())
    }

    #[test]
    fn typed_resource_usage_does_not_cross_namespaces() {
        let typed = ResourceNamesByType::from([
            (b"ExtGState".to_vec(), BTreeSet::from([b"Shared".to_vec()])),
            (b"Pattern".to_vec(), BTreeSet::from([b"P0".to_vec()])),
        ]);

        assert!(!resource_entry_used(b"Font", b"Shared", &typed, None));
        assert!(!resource_entry_used(b"XObject", b"Shared", &typed, None));
        assert!(resource_entry_used(b"ExtGState", b"Shared", &typed, None));
        assert!(!resource_entry_used(b"Pattern", b"Shared", &typed, None));
        assert!(resource_entry_used(b"Pattern", b"P0", &typed, None));
        assert!(!resource_entry_used(b"Shading", b"P0", &typed, None));
    }

    #[test]
    fn generated_page_xobjects_are_scoped_to_xobject_namespace() {
        let typed = ResourceNamesByType::new();
        let generated = BTreeSet::from([b"Generated".to_vec()]);

        assert!(resource_entry_used(
            b"XObject",
            b"Generated",
            &typed,
            Some(&generated)
        ));
        assert!(!resource_entry_used(
            b"Font",
            b"Generated",
            &typed,
            Some(&generated)
        ));
        assert!(!resource_entry_used(
            b"Pattern",
            b"Generated",
            &typed,
            Some(&generated)
        ));
    }
}

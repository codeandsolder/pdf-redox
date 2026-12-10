//! Static glyph-use proof across PDF content scopes.
//!
//! The selected font is graphics state, not a resource name. A Form or
//! `CharProc` can inherit that state and its caller's resource dictionary.
//! Model every possible font binding with a finite set of interned font
//! specifications. Resource-less streams use the union of reachable resource
//! dictionaries, and inherited entry state uses the complete font inventory.
//! This intentionally includes possible non-rendered uses: a retain-GID
//! transform must also preserve hidden content and alternate appearances.

use super::{is_cidfont_type0c_program, resolved_descriptor_program_ref};
use crate::{
    EditDocument, ObjectHandle, Result,
    content::decoded_content_value,
    content_stream::{operand_name, operand_number, operand_string, visit_instructions},
    direct_object::{
        DirectDictionaryView, DirectObjectTarget, DirectObjectVisitor, DirectPathStep,
        DirectWalkControl, walk_direct_output_objects,
    },
    source::{CurrentValue, NumericValue},
};
use hayro_syntax::object::{MaybeRef as HayroMaybeRef, Object as HayroObject};
use smallvec::SmallVec;
use std::{
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

pub(super) type IdentityGlyphUsage = HashMap<ObjectHandle, BTreeSet<u16>>;
type WinAnsiCodeUsage = HashMap<ObjectHandle, BTreeSet<u8>>;
pub(super) type FontGlyphUsage = (IdentityGlyphUsage, WinAnsiCodeUsage);

#[derive(Debug, Clone, Copy, Default)]
pub struct FontGlyphUsageHints {
    pub no_tiling_pattern_scopes: bool,
    pub no_type3_font_scopes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CidToGidMapping {
    Identity,
    Explicit(Vec<u16>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FontBinding {
    Identity {
        program: ObjectHandle,
        mapping: CidToGidMapping,
    },
    WinAnsi(ObjectHandle),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FontId(usize);

#[derive(Default)]
struct FontCatalog {
    fonts: Vec<Rc<FontBinding>>,
    ids: HashMap<Rc<FontBinding>, FontId>,
    by_reference: HashMap<ObjectHandle, Option<FontId>>,
    identity_unsafe: BTreeSet<ObjectHandle>,
    winansi_unsafe: BTreeSet<ObjectHandle>,
}

fn program_ref(
    document: &EditDocument,
    font: &CurrentValue<'_>,
    key: &[u8],
) -> Result<Option<ObjectHandle>> {
    let Some(descriptor) = font.dictionary_entry(b"FontDescriptor") else {
        return Ok(None);
    };
    resolved_descriptor_program_ref(document, descriptor, key)
}

fn cid_to_gid_mapping(
    document: &EditDocument,
    value: Option<CurrentValue<'_>>,
) -> Result<Option<CidToGidMapping>> {
    let Some(value) = value else {
        return Ok(Some(CidToGidMapping::Identity));
    };
    let Some(value) = document.resolve_current_value(value)? else {
        return Ok(None);
    };
    if value.is_name(b"Identity") {
        return Ok(Some(CidToGidMapping::Identity));
    }
    let Ok(decoded) = document.decoded_stream_value(&value) else {
        return Ok(None);
    };
    let (pairs, remainder) = decoded.as_chunks::<2>();
    if !remainder.is_empty() || pairs.len() > usize::from(u16::MAX) + 1 {
        return Ok(None);
    }
    Ok(Some(CidToGidMapping::Explicit(
        pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect(),
    )))
}

impl FontCatalog {
    fn intern(&mut self, font: FontBinding) -> FontId {
        if let Some(&id) = self.ids.get(&font) {
            return id;
        }
        let id = FontId(self.fonts.len());
        let font = Rc::new(font);
        self.fonts.push(Rc::clone(&font));
        self.ids.insert(font, id);
        id
    }

    fn classify_cid(
        &mut self,
        document: &EditDocument,
        font: &CurrentValue<'_>,
        identity_encoding: bool,
    ) -> Result<Option<FontBinding>> {
        let subtype = font.resolved_entry(document, b"Subtype")?;
        let (key, type2) = match subtype.as_ref().and_then(CurrentValue::name) {
            Some(b"CIDFontType2") => (b"FontFile2".as_slice(), true),
            Some(b"CIDFontType0") => (b"FontFile3".as_slice(), false),
            _ => return Ok(None),
        };
        let Some(program) = program_ref(document, font, key)? else {
            return Ok(None);
        };
        let mapping = if !identity_encoding {
            None
        } else if type2 {
            cid_to_gid_mapping(document, font.dictionary_entry(b"CIDToGIDMap"))?
        } else if is_cidfont_type0c_program(document, program)? {
            Some(CidToGidMapping::Identity)
        } else {
            None
        };
        if let Some(mapping) = mapping {
            Ok(Some(FontBinding::Identity { program, mapping }))
        } else {
            self.identity_unsafe.insert(program);
            Ok(None)
        }
    }

    fn classify_font(
        &mut self,
        document: &EditDocument,
        font: &CurrentValue<'_>,
    ) -> Result<Option<FontBinding>> {
        let subtype = font.resolved_entry(document, b"Subtype")?;
        match subtype.as_ref().and_then(CurrentValue::name) {
            Some(b"TrueType") => {
                let Some(program) = program_ref(document, font, b"FontFile2")? else {
                    return Ok(None);
                };
                self.identity_unsafe.insert(program);
                if font.resolved_name_is(document, b"Encoding", b"WinAnsiEncoding")? {
                    Ok(Some(FontBinding::WinAnsi(program)))
                } else {
                    self.winansi_unsafe.insert(program);
                    Ok(None)
                }
            }
            Some(b"Type0") => {
                let encoding = font.resolved_entry(document, b"Encoding")?;
                let identity = matches!(
                    encoding.as_ref().and_then(CurrentValue::name),
                    Some(b"Identity-H" | b"Identity-V")
                );
                let Some(descendants) = font.resolved_entry(document, b"DescendantFonts")? else {
                    return Ok(None);
                };
                let Some(mut items) = descendants.array_items() else {
                    return Ok(None);
                };
                let Some(first) = items.next() else {
                    return Ok(None);
                };
                if let Some(second) = items.next() {
                    // A malformed multi-descendant font has no single proven
                    // mapping. Protect every embedded program it could use.
                    for item in std::iter::once(first)
                        .chain(std::iter::once(second))
                        .chain(items)
                    {
                        if let Some(cid) = document.resolve_current_value(item)? {
                            self.classify_cid(document, &cid, false)?;
                        }
                    }
                    return Ok(None);
                }
                let Some(cid) = document.resolve_current_value(first)? else {
                    return Ok(None);
                };
                self.classify_cid(document, &cid, identity)
            }
            _ => Ok(None),
        }
    }

    fn register(
        &mut self,
        document: &EditDocument,
        value: CurrentValue<'_>,
    ) -> Result<Option<FontId>> {
        let reference = value.reference();
        if let Some(id) = reference.and_then(|reference| self.by_reference.get(&reference)) {
            return Ok(*id);
        }
        let Some(font) = document.resolve_current_value(value)? else {
            return Ok(None);
        };
        let id = self
            .classify_font(document, &font)?
            .map(|font| self.intern(font));
        if let Some(reference) = reference {
            self.by_reference.insert(reference, id);
        }
        Ok(id)
    }

    fn register_target(
        &mut self,
        document: &EditDocument,
        target: &DirectObjectTarget,
    ) -> Result<()> {
        if target.path.is_empty() && self.by_reference.contains_key(&target.root) {
            return Ok(());
        }
        if let Some(font) = target.current(document)? {
            let id = self.register(document, font)?;
            if target.path.is_empty() {
                self.by_reference.insert(target.root, id);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FontSelection {
    Known(SmallVec<[FontId; 4]>),
    All,
}

impl Default for FontSelection {
    fn default() -> Self {
        Self::Known(SmallVec::new())
    }
}

impl FontSelection {
    fn one(font: Option<FontId>) -> Self {
        Self::Known(font.into_iter().collect())
    }

    fn union(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) => {}
            (_, Self::All) => *self = Self::All,
            (Self::Known(current), Self::Known(other)) => {
                for &font in other {
                    if !current.contains(&font) {
                        current.push(font);
                    }
                }
            }
        }
    }

    fn for_each(&self, catalog: &FontCatalog, mut visit: impl FnMut(&FontBinding)) {
        match self {
            Self::All => catalog.fonts.iter().for_each(|font| visit(font)),
            Self::Known(fonts) => fonts.iter().for_each(|id| visit(&catalog.fonts[id.0])),
        }
    }
}

#[derive(Debug, Clone)]
struct FontEffect {
    selection: FontSelection,
    keep: bool,
}

impl FontEffect {
    fn apply(&self, current: &mut FontSelection) {
        if self.keep {
            current.union(&self.selection);
        } else {
            current.clone_from(&self.selection);
        }
    }
}

#[derive(Default)]
struct GlyphUsageScope {
    fonts: HashMap<Vec<u8>, FontSelection>,
    ext_gstates: HashMap<Vec<u8>, FontEffect>,
}

impl GlyphUsageScope {
    fn from_resources(
        document: &EditDocument,
        resources: &CurrentValue<'_>,
        catalog: &mut FontCatalog,
    ) -> Result<Self> {
        let mut scope = Self::default();
        if let Some(fonts) = resources.resolved_entry(document, b"Font")?
            && let Some(entries) = fonts.dictionary_entries()
        {
            for (name, value) in entries {
                let id = catalog.register(document, value)?;
                scope
                    .fonts
                    .insert(name.as_ref().to_vec(), FontSelection::one(id));
            }
        }
        if let Some(states) = resources.resolved_entry(document, b"ExtGState")?
            && let Some(entries) = states.dictionary_entries()
        {
            for (name, value) in entries {
                let effect = Self::ext_gstate_effect(document, value, catalog)?;
                scope.ext_gstates.insert(name.as_ref().to_vec(), effect);
            }
        }
        Ok(scope)
    }

    fn ext_gstate_effect(
        document: &EditDocument,
        value: CurrentValue<'_>,
        catalog: &mut FontCatalog,
    ) -> Result<FontEffect> {
        let unknown = || FontEffect {
            selection: FontSelection::All,
            keep: false,
        };
        let Some(state) = document.resolve_current_value(value)? else {
            return Ok(unknown());
        };
        if !state.is_dictionary() {
            return Ok(unknown());
        }
        let Some(raw_font) = state.dictionary_entry(b"Font") else {
            return Ok(FontEffect {
                selection: FontSelection::default(),
                keep: true,
            });
        };
        let Some(font) = document.resolve_current_value(raw_font)? else {
            return Ok(unknown());
        };
        let Some(mut items) = font.array_items() else {
            return Ok(unknown());
        };
        let (Some(font), Some(size)) = (items.next(), items.next()) else {
            return Ok(unknown());
        };
        if document
            .resolve_current_value(size)?
            .and_then(|value| value.number())
            .is_none()
        {
            return Ok(unknown());
        }
        let Some(resolved) = document.resolve_current_value(font)? else {
            return Ok(unknown());
        };
        if !resolved.is_dictionary() {
            return Ok(unknown());
        }
        let selection = FontSelection::one(catalog.register(document, resolved)?);
        Ok(FontEffect {
            selection,
            keep: false,
        })
    }

    fn merge_possible_scope(&mut self, scope: &Self) {
        for (name, selection) in &scope.fonts {
            self.fonts.entry(name.clone()).or_default().union(selection);
        }
        for (name, effect) in &scope.ext_gstates {
            let combined = self
                .ext_gstates
                .entry(name.clone())
                .or_insert_with(|| FontEffect {
                    selection: FontSelection::default(),
                    keep: true,
                });
            // An inherited context may lack this named ExtGState altogether.
            // That is a no-op, so preserve the possible incoming selection.
            combined.selection.union(&effect.selection);
        }
    }
}

#[derive(Default)]
struct ResourceInventory {
    resources: BTreeSet<DirectObjectTarget>,
    fonts: BTreeSet<DirectObjectTarget>,
    type3_fonts: Vec<DirectObjectTarget>,
    auxiliary_forms: BTreeSet<DirectObjectTarget>,
}

impl ResourceInventory {
    fn collect_appearance_forms(
        &mut self,
        document: &EditDocument,
        target: DirectObjectTarget,
    ) -> Result<()> {
        let Some((target, appearances)) = resolve_target(document, target)? else {
            return Ok(());
        };
        // Include all appearance states and modes, not just the currently
        // selected normal appearance. The output retains the other modes.
        for mode in [b"N".as_slice(), b"R", b"D"] {
            let Some(raw) = appearances.dictionary_entry(mode) else {
                continue;
            };
            let target = dictionary_child_target(&target, mode, &raw);
            let Some((target, value)) = resolve_target(document, target)? else {
                continue;
            };
            if value.is_stream() {
                self.auxiliary_forms.insert(target);
            } else if let Some(states) = value.dictionary_entries() {
                for (name, raw) in states {
                    let child = dictionary_child_target(&target, name.as_ref(), &raw);
                    if let Some((child, stream)) = resolve_target(document, child)?
                        && stream.is_stream()
                    {
                        self.auxiliary_forms.insert(child);
                    }
                }
            }
        }
        Ok(())
    }

    fn collect_auxiliary_forms(
        &mut self,
        document: &EditDocument,
        root: ObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<()> {
        // Hayro invokes FormXObject directly for annotation appearances and
        // soft-mask groups, even if a producer omitted /Subtype /Form.
        if let Some(target) =
            DirectObjectTarget::from_dictionary_property(root, path, dictionary, b"AP")
        {
            self.collect_appearance_forms(document, target)?;
        }
        let soft_mask = dictionary.resolved_name_is(document, b"S", b"Alpha")?
            || dictionary.resolved_name_is(document, b"S", b"Luminosity")?;
        if soft_mask && let Some(raw) = dictionary.raw_value(b"G") {
            let parent = DirectObjectTarget {
                root,
                path: path.to_vec(),
            };
            let target = dictionary_child_target(&parent, b"G", &raw);
            if let Some((target, stream)) = resolve_target(document, target)?
                && stream.is_stream()
            {
                self.auxiliary_forms.insert(target);
            }
        }
        Ok(())
    }
}

impl DirectObjectVisitor for ResourceInventory {
    fn visit_dictionary(
        &mut self,
        document: &EditDocument,
        root: ObjectHandle,
        path: &[DirectPathStep],
        dictionary: DirectDictionaryView<'_, '_>,
    ) -> Result<DirectWalkControl> {
        for key in [b"Resources".as_slice(), b"DR"] {
            if let Some(target) =
                DirectObjectTarget::from_dictionary_property(root, path, dictionary, key)
            {
                self.resources.insert(target);
            }
        }
        if dictionary.resolved_name_is(document, b"Subtype", b"Type0")?
            || dictionary.resolved_name_is(document, b"Subtype", b"TrueType")?
        {
            self.fonts.insert(DirectObjectTarget {
                root,
                path: path.to_vec(),
            });
        } else if dictionary.resolved_name_is(document, b"Subtype", b"Type3")? {
            self.type3_fonts.push(DirectObjectTarget {
                root,
                path: path.to_vec(),
            });
        }
        self.collect_auxiliary_forms(document, root, path, dictionary)?;
        Ok(DirectWalkControl::Descend)
    }

    fn visit_source_stream_length(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct FontUsageAccumulator {
    identity_used: IdentityGlyphUsage,
    identity_unsafe: BTreeSet<ObjectHandle>,
    winansi_used: WinAnsiCodeUsage,
    winansi_unsafe: BTreeSet<ObjectHandle>,
}

impl FontUsageAccumulator {
    fn mark_unsafe(&mut self, font: &FontBinding) {
        match font {
            FontBinding::Identity { program, .. } => {
                self.identity_unsafe.insert(*program);
            }
            FontBinding::WinAnsi(program) => {
                self.winansi_unsafe.insert(*program);
            }
        }
    }

    fn record_string(&mut self, font: &FontBinding, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        match font {
            FontBinding::Identity { program, mapping } => {
                let (pairs, remainder) = bytes.as_chunks::<2>();
                if !remainder.is_empty() {
                    self.identity_unsafe.insert(*program);
                    return;
                }
                let used = self.identity_used.entry(*program).or_default();
                for pair in pairs {
                    let cid = u16::from_be_bytes(*pair);
                    let gid = match mapping {
                        CidToGidMapping::Identity => cid,
                        CidToGidMapping::Explicit(mapping) => {
                            let Some(&gid) = mapping.get(usize::from(cid)) else {
                                self.identity_unsafe.insert(*program);
                                return;
                            };
                            gid
                        }
                    };
                    used.insert(gid);
                }
            }
            FontBinding::WinAnsi(program) => {
                if bytes.iter().any(|byte| !(0x20..=0x7e).contains(byte)) {
                    self.winansi_unsafe.insert(*program);
                } else {
                    self.winansi_used
                        .entry(*program)
                        .or_default()
                        .extend(bytes.iter().copied());
                }
            }
        }
    }

    fn finish(mut self, catalog: FontCatalog) -> FontGlyphUsage {
        self.identity_unsafe.extend(catalog.identity_unsafe);
        self.winansi_unsafe.extend(catalog.winansi_unsafe);
        self.identity_used
            .retain(|program, _| !self.identity_unsafe.contains(program));
        self.winansi_used
            .retain(|program, _| !self.winansi_unsafe.contains(program));
        (self.identity_used, self.winansi_used)
    }
}

struct GlyphUsageScanner<'a> {
    catalog: &'a FontCatalog,
    scope: &'a GlyphUsageScope,
    selection: FontSelection,
    stack: Vec<FontSelection>,
    usage: &'a mut FontUsageAccumulator,
}

impl GlyphUsageScanner<'_> {
    fn record(&mut self, bytes: &[u8]) {
        self.selection
            .for_each(self.catalog, |font| self.usage.record_string(font, bytes));
    }

    fn poison(&mut self) {
        self.selection
            .for_each(self.catalog, |font| self.usage.mark_unsafe(font));
    }

    fn raw_variants(
        &mut self,
        content: &[u8],
        instruction: &hayro_syntax::content::Instruction<'_, '_>,
        index: usize,
    ) {
        let Some(raw) = instruction
            .operand_spans()
            .nth(index)
            .and_then(|span| content.get(span))
        else {
            self.poison();
            return;
        };
        if !raw_operand_contains_unescaped_literal_cr(raw) {
            return;
        }
        let Some(strings) = decode_raw_literal_strings_preserving_cr(raw) else {
            self.poison();
            return;
        };
        if strings.is_empty() {
            self.poison();
            return;
        }
        for bytes in strings {
            self.record(&bytes);
        }
    }

    fn instruction(
        &mut self,
        content: &[u8],
        instruction: &hayro_syntax::content::Instruction<'_, '_>,
    ) {
        let mut operands = instruction.operands();
        match &instruction.operator[..] {
            b"q" => self.stack.push(self.selection.clone()),
            b"Q" => self.selection = self.stack.pop().unwrap_or(FontSelection::All),
            b"Tf" => {
                let name = operands.next().and_then(operand_name);
                if let Some(name) = name
                    && operands.next().and_then(operand_number).is_some()
                {
                    self.selection = self.scope.fonts.get(name).cloned().unwrap_or_default();
                } else {
                    self.selection = FontSelection::All;
                }
            }
            b"gs" => {
                if let Some(name) = operands.next().and_then(operand_name) {
                    if let Some(effect) = self.scope.ext_gstates.get(name) {
                        effect.apply(&mut self.selection);
                    }
                } else {
                    self.selection = FontSelection::All;
                }
            }
            b"Tj" | b"'" => {
                self.raw_variants(content, instruction, 0);
                if let Some(bytes) = operands.next().and_then(operand_string) {
                    self.record(bytes);
                } else {
                    self.poison();
                }
            }
            b"\"" => {
                self.raw_variants(content, instruction, 2);
                if let Some(bytes) = operands.nth(2).and_then(operand_string) {
                    self.record(bytes);
                } else {
                    self.poison();
                }
            }
            b"TJ" => {
                self.raw_variants(content, instruction, 0);
                if let Some(HayroObject::Array(array)) = operands.next() {
                    for item in array.raw_iter() {
                        match item {
                            HayroMaybeRef::NotRef(HayroObject::String(value)) => {
                                self.record(value.as_bytes());
                            }
                            HayroMaybeRef::NotRef(HayroObject::Number(_)) => {}
                            _ => self.poison(),
                        }
                    }
                } else {
                    self.poison();
                }
            }
            _ => {}
        }
    }
}

enum GlyphContent {
    Page(DirectObjectTarget),
    Stream(DirectObjectTarget),
}

struct PlannedScan {
    content: GlyphContent,
    scope: Option<Rc<GlyphUsageScope>>,
    inherited_state: bool,
}

impl PlannedScan {
    fn scan(
        &self,
        document: &EditDocument,
        catalog: &FontCatalog,
        inherited: &GlyphUsageScope,
        usage: &mut FontUsageAccumulator,
    ) -> Result<bool> {
        let content = match &self.content {
            GlyphContent::Page(page) => {
                let Some(value) = page.current(document)? else {
                    return Ok(true);
                };
                let Some(contents) = value.dictionary_entry(b"Contents") else {
                    return Ok(false);
                };
                decoded_content_value(document, contents)?
            }
            GlyphContent::Stream(target) => {
                let Some(value) = target.current(document)? else {
                    return Ok(true);
                };
                let Some(stream) = document.resolve_current_value(value)? else {
                    return Ok(true);
                };
                let Ok(content) = document.content_snapshot(&stream) else {
                    return Ok(true);
                };
                content
            }
        };
        let mut scanner = GlyphUsageScanner {
            catalog,
            scope: self.scope.as_deref().unwrap_or(inherited),
            selection: if self.inherited_state {
                FontSelection::All
            } else {
                FontSelection::default()
            },
            stack: Vec::new(),
            usage,
        };
        visit_instructions(&content, |instruction| {
            scanner.instruction(&content, instruction);
            Ok(())
        })
    }
}

fn local_scope(
    document: &EditDocument,
    value: &CurrentValue<'_>,
    catalog: &mut FontCatalog,
) -> Result<Option<Rc<GlyphUsageScope>>> {
    value
        .resolved_entry(document, b"Resources")?
        .filter(CurrentValue::is_dictionary)
        .map(|resources| {
            GlyphUsageScope::from_resources(document, &resources, catalog).map(Rc::new)
        })
        .transpose()
}

fn resolve_target(
    document: &EditDocument,
    mut target: DirectObjectTarget,
) -> Result<Option<(DirectObjectTarget, CurrentValue<'_>)>> {
    let Some(mut value) = target.current(document)? else {
        return Ok(None);
    };
    let mut seen = BTreeSet::new();
    while let Some(root) = value.reference() {
        if !seen.insert(root) {
            return Ok(None);
        }
        target.root = root;
        target.path.clear();
        let Some(next) = document.current_value(root)? else {
            return Ok(None);
        };
        value = next;
    }
    Ok(Some((target, value)))
}

fn dictionary_child_target(
    parent: &DirectObjectTarget,
    name: &[u8],
    value: &CurrentValue<'_>,
) -> DirectObjectTarget {
    value.reference().map_or_else(
        || {
            let mut target = parent.clone();
            target.path.push(DirectPathStep::DictKey(name.to_vec()));
            target
        },
        |root| DirectObjectTarget {
            root,
            path: Vec::new(),
        },
    )
}

fn plan_charprocs(
    document: &EditDocument,
    target: &DirectObjectTarget,
    catalog: &mut FontCatalog,
    plan: &mut Vec<PlannedScan>,
) -> Result<bool> {
    let Some(font) = target.current(document)? else {
        return Ok(false);
    };
    let font_scope = local_scope(document, &font, catalog)?;
    let Some(raw_charprocs) = font.dictionary_entry(b"CharProcs") else {
        return Ok(false);
    };
    let map_target = dictionary_child_target(target, b"CharProcs", &raw_charprocs);
    let Some((map_target, map)) = resolve_target(document, map_target)? else {
        return Ok(false);
    };
    let Some(entries) = map.dictionary_entries() else {
        return Ok(false);
    };
    for (name, raw_stream) in entries {
        let stream_target = dictionary_child_target(&map_target, name.as_ref(), &raw_stream);
        let Some(stream) = document.resolve_current_value(raw_stream)? else {
            return Ok(false);
        };
        if !stream.is_stream() {
            return Ok(false);
        }
        let scope = local_scope(document, &stream, catalog)?.or_else(|| font_scope.clone());
        plan.push(PlannedScan {
            content: GlyphContent::Stream(stream_target),
            scope,
            inherited_state: true,
        });
    }
    Ok(true)
}

fn plan_scans(
    document: &EditDocument,
    hints: FontGlyphUsageHints,
    inventory: &ResourceInventory,
    catalog: &mut FontCatalog,
) -> Result<Option<Vec<PlannedScan>>> {
    let mut scans = Vec::new();
    let (pages, _) = crate::preservation::preservation_page_tree_targets(document)?;
    for page in pages {
        let Some(value) = page.current(document)? else {
            return Ok(None);
        };
        let scope = document
            .inherited_page_resources_from_view(value)?
            .map(|resources| GlyphUsageScope::from_resources(document, &resources, catalog))
            .transpose()?
            .unwrap_or_default();
        scans.push(PlannedScan {
            content: GlyphContent::Page(page),
            scope: Some(Rc::new(scope)),
            inherited_state: false,
        });
    }
    let mut auxiliary_forms = inventory.auxiliary_forms.clone();
    for handle in document.reachable_streams()? {
        let Some(stream) = document.current_value(handle)? else {
            continue;
        };
        let target = DirectObjectTarget {
            root: handle,
            path: Vec::new(),
        };
        let form = auxiliary_forms.remove(&target)
            || stream.resolved_name_is(document, b"Subtype", b"Form")?;
        let pattern = !hints.no_tiling_pattern_scopes
            && matches!(
                stream
                    .resolved_entry(document, b"PatternType")?
                    .and_then(|value| value.number()),
                Some(NumericValue::Integer(1))
            );
        if !form && !pattern {
            continue;
        }
        let mut scope = local_scope(document, &stream, catalog)?;
        if pattern && !form && scope.is_none() {
            // Pattern streams start fresh with their own resources (empty
            // when absent), unlike Forms.
            scope = Some(Rc::new(GlyphUsageScope::default()));
        }
        scans.push(PlannedScan {
            content: GlyphContent::Stream(target),
            scope,
            inherited_state: form,
        });
    }
    for target in auxiliary_forms {
        let Some(stream) = target.current(document)? else {
            return Ok(None);
        };
        let scope = local_scope(document, &stream, catalog)?;
        scans.push(PlannedScan {
            content: GlyphContent::Stream(target),
            scope,
            inherited_state: true,
        });
    }
    if !hints.no_type3_font_scopes {
        for target in &inventory.type3_fonts {
            if !plan_charprocs(document, target, catalog, &mut scans)? {
                return Ok(None);
            }
        }
    }
    Ok(Some(scans))
}

pub(super) fn font_glyph_usage_with_hints(
    document: &EditDocument,
    hints: FontGlyphUsageHints,
) -> Result<FontGlyphUsage> {
    let mut inventory = ResourceInventory::default();
    walk_direct_output_objects(document, &mut inventory)?;
    let mut catalog = FontCatalog::default();
    for target in &inventory.fonts {
        catalog.register_target(document, target)?;
    }
    let mut inherited = GlyphUsageScope::default();
    for target in &inventory.resources {
        let Some(value) = target.current(document)? else {
            continue;
        };
        let Some(resources) = document.resolve_current_value(value)? else {
            continue;
        };
        if resources.is_dictionary() {
            inherited.merge_possible_scope(&GlyphUsageScope::from_resources(
                document,
                &resources,
                &mut catalog,
            )?);
        }
    }
    let Some(scans) = plan_scans(document, hints, &inventory, &mut catalog)? else {
        return Ok(FontGlyphUsage::default());
    };
    if catalog.fonts.is_empty() {
        return Ok(FontGlyphUsage::default());
    }
    let mut usage = FontUsageAccumulator::default();
    for scan in scans {
        if scan.scan(document, &catalog, &inherited, &mut usage)? {
            return Ok(FontGlyphUsage::default());
        }
    }
    Ok(usage.finish(catalog))
}

const fn raw_operand_contains_unescaped_literal_cr(raw: &[u8]) -> bool {
    let mut index = 0_usize;
    let mut literal_depth = 0_usize;
    let mut in_comment = false;
    while index < raw.len() {
        let byte = raw[index];
        if literal_depth == 0 {
            if in_comment {
                if matches!(byte, b'\r' | b'\n') {
                    in_comment = false;
                }
                index += 1;
                continue;
            }
            match byte {
                b'%' => in_comment = true,
                b'(' => literal_depth = 1,
                _ => {}
            }
            index += 1;
            continue;
        }

        match byte {
            b'\\' => {
                index += 1;
                if index >= raw.len() {
                    break;
                }
                if raw[index] == b'\r' {
                    index += 1;
                    if index < raw.len() && raw[index] == b'\n' {
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            b'(' => {
                literal_depth += 1;
                index += 1;
            }
            b')' => {
                literal_depth -= 1;
                index += 1;
            }
            b'\r' => return true,
            _ => index += 1,
        }
    }
    false
}

fn decode_raw_literal_string_preserving_cr(raw: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    if raw.get(start) != Some(&b'(') {
        return None;
    }
    let mut output = Vec::new();
    let mut depth = 1_usize;
    let mut index = start + 1;
    while index < raw.len() {
        match raw[index] {
            b'\\' => {
                index += 1;
                let escaped = *raw.get(index)?;
                match escaped {
                    b'n' => output.push(b'\n'),
                    b'r' => output.push(b'\r'),
                    b't' => output.push(b'\t'),
                    b'b' => output.push(0x08),
                    b'f' => output.push(0x0c),
                    b'\r' => {
                        index += 1;
                        if raw.get(index) == Some(&b'\n') {
                            index += 1;
                        }
                        continue;
                    }
                    b'\n' => {
                        index += 1;
                        continue;
                    }
                    b'0'..=b'7' => {
                        let mut value = u16::from(escaped - b'0');
                        let mut digits = 1_u8;
                        while digits < 3 {
                            let Some(next) = raw.get(index + 1).copied() else {
                                break;
                            };
                            if !(b'0'..=b'7').contains(&next) {
                                break;
                            }
                            index += 1;
                            value = value * 8 + u16::from(next - b'0');
                            digits += 1;
                        }
                        output.push(u8::try_from(value).ok()?);
                    }
                    other => output.push(other),
                }
                index += 1;
            }
            b'(' => {
                depth += 1;
                output.push(b'(');
                index += 1;
            }
            b')' => {
                depth -= 1;
                index += 1;
                if depth == 0 {
                    return Some((output, index));
                }
                output.push(b')');
            }
            b'\r' => {
                // A raw CR is the producer ambiguity we are preserving. CRLF is
                // a different-width ambiguity; fail closed instead of guessing
                // how a renderer pairs the following byte in an Identity code.
                if raw.get(index + 1) == Some(&b'\n') {
                    return None;
                }
                output.push(b'\r');
                index += 1;
            }
            other => {
                output.push(other);
                index += 1;
            }
        }
    }
    None
}

fn decode_raw_literal_strings_preserving_cr(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut strings = Vec::new();
    let mut index = 0_usize;
    let mut in_comment = false;
    while index < raw.len() {
        let byte = raw[index];
        if in_comment {
            if matches!(byte, b'\r' | b'\n') {
                in_comment = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'%' => {
                in_comment = true;
                index += 1;
            }
            b'(' => {
                let (decoded, next) = decode_raw_literal_string_preserving_cr(raw, index)?;
                strings.push(decoded);
                index = next;
            }
            _ => index += 1,
        }
    }
    Some(strings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectId;

    fn program(id: u32) -> ObjectHandle {
        ObjectHandle::Existing(ObjectId::new(id, 0))
    }

    fn scan(content: &[u8], inherited_state: bool, mixed_scope: bool) -> Result<FontGlyphUsage> {
        let mut catalog = FontCatalog::default();
        let first = catalog.intern(FontBinding::Identity {
            program: program(20),
            mapping: CidToGidMapping::Identity,
        });
        let second = catalog.intern(FontBinding::Identity {
            program: program(21),
            mapping: CidToGidMapping::Identity,
        });
        let ansi = catalog.intern(FontBinding::WinAnsi(program(22)));
        let mut scope = GlyphUsageScope::default();
        scope
            .fonts
            .insert(b"F1".to_vec(), FontSelection::one(Some(first)));
        scope
            .fonts
            .insert(b"F2".to_vec(), FontSelection::one(Some(second)));
        scope
            .fonts
            .insert(b"FA".to_vec(), FontSelection::one(Some(ansi)));
        scope.ext_gstates.insert(
            b"GS1".to_vec(),
            FontEffect {
                selection: FontSelection::one(Some(second)),
                keep: mixed_scope,
            },
        );
        let mut usage = FontUsageAccumulator::default();
        let mut scanner = GlyphUsageScanner {
            catalog: &catalog,
            scope: &scope,
            selection: if inherited_state {
                FontSelection::All
            } else {
                FontSelection::default()
            },
            stack: Vec::new(),
            usage: &mut usage,
        };
        assert!(!visit_instructions(content, |instruction| {
            scanner.instruction(content, instruction);
            Ok(())
        })?);
        Ok(usage.finish(catalog))
    }

    #[test]
    fn font_state_restoration_and_ext_gstate_selection() -> Result<()> {
        let (identity, ansi) = scan(b"/F1 10 Tf <0001> Tj q /GS1 gs <0002> Tj Q <0003> Tj /Missing gs <0004> Tj /FA 10 Tf (A) Tj q /F2 10 Tf <0005> Tj Q (C) Tj", false, false)?;
        assert_eq!(identity.get(&program(20)), Some(&BTreeSet::from([1, 3, 4])));
        assert_eq!(identity.get(&program(21)), Some(&BTreeSet::from([2, 5])));
        assert_eq!(ansi.get(&program(22)), Some(&BTreeSet::from(*b"AC")));
        Ok(())
    }

    #[test]
    fn inherited_font_selection_and_ambiguous_ext_gstate_keep_all_possible_glyphs() -> Result<()> {
        let (identity, _) = scan(b"<0001> Tj /F1 10 Tf /GS1 gs <0002> Tj", true, true)?;
        assert_eq!(identity.get(&program(20)), Some(&BTreeSet::from([1, 2])));
        assert_eq!(identity.get(&program(21)), Some(&BTreeSet::from([1, 2])));
        Ok(())
    }

    #[test]
    fn raw_literal_cr_decoder_preserves_raw_bytes_and_pdf_escapes() {
        let raw = b"[(A\\(B\\)) 10 (\x02\r) (\\101\\n)]";
        assert!(raw_operand_contains_unescaped_literal_cr(raw));
        assert_eq!(
            decode_raw_literal_strings_preserving_cr(raw),
            Some(vec![b"A(B)".to_vec(), b"\x02\r".to_vec(), b"A\n".to_vec()])
        );
        assert!(!raw_operand_contains_unescaped_literal_cr(b"(\\rB)"));
        assert!(!raw_operand_contains_unescaped_literal_cr(b"(A)\r(B)"));
        assert!(!raw_operand_contains_unescaped_literal_cr(b"(A\\\rB)"));
        assert_eq!(decode_raw_literal_strings_preserving_cr(b"(A\r\nB)"), None);
        assert_eq!(decode_raw_literal_strings_preserving_cr(b"(\\777)"), None);
    }

    #[test]
    fn cid_text_retains_raw_and_normalized_carriage_returns_in_all_show_operators() -> Result<()> {
        for content in [
            b"/F1 10 Tf (\x02\r) Tj".as_slice(),
            b"/F1 10 Tf [(\x02\r) 10] TJ".as_slice(),
            b"/F1 10 Tf (\x02\r) '".as_slice(),
            b"/F1 10 Tf 0 0 (\x02\r) \"".as_slice(),
        ] {
            let (identity, _) = scan(content, false, false)?;
            assert_eq!(
                identity.get(&program(20)),
                Some(&BTreeSet::from([0x020a, 0x020d]))
            );
        }
        let (identity, _) = scan(
            b"/F1 10 Tf (\x02\r\n\x03) Tj /F2 10 Tf <0001> Tj",
            false,
            false,
        )?;
        assert!(!identity.contains_key(&program(20)));
        assert_eq!(identity.get(&program(21)), Some(&BTreeSet::from([1])));
        Ok(())
    }
}

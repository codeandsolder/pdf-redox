//! Semantic content graph and copy-on-write binding projection.
//!
//! Resource names are not COS property names. Follow the actual page-tree,
//! resource, font, appearance and soft-mask edges instead of discovering
//! arbitrary dictionaries that happen to contain a familiar key. Changes to
//! a stream propagate through copies of its semantic ancestors, leaving
//! unrelated consumers of shared streams and maps untouched.

use crate::{
    EditDocument, Error, ObjectHandle, OwnedObject, Result,
    direct_object::{DirectObjectTarget, DirectPathStep, object_at_direct_path_mut},
    source::{CurrentValue, NumericValue},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Role {
    Resources,
    XObjects,
    Patterns,
    Fonts,
    ExtGStates,
    ExtGState,
    ExtGStateFont,
    SoftMask,
    Type3,
    CharProcs,
    Appearances,
    AppearanceMode,
    Form,
    Pattern,
    Stream,
    Glyph,
}

impl Role {
    fn accepts(self, document: &EditDocument, value: &CurrentValue<'_>) -> Result<bool> {
        Ok(match self {
            Self::Form => {
                value.is_stream() && value.resolved_name_is(document, b"Subtype", b"Form")?
            }
            Self::Pattern => {
                value.is_stream()
                    && matches!(
                        value
                            .resolved_entry(document, b"PatternType")?
                            .and_then(|value| value.number()),
                        Some(NumericValue::Integer(1))
                    )
            }
            Self::Stream | Self::Glyph => value.is_stream(),
            Self::AppearanceMode => value.is_dictionary() || value.is_stream(),
            Self::Type3 => {
                value.is_dictionary() && value.resolved_name_is(document, b"Subtype", b"Type3")?
            }
            Self::ExtGStateFont => value.array_items().is_some(),
            _ => value.is_dictionary(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Binding {
    parent: DirectObjectTarget,
    step: DirectPathStep,
}

fn child(parent: &DirectObjectTarget, step: DirectPathStep) -> DirectObjectTarget {
    let mut target = parent.clone();
    target.path.push(step);
    target
}

fn property(parent: &DirectObjectTarget, name: &[u8]) -> DirectObjectTarget {
    child(parent, DirectPathStep::DictKey(name.to_vec()))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ResourceOwnerProperties {
    resources: bool,
    default_resources: bool,
}

impl ResourceOwnerProperties {
    fn record(&mut self, step: &DirectPathStep) {
        if let DirectPathStep::DictKey(key) = step {
            match key.as_slice() {
                b"Resources" => self.resources = true,
                b"DR" => self.default_resources = true,
                _ => {}
            }
        }
    }

    pub fn accepts(self, key: &[u8]) -> bool {
        match key {
            b"Resources" => self.resources,
            b"DR" => self.default_resources,
            _ => false,
        }
    }
}

pub type ResourceOwnerPaths = BTreeMap<Vec<DirectPathStep>, ResourceOwnerProperties>;

/// Page and annotation/field dictionaries retain their object identity.
/// All intermediate resource dictionaries, maps, fonts, graphics states and
/// content streams are copied only if a descendant actually changes.
#[derive(Default)]
pub struct ContentScopes {
    roots: BTreeSet<DirectObjectTarget>,
    incoming: BTreeMap<DirectObjectTarget, BTreeSet<Binding>>,
    streams: BTreeSet<DirectObjectTarget>,
    type3_fonts: BTreeSet<DirectObjectTarget>,
    resources: BTreeSet<DirectObjectTarget>,
    xobject_maps: BTreeSet<DirectObjectTarget>,
    resource_owners: BTreeMap<ObjectHandle, ResourceOwnerPaths>,
    implicit_streams: BTreeSet<(DirectObjectTarget, Role)>,
    annotation_pages: BTreeMap<DirectObjectTarget, BTreeSet<DirectObjectTarget>>,
}

struct Inventory<'a> {
    document: &'a EditDocument,
    graph: ContentScopes,
    seen: BTreeSet<(DirectObjectTarget, Role)>,
    pending: Vec<(DirectObjectTarget, Role)>,
}

impl Inventory<'_> {
    fn bind(
        &mut self,
        parent: &DirectObjectTarget,
        step: DirectPathStep,
        role: Role,
    ) -> Result<()> {
        let Some((target, value)) = child(parent, step.clone()).resolve(self.document)? else {
            return Ok(());
        };
        if !role.accepts(self.document, &value)? {
            return Ok(());
        }
        if role == Role::Resources {
            self.graph
                .resource_owners
                .entry(parent.root)
                .or_default()
                .entry(parent.path.clone())
                .or_default()
                .record(&step);
        }
        self.graph
            .incoming
            .entry(target.clone())
            .or_default()
            .insert(Binding {
                parent: parent.clone(),
                step,
            });
        if self.seen.insert((target.clone(), role)) {
            self.pending.push((target, role));
        }
        Ok(())
    }

    fn key(&mut self, parent: &DirectObjectTarget, name: &[u8], role: Role) -> Result<()> {
        self.bind(parent, DirectPathStep::DictKey(name.to_vec()), role)
    }

    fn map(
        &mut self,
        parent: &DirectObjectTarget,
        value: &CurrentValue<'_>,
        role: Role,
    ) -> Result<()> {
        if let Some(entries) = value.dictionary_entries() {
            for (name, _) in entries {
                self.key(parent, name.as_ref(), role)?;
            }
        }
        Ok(())
    }

    fn visit(&mut self, target: &DirectObjectTarget, role: Role) -> Result<()> {
        let Some(value) = target.current(self.document)? else {
            return Ok(());
        };
        match role {
            Role::Resources => {
                self.graph.resources.insert(target.clone());
                for (key, role) in [
                    (b"XObject".as_slice(), Role::XObjects),
                    (b"Pattern".as_slice(), Role::Patterns),
                    (b"Font".as_slice(), Role::Fonts),
                    (b"ExtGState".as_slice(), Role::ExtGStates),
                ] {
                    self.key(target, key, role)?;
                }
            }
            Role::XObjects => {
                self.graph.xobject_maps.insert(target.clone());
                self.map(target, &value, Role::Form)?;
            }
            Role::Patterns => self.map(target, &value, Role::Pattern)?,
            Role::Fonts => self.map(target, &value, Role::Type3)?,
            Role::ExtGStates => self.map(target, &value, Role::ExtGState)?,
            Role::ExtGState => {
                self.key(target, b"SMask", Role::SoftMask)?;
                self.key(target, b"Font", Role::ExtGStateFont)?;
            }
            Role::ExtGStateFont => self.bind(target, DirectPathStep::ArrayIndex(0), Role::Type3)?,
            Role::SoftMask => self.key(target, b"G", Role::Stream)?,
            Role::Type3 => {
                self.graph.type3_fonts.insert(target.clone());
                self.key(target, b"Resources", Role::Resources)?;
                self.key(target, b"CharProcs", Role::CharProcs)?;
            }
            Role::CharProcs => self.map(target, &value, Role::Glyph)?,
            Role::Appearances => {
                for name in [b"N".as_slice(), b"R", b"D"] {
                    self.key(target, name, Role::AppearanceMode)?;
                }
            }
            Role::AppearanceMode if !value.is_stream() => self.map(target, &value, Role::Stream)?,
            Role::AppearanceMode | Role::Form | Role::Pattern | Role::Stream | Role::Glyph => {
                self.graph.streams.insert(target.clone());
                if role != Role::Form {
                    self.graph.implicit_streams.insert((target.clone(), role));
                }
                self.key(target, b"Resources", Role::Resources)?;
            }
        }
        Ok(())
    }

    fn page_root(&mut self, page: &DirectObjectTarget) -> Result<()> {
        self.graph.roots.insert(page.clone());
        self.key(page, b"Resources", Role::Resources)
    }

    fn field_root(&mut self, field: &DirectObjectTarget) -> Result<()> {
        self.graph.roots.insert(field.clone());
        self.key(field, b"AP", Role::Appearances)?;
        self.key(field, b"DR", Role::Resources)
    }
}

/// Return canonical dictionary children of an indirect or direct array.
/// The array itself is not a content node: page, annotation and field
/// identity must remain stable even when their appearance changes.
fn dictionary_array_targets(
    document: &EditDocument,
    slot: DirectObjectTarget,
) -> Result<Vec<DirectObjectTarget>> {
    let Some((array, value)) = slot.resolve(document)? else {
        return Ok(Vec::new());
    };
    let mut targets = Vec::new();
    if let Some(items) = value.array_items() {
        for (index, _) in items.enumerate() {
            let item = child(&array, DirectPathStep::ArrayIndex(index));
            if let Some((target, value)) = item.resolve(document)?
                && value.is_dictionary()
            {
                targets.push(target);
            }
        }
    }
    Ok(targets)
}

impl ContentScopes {
    pub fn collect(
        document: &EditDocument,
        pages: &[DirectObjectTarget],
        page_tree_nodes: &[DirectObjectTarget],
    ) -> Result<Self> {
        let mut inventory = Inventory {
            document,
            graph: Self::default(),
            seen: BTreeSet::new(),
            pending: Vec::new(),
        };
        let mut fields = Vec::new();
        for page in pages.iter().chain(page_tree_nodes) {
            inventory.page_root(page)?;
        }
        for page in pages {
            for annotation in dictionary_array_targets(document, property(page, b"Annots"))? {
                inventory
                    .graph
                    .annotation_pages
                    .entry(annotation.clone())
                    .or_default()
                    .insert(page.clone());
                fields.push(annotation);
            }
        }
        let catalog = DirectObjectTarget {
            root: ObjectHandle::Existing(document.source().catalog_id()),
            path: Vec::new(),
        };
        if let Some((form, value)) = property(&catalog, b"AcroForm").resolve(document)?
            && value.is_dictionary()
        {
            inventory.field_root(&form)?;
            fields.extend(dictionary_array_targets(
                document,
                property(&form, b"Fields"),
            )?);
        }
        let mut seen_fields = BTreeSet::new();
        while let Some(field) = fields.pop() {
            if seen_fields.insert(field.clone()) {
                inventory.field_root(&field)?;
                fields.extend(dictionary_array_targets(
                    document,
                    property(&field, b"Kids"),
                )?);
            }
        }
        while let Some((target, role)) = inventory.pending.pop() {
            inventory.visit(&target, role)?;
        }
        Ok(inventory.graph)
    }

    /// Count distinct actual resource bindings, rather than counting a shared
    /// inherited dictionary again for each page or Form that borrows it.
    pub fn image_binding_counts(
        &self,
        document: &EditDocument,
    ) -> Result<BTreeMap<ObjectHandle, usize>> {
        let mut counts = BTreeMap::<ObjectHandle, usize>::new();
        for map in &self.xobject_maps {
            let Some(entries) = map.dictionary_entries(document)? else {
                continue;
            };
            for (name, _) in entries {
                let Some((target, value)) = property(map, name.as_ref()).resolve(document)? else {
                    continue;
                };
                if target.path.is_empty()
                    && value.is_stream()
                    && value.resolved_name_is(document, b"Subtype", b"Image")?
                {
                    let count = counts.entry(target.root).or_default();
                    *count = count.saturating_add(1);
                }
            }
        }
        Ok(counts)
    }

    pub fn resource_owners(&self, root: ObjectHandle) -> Option<&ResourceOwnerPaths> {
        self.resource_owners.get(&root)
    }

    pub fn streams(&self) -> impl Iterator<Item = &DirectObjectTarget> {
        self.streams.iter()
    }

    pub fn type3_fonts(&self) -> impl Iterator<Item = &DirectObjectTarget> {
        self.type3_fonts.iter()
    }

    /// Copy the closure of changed semantic nodes, then install all new
    /// bindings. Computing the closure before allocation handles cycles and
    /// shared resource maps without recursively copying their descendants.
    pub fn replace_streams(
        &self,
        document: &mut EditDocument,
        mut replacements: BTreeMap<DirectObjectTarget, OwnedObject>,
    ) -> Result<()> {
        let mut affected: BTreeSet<_> = replacements.keys().cloned().collect();
        let mut pending: Vec<_> = affected.iter().cloned().collect();
        while let Some(target) = pending.pop() {
            if self.roots.contains(&target) {
                continue;
            }
            if let Some(bindings) = self.incoming.get(&target) {
                for binding in bindings {
                    if affected.insert(binding.parent.clone()) {
                        pending.push(binding.parent.clone());
                    }
                }
            }
        }

        // Snapshot all nodes before mutating any binding. A direct node can
        // live inside an ancestor whose replacement will change its path.
        for target in &affected {
            if self.roots.contains(target) || replacements.contains_key(target) {
                continue;
            }
            let value = target
                .current(document)?
                .ok_or_else(|| Error::Invalid("content scope disappeared".into()))?;
            replacements.insert(target.clone(), value.into_cow().into_owned());
        }

        let copies: BTreeMap<_, _> = replacements
            .into_iter()
            .map(|(target, object)| (target, ObjectHandle::New(document.add_object(object))))
            .collect();

        for (target, &replacement) in &copies {
            let Some(bindings) = self.incoming.get(target) else {
                continue;
            };
            for binding in bindings {
                let slot = if let Some(&parent) = copies.get(&binding.parent) {
                    let object = document.edit_handle(parent)?;
                    object_at_direct_path_mut(object, std::slice::from_ref(&binding.step))
                } else {
                    child(&binding.parent, binding.step.clone()).edit(document)?
                };
                let slot =
                    slot.ok_or_else(|| Error::Invalid("content scope binding disappeared".into()))?;
                *slot = OwnedObject::Reference(replacement);
            }
        }
        Ok(())
    }
}

/// Images whose placement cannot be bounded by scanning page and Form Do
/// operators alone. Follow actual named `XObject` paints, including nested
/// Forms, in each possible resource context of the implicit paint.
impl ContentScopes {
    pub fn implicit_image_placements(
        &self,
        document: &EditDocument,
    ) -> Result<BTreeSet<ObjectHandle>> {
        let mut walk = ImplicitPlacementWalk::new(document, self);
        for (stream, role) in &self.implicit_streams {
            for scope in walk.contexts(stream, *role)? {
                walk.pending.push((stream.clone(), scope));
            }
        }
        walk.collect()
    }
}

fn local_resources(
    document: &EditDocument,
    owner: &DirectObjectTarget,
) -> Result<Option<DirectObjectTarget>> {
    Ok(property(owner, b"Resources")
        .resolve(document)?
        .filter(|(_, value)| value.is_dictionary())
        .map(|(target, _)| target))
}

fn inherited_page_scope(
    document: &EditDocument,
    page: &DirectObjectTarget,
) -> Result<Option<DirectObjectTarget>> {
    let mut node = page.clone();
    let mut seen = BTreeSet::new();
    while seen.insert(node.clone()) {
        if let Some(scope) = local_resources(document, &node)? {
            return Ok(Some(scope));
        }
        let Some((parent, _)) = property(&node, b"Parent").resolve(document)? else {
            break;
        };
        node = parent;
    }
    Ok(None)
}

enum PaintNames {
    Complete(BTreeSet<Vec<u8>>),
    Unknown,
}

fn implicit_paint_names(
    document: &EditDocument,
    stream: &DirectObjectTarget,
) -> Result<PaintNames> {
    use crate::{
        content::content_evidence,
        content_stream::{operand_name, visit_instructions},
        source::ContentDecodeMode,
    };
    let Some(value) = stream.current(document)? else {
        return Ok(PaintNames::Unknown);
    };
    let Some(bytes) = content_evidence(
        document.content_snapshot_with_mode(&value, ContentDecodeMode::VerifiedLosslessFilters),
    )?
    else {
        return Ok(PaintNames::Unknown);
    };
    let mut names = BTreeSet::new();
    let mut valid = true;
    let incomplete = visit_instructions(&bytes, |instruction| {
        if &instruction.operator[..] == b"Do" {
            let mut operands = instruction.operands();
            match (operands.next().and_then(operand_name), operands.next()) {
                (Some(name), None) => {
                    names.insert(name.to_vec());
                }
                _ => valid = false,
            }
        }
        Ok(())
    })?;
    Ok(if incomplete || !valid {
        PaintNames::Unknown
    } else {
        PaintNames::Complete(names)
    })
}

struct ImplicitPlacementWalk<'a> {
    document: &'a EditDocument,
    graph: &'a ContentScopes,
    outgoing: BTreeMap<&'a DirectObjectTarget, Vec<&'a DirectObjectTarget>>,
    pending: Vec<(DirectObjectTarget, DirectObjectTarget)>,
    names: BTreeMap<DirectObjectTarget, PaintNames>,
    seen: BTreeSet<(DirectObjectTarget, DirectObjectTarget)>,
    images: BTreeSet<ObjectHandle>,
}

impl<'a> ImplicitPlacementWalk<'a> {
    fn new(document: &'a EditDocument, graph: &'a ContentScopes) -> Self {
        let mut outgoing: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (target, bindings) in &graph.incoming {
            for binding in bindings {
                outgoing.entry(&binding.parent).or_default().push(target);
            }
        }
        Self {
            document,
            graph,
            outgoing,
            pending: Vec::new(),
            names: BTreeMap::new(),
            seen: BTreeSet::new(),
            images: BTreeSet::new(),
        }
    }

    /// A resource-less glyph can inherit the selected font from an outer
    /// content stream while executing inside a Form with its own resources.
    /// Include the descendant resource contexts of the selecting scope.
    fn descendant_scopes(
        &self,
        roots: &BTreeSet<DirectObjectTarget>,
    ) -> BTreeSet<DirectObjectTarget> {
        let mut result = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut pending: Vec<_> = roots.iter().collect();
        while let Some(node) = pending.pop() {
            if !seen.insert(node) {
                continue;
            }
            if self.graph.resources.contains(node) {
                result.insert(node.clone());
            }
            if let Some(children) = self.outgoing.get(node) {
                pending.extend(children.iter().copied());
            }
        }
        result
    }

    fn contexts(
        &self,
        stream: &DirectObjectTarget,
        role: Role,
    ) -> Result<BTreeSet<DirectObjectTarget>> {
        if let Some(scope) = local_resources(self.document, stream)? {
            return Ok(BTreeSet::from([scope]));
        }
        // Tiling patterns without a resource dictionary have an empty scope.
        if role == Role::Pattern {
            return Ok(BTreeSet::new());
        }
        let mut scopes = BTreeSet::new();
        let mut glyph_callers = BTreeSet::new();
        let mut pending = vec![stream];
        let mut seen = BTreeSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node) {
                continue;
            }
            if self.graph.resources.contains(node) {
                if role == Role::Glyph {
                    glyph_callers.insert(node.clone());
                } else {
                    scopes.insert(node.clone());
                }
                continue;
            }
            if role == Role::Glyph
                && self.graph.type3_fonts.contains(node)
                && let Some(scope) = local_resources(self.document, node)?
            {
                scopes.insert(scope);
                continue;
            }
            if let Some(pages) = self.graph.annotation_pages.get(node) {
                for page in pages {
                    if let Some(scope) = inherited_page_scope(self.document, page)? {
                        scopes.insert(scope);
                    }
                }
            }
            if let Some(bindings) = self.graph.incoming.get(node) {
                pending.extend(bindings.iter().map(|binding| &binding.parent));
            }
        }
        scopes.extend(self.descendant_scopes(&glyph_callers));
        Ok(scopes)
    }

    fn collect(mut self) -> Result<BTreeSet<ObjectHandle>> {
        while let Some((stream, scope)) = self.pending.pop() {
            if !self.seen.insert((stream.clone(), scope.clone())) {
                continue;
            }
            self.scan(&stream, &scope)?;
        }
        Ok(self.images)
    }

    fn scan(&mut self, stream: &DirectObjectTarget, scope: &DirectObjectTarget) -> Result<()> {
        let Some((map, value)) = property(scope, b"XObject").resolve(self.document)? else {
            return Ok(());
        };
        let Some(entries) = value.dictionary_entries() else {
            return Ok(());
        };
        let names = match self.names.entry(stream.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(implicit_paint_names(self.document, stream)?)
            }
        };
        for (name, _) in entries {
            if matches!(names, PaintNames::Complete(names) if !names.contains(name.as_ref())) {
                continue;
            }
            let Some((target, value)) = property(&map, name.as_ref()).resolve(self.document)?
            else {
                continue;
            };
            if !value.is_stream() {
                continue;
            }
            if value.resolved_name_is(self.document, b"Subtype", b"Image")? {
                if target.path.is_empty() {
                    self.images.insert(target.root);
                }
            } else if value.resolved_name_is(self.document, b"Subtype", b"Form")? {
                let nested_scope =
                    local_resources(self.document, &target)?.unwrap_or_else(|| scope.clone());
                self.pending.push((target, nested_scope));
            }
        }
        Ok(())
    }
}

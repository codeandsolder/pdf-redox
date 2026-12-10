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
            Self::Stream => value.is_stream(),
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

/// Page and annotation/field dictionaries retain their object identity.
/// All intermediate resource dictionaries, maps, fonts, graphics states and
/// content streams are copied only if a descendant actually changes.
#[derive(Default)]
pub struct ContentScopes {
    roots: BTreeSet<DirectObjectTarget>,
    incoming: BTreeMap<DirectObjectTarget, BTreeSet<Binding>>,
    streams: BTreeSet<DirectObjectTarget>,
    type3_fonts: BTreeSet<DirectObjectTarget>,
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
                for (key, role) in [
                    (b"XObject".as_slice(), Role::XObjects),
                    (b"Pattern".as_slice(), Role::Patterns),
                    (b"Font".as_slice(), Role::Fonts),
                    (b"ExtGState".as_slice(), Role::ExtGStates),
                ] {
                    self.key(target, key, role)?;
                }
            }
            Role::XObjects => self.map(target, &value, Role::Form)?,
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
            Role::CharProcs => self.map(target, &value, Role::Stream)?,
            Role::Appearances => {
                for name in [b"N".as_slice(), b"R", b"D"] {
                    self.key(target, name, Role::AppearanceMode)?;
                }
            }
            Role::AppearanceMode if !value.is_stream() => self.map(target, &value, Role::Stream)?,
            Role::AppearanceMode | Role::Form | Role::Pattern | Role::Stream => {
                self.graph.streams.insert(target.clone());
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
            fields.extend(dictionary_array_targets(
                document,
                property(page, b"Annots"),
            )?);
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

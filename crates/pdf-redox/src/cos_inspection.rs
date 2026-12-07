//! Lazy structural inspection of source COS objects.
use crate::{ObjectHandle, ObjectId, OwnedObject, Result, SourcePdf};

/// A flattened direct child of an indirect object. References are kept as
/// links, never recursively followed, so cyclic PDF graphs remain navigable.
#[derive(Debug, Clone)]
pub struct CosEntry {
    /// Nesting depth within the selected object.
    pub depth: usize,
    /// Dictionary key or array index.
    pub key: String,
    /// Compact value description.
    pub value: String,
    /// Target of an indirect reference, if present.
    pub reference: Option<ObjectId>,
}

/// Inspectable metadata and direct-value tree for an indirect object.
#[derive(Debug, Clone)]
pub struct CosInspection {
    /// Selected object identifier.
    pub id: ObjectId,
    /// Intrinsic COS kind and declared type/subtype.
    pub label: String,
    /// Encoded stream size, if applicable.
    pub encoded_bytes: Option<usize>,
    /// Direct children in depth-first order.
    pub entries: Vec<CosEntry>,
}

fn abbreviated(bytes: &[u8]) -> String {
    let count = bytes.len().min(160);
    let mut text = String::from_utf8_lossy(&bytes[..count])
        .escape_debug()
        .to_string();
    if count < bytes.len() {
        text.push('…');
    }
    text
}

fn describe(value: &OwnedObject) -> String {
    match value {
        OwnedObject::Null => "null".to_owned(),
        OwnedObject::Boolean(value) => value.to_string(),
        OwnedObject::Integer(value) => value.to_string(),
        OwnedObject::Real(value) => value.to_string(),
        OwnedObject::Name(name) => format!("/{}", abbreviated(name)),
        OwnedObject::String(bytes) => format!("({}) · {} bytes", abbreviated(bytes), bytes.len()),
        OwnedObject::Reference(ObjectHandle::Existing(id)) => {
            format!("{} {} R", id.number(), id.generation())
        }
        OwnedObject::Reference(ObjectHandle::New(id)) => format!("new object {}", id.index()),
        OwnedObject::Array(array) => format!("Array [{}]", array.len()),
        OwnedObject::Dictionary(dictionary) => format!("Dictionary · {} keys", dictionary.len()),
        OwnedObject::Stream { dictionary, .. } => format!("Stream · {} keys", dictionary.len()),
    }
}

fn object_label(value: &OwnedObject) -> String {
    let mut label = describe(value);
    if let Some(dict) = value.as_dictionary() {
        for key in [b"Type".as_slice(), b"Subtype".as_slice()] {
            if let Some(OwnedObject::Name(name)) = dict.get(key) {
                label.push_str(" /");
                label.push_str(&abbreviated(name));
            }
        }
    }
    label
}

impl SourcePdf {
    /// Inspect one object without recursively resolving indirect references or
    /// decoding stream payloads. Direct descendants are visited iteratively.
    ///
    /// # Errors
    ///
    /// Returns an error if the requested source object cannot be materialized.
    pub fn inspect_object(&self, id: ObjectId) -> Result<CosInspection> {
        let object = self.materialize(id)?;
        let label = object_label(&object);
        let encoded_bytes = match &object {
            OwnedObject::Stream { data, .. } => Some(data.bytes(self)?.len()),
            _ => None,
        };
        let mut pending = vec![(0, "Object".to_owned(), &object)];
        let mut entries = Vec::new();
        while let Some((depth, key, value)) = pending.pop() {
            let reference = match value {
                OwnedObject::Reference(ObjectHandle::Existing(target)) => Some(*target),
                _ => None,
            };
            entries.push(CosEntry {
                depth,
                key,
                value: describe(value),
                reference,
            });
            if let Some(dictionary) = value.as_dictionary() {
                pending.extend(
                    dictionary
                        .iter()
                        .rev()
                        .map(|(key, value)| (depth + 1, format!("/{}", abbreviated(key)), value)),
                );
            } else if let OwnedObject::Array(array) = value {
                pending.extend(
                    array
                        .iter()
                        .enumerate()
                        .rev()
                        .map(|(index, value)| (depth + 1, format!("[{index}]"), value)),
                );
            }
        }
        Ok(CosInspection {
            id,
            label,
            encoded_bytes,
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::ClassicPdfBuilder;

    #[test]
    fn direct_tree_preserves_reference_cycles_without_following_them() -> Result<()> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(
            1,
            b"<< /Type /Catalog /Pages 2 0 R /Custom [<< /Link 1 0 R >> 4 0 R] >>",
        )?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"0 0 10 10 re f")?;
        let source = SourcePdf::from_bytes(pdf.finish(1)?)?;
        let catalog = source.inspect_object(ObjectId::new(1, 0))?;
        assert!(catalog.label.ends_with("/Catalog"));
        assert!(catalog.entries.iter().any(|entry| entry.depth == 3
            && entry.key == "/Link"
            && entry.reference == Some(ObjectId::new(1, 0))));
        assert!(
            catalog
                .entries
                .iter()
                .any(|entry| entry.depth == 2 && entry.reference == Some(ObjectId::new(4, 0)))
        );
        assert_eq!(
            source.inspect_object(ObjectId::new(4, 0))?.encoded_bytes,
            Some(14)
        );
        Ok(())
    }
}

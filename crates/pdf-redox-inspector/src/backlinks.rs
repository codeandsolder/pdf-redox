//! On-demand incoming COS reference index over immutable source objects.
use pdf_redox::{ObjectId, SourcePdf};
use std::collections::HashMap;

#[derive(Debug)]
pub struct Backlinks {
    pub owners: Vec<ObjectId>,
    pub unreadable: usize,
    pub scanned: usize,
}

pub struct ReferenceIndex {
    ids: Vec<ObjectId>,
    cursor: usize,
    unreadable: usize,
    owners: HashMap<ObjectId, Vec<ObjectId>>,
}

impl ReferenceIndex {
    pub fn new(source: &SourcePdf) -> Self {
        let mut ids = source.object_ids();
        ids.sort_unstable();
        ids.dedup();
        Self {
            ids,
            cursor: 0,
            unreadable: 0,
            owners: HashMap::new(),
        }
    }

    /// Retain the completed prefix if the user navigates away mid-scan.
    /// Never traverse indirect edges or decode stream payloads.
    pub fn find(
        &mut self,
        source: &SourcePdf,
        target: ObjectId,
        mut current: impl FnMut() -> bool,
    ) -> Option<Backlinks> {
        while let Some(&owner) = self.ids.get(self.cursor) {
            if !current() {
                return None;
            }
            match source.references(owner) {
                Ok(references) => {
                    for reference in references {
                        self.owners.entry(reference).or_default().push(owner);
                    }
                }
                Err(_) => self.unreadable += 1,
            }
            self.cursor += 1;
        }
        current().then(|| Backlinks {
            owners: self.owners.get(&target).cloned().unwrap_or_default(),
            unreadable: self.unreadable,
            scanned: self.cursor,
        })
    }
}

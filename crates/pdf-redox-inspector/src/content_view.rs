use pdf_redox::hayro_syntax::content::UntypedIter;
use std::{ops::Range, sync::Arc};

pub struct ContentView {
    pub stream: usize,
    pub bytes: Arc<[u8]>,
    pub operators: Vec<Range<usize>>,
    pub selected: Option<Range<usize>>,
    pub hex: bool,
}

impl ContentView {
    pub fn new(stream: usize, bytes: Arc<[u8]>, selected: Option<Range<usize>>) -> Self {
        let mut iter = UntypedIter::new(&bytes);
        let mut operators = Vec::new();
        while let Some(op) = iter.next() {
            operators.push(op.span());
        }
        Self {
            stream,
            bytes,
            operators,
            selected,
            hex: false,
        }
    }

    pub fn len(&self) -> usize {
        if self.hex {
            self.bytes.len().div_ceil(16)
        } else {
            self.operators.len()
        }
    }

    pub fn range(&self, row: usize) -> Option<Range<usize>> {
        if self.hex {
            let start = row.checked_mul(16)?;
            (start < self.bytes.len()).then(|| start..(start + 16).min(self.bytes.len()))
        } else {
            self.operators.get(row).cloned()
        }
    }

    pub fn jump(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        if self.hex {
            Some(selected.start / 16)
        } else {
            self.operators
                .iter()
                .position(|range| range.start <= selected.start && selected.start < range.end)
        }
    }

    pub fn row(&self, row: usize) -> Option<String> {
        let range = self.range(row)?;
        let bytes = self.bytes.get(range.clone())?;
        let marked = self
            .selected
            .as_ref()
            .is_some_and(|s| s.start < range.end && range.start < s.end);
        let value = if self.hex {
            bytes
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            let end = bytes.len().min(160);
            let mut preview = String::from_utf8_lossy(&bytes[..end])
                .escape_debug()
                .to_string();
            if end < bytes.len() {
                preview.push('…');
            }
            preview
        };
        Some(format!(
            "{} {:08x}  {}",
            if marked { "▶" } else { " " },
            range.start,
            value
        ))
    }
}

use memchr::memmem;
use pdf_redox::hayro_syntax::content::UntypedIter;
use std::{ops::Range, sync::Arc};

pub struct ContentView {
    pub stream: usize,
    pub bytes: Arc<[u8]>,
    pub operators: Vec<Range<usize>>,
    pub selected: Option<Range<usize>>,
    pub hex: bool,
}

/// Parse literal UTF-8 bytes or a whitespace-separated hexadecimal sequence.
fn search_bytes(query: &str) -> Result<Vec<u8>, &'static str> {
    let Some(hex) = query.strip_prefix("hex:") else {
        return if query.is_empty() {
            Err("Enter text or hex: bytes to search")
        } else {
            Ok(query.as_bytes().to_vec())
        };
    };
    let digits = hex
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect::<Vec<_>>();
    let (pairs, remainder) = digits.as_chunks::<2>();
    if !remainder.is_empty() || pairs.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err("Hex search requires complete hexadecimal byte pairs");
    }
    pairs
        .iter()
        .map(|pair| {
            let pair = std::str::from_utf8(pair).map_err(|_| "Invalid hexadecimal byte")?;
            u8::from_str_radix(pair, 16).map_err(|_| "Invalid hexadecimal byte")
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SearchDirection {
    Forward,
    Backward,
}

impl ContentView {
    pub fn new(stream: usize, bytes: Arc<[u8]>, selected: Option<Range<usize>>) -> Self {
        let mut iter = UntypedIter::new(&bytes);
        let mut operators = Vec::new();
        while let Some(op) = iter.next() {
            operators.push(op.span());
        }
        let hex = operators.is_empty() && !bytes.is_empty();
        let mut content = Self {
            stream,
            bytes,
            operators,
            selected: None,
            hex,
        };
        if let Some(span) = selected {
            content.select_span(span);
        }
        content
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
                .position(|range| selected.start.max(range.start) < selected.end.min(range.end))
        }
    }

    /// Find a match by its actual decoded byte offset, including overlapping
    /// matches and wrapping at either end of the stream.
    pub fn search(
        &self,
        query: &str,
        direction: SearchDirection,
    ) -> Result<Option<Range<usize>>, &'static str> {
        let needle = search_bytes(query)?;
        let bytes = &self.bytes[..];
        let offset = match direction {
            SearchDirection::Forward => {
                let start = self
                    .selected
                    .as_ref()
                    .map_or(0, |span| span.start.saturating_add(1))
                    .min(bytes.len());
                let finder = memmem::Finder::new(&needle);
                finder
                    .find(&bytes[start..])
                    .map(|offset| start + offset)
                    .or_else(|| finder.find(bytes))
            }
            SearchDirection::Backward => {
                let end = self
                    .selected
                    .as_ref()
                    .map_or(bytes.len(), |span| {
                        span.start.saturating_add(needle.len().saturating_sub(1))
                    })
                    .min(bytes.len());
                let finder = memmem::FinderRev::new(&needle);
                finder.rfind(&bytes[..end]).or_else(|| finder.rfind(bytes))
            }
        };
        Ok(offset.map(|start| start..start + needle.len()))
    }

    /// Keep a byte selection inspectable even when it lies in whitespace or
    /// another region not represented by the operator list.
    pub fn select_span(&mut self, span: Range<usize>) {
        // Operator previews show only the first 160 bytes. If the match is
        // outside that visible range or spans multiple operators, use hex.
        if !self.operators.iter().any(|op| {
            op.start <= span.start && span.end <= op.end.min(op.start.saturating_add(160))
        }) {
            self.hex = true;
        }
        self.selected = Some(span);
    }

    pub fn row(&self, row: usize) -> Option<String> {
        let range = self.range(row)?;
        let bytes = self.bytes.get(range.clone())?;
        let marked = self
            .selected
            .as_ref()
            .is_some_and(|s| s.start.max(range.start) < s.end.min(range.end));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_overlapping_bytes_and_wraps_in_both_directions() -> Result<(), &'static str> {
        let mut content = ContentView::new(0, Arc::from(&b"q (aaaa) Tj Q"[..]), None);
        let first = content.search("aaa", SearchDirection::Forward)?;
        assert_eq!(first, Some(3..6));
        content.select_span(first.ok_or("first match")?);
        assert_eq!(content.search("aaa", SearchDirection::Forward)?, Some(4..7));
        assert_eq!(
            content.search("aaa", SearchDirection::Backward)?,
            Some(4..7)
        );
        content.select_span(4..7);
        assert_eq!(content.search("aaa", SearchDirection::Forward)?, Some(3..6));
        assert_eq!(
            content.search("aaa", SearchDirection::Backward)?,
            Some(3..6)
        );
        assert_eq!(content.search("AAA", SearchDirection::Forward)?, None);
        Ok(())
    }

    #[test]
    fn hexadecimal_search_preserves_binary_offsets_and_reveals_unparsed_bytes()
    -> Result<(), &'static str> {
        let mut content = ContentView::new(0, Arc::from(&b"q Q  %\xFF\x00"[..]), None);
        assert_eq!(
            content.search("hex: FF 00", SearchDirection::Forward)?,
            Some(6..8)
        );
        assert!(content.search("hex: 0", SearchDirection::Forward).is_err());
        assert!(content.search("hex: zz", SearchDirection::Forward).is_err());
        assert!(content.search("", SearchDirection::Forward).is_err());
        content.select_span(6..8);
        assert!(content.hex);
        assert_eq!(content.jump(), Some(0));
        assert!(content.row(0).ok_or("hex row")?.contains("ff 00"));
        Ok(())
    }

    #[test]
    fn search_beyond_an_operator_preview_is_revealed_at_its_byte_offset() -> Result<(), &'static str>
    {
        let bytes = format!("({}needle) Tj", "x".repeat(200));
        let mut content = ContentView::new(0, Arc::from(bytes.into_bytes()), None);
        let span = content
            .search("needle", SearchDirection::Forward)?
            .ok_or("match missing")?;
        assert_eq!(span, 201..207);
        content.select_span(span);
        assert!(content.hex);
        assert_eq!(content.jump(), Some(12));
        Ok(())
    }
}

use memchr::memmem;
use pdf_redox::inspection::InstructionIndex;
use std::{fmt::Write as _, ops::Range, sync::Arc};

/// Number of complete bytes that fit in a monospace hex row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HexColumns {
    Four,
    Eight,
    Sixteen,
    ThirtyTwo,
}

impl HexColumns {
    pub const fn for_width(width: f64) -> Self {
        if width >= 900.0 {
            Self::ThirtyTwo
        } else if width >= 512.0 {
            Self::Sixteen
        } else if width >= 320.0 {
            Self::Eight
        } else {
            Self::Four
        }
    }

    const fn count(self) -> usize {
        match self {
            Self::Four => 4,
            Self::Eight => 8,
            Self::Sixteen => 16,
            Self::ThirtyTwo => 32,
        }
    }
}

pub struct ContentView<I = usize> {
    pub stream: I,
    pub bytes: Arc<[u8]>,
    index: Option<Arc<InstructionIndex>>,
    pub selected: Option<Range<usize>>,
    prefer_hex: bool,
    columns: HexColumns,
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

impl<I> ContentView<I> {
    pub fn new(
        stream: I,
        bytes: Arc<[u8]>,
        index: Option<Arc<InstructionIndex>>,
        selected: Option<Range<usize>>,
    ) -> Self {
        let mut content = Self {
            stream,
            bytes,
            index,
            selected: None,
            prefer_hex: false,
            columns: HexColumns::Sixteen,
        };
        if let Some(span) = selected {
            content.select_span(span);
        }
        content
    }

    /// Arbitrary binary payloads are not interpreted as PDF operators.
    pub const fn binary(stream: I, bytes: Arc<[u8]>) -> Self {
        Self {
            stream,
            bytes,
            index: None,
            selected: None,
            prefer_hex: true,
            columns: HexColumns::Sixteen,
        }
    }

    pub const fn has_index(&self) -> bool {
        self.index.is_some()
    }

    fn operators(&self) -> &[Range<usize>] {
        self.index.as_ref().map_or(&[], |index| index.spans())
    }

    pub fn has_operators(&self) -> bool {
        !self.operators().is_empty()
    }

    pub fn hex(&self) -> bool {
        self.prefer_hex || !self.has_operators()
    }

    pub const fn prefers_hex(&self) -> bool {
        self.prefer_hex
    }

    pub const fn set_hex(&mut self, hex: bool) {
        self.prefer_hex = hex;
    }

    pub fn attach_index(&mut self, index: Arc<InstructionIndex>) {
        self.index = Some(index);
        // Keep explicit hex selection and re-evaluate the exact byte range
        // against the now-available operator previews.
        if let Some(span) = self.selected.clone() {
            self.select_span(span);
        }
    }

    /// Navigate to an exact byte offset; offsets are decimal or 0x-prefixed.
    pub fn select_offset(&mut self, input: &str) -> Result<(), &'static str> {
        let input = input.trim();
        let offset = input
            .strip_prefix("0x")
            .or_else(|| input.strip_prefix("0X"))
            .map_or_else(
                || input.parse::<usize>(),
                |hex| usize::from_str_radix(hex, 16),
            )
            .map_err(|_| "Enter a decimal or 0x-prefixed byte offset")?;
        if offset >= self.bytes.len() {
            return Err("Byte offset is outside the stream");
        }
        self.prefer_hex = true;
        self.select_span(offset..offset + 1);
        Ok(())
    }

    pub const fn set_columns(&mut self, columns: HexColumns) {
        self.columns = columns;
    }

    pub fn len(&self) -> usize {
        if self.hex() {
            self.bytes.len().div_ceil(self.columns.count())
        } else {
            self.operators().len()
        }
    }

    pub fn range(&self, row: usize) -> Option<Range<usize>> {
        if self.hex() {
            let start = row.checked_mul(self.columns.count())?;
            (start < self.bytes.len()).then(|| {
                start
                    ..start
                        .saturating_add(self.columns.count())
                        .min(self.bytes.len())
            })
        } else {
            self.operators().get(row).cloned()
        }
    }

    /// `UntypedIter` consumes complete instructions monotonically. Its spans
    /// are ordered and disjoint, including inline image instructions.
    fn overlapping_operator(&self, span: &Range<usize>) -> Option<usize> {
        if span.is_empty() {
            return None;
        }
        let index = self.operators().partition_point(|op| op.end <= span.start);
        self.operators()
            .get(index)
            .filter(|op| op.start < span.end)
            .map(|_| index)
    }

    pub fn jump(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        if self.hex() {
            (selected.start < self.bytes.len()).then_some(selected.start / self.columns.count())
        } else {
            self.overlapping_operator(selected)
        }
    }

    pub fn selection_summary(&self) -> String {
        self.selected.as_ref().map_or_else(
            || "Select a source row or find bytes".to_owned(),
            |span| {
                format!(
                    "Selected 0x{:08x}–0x{:08x} (exclusive) · {} B",
                    span.start,
                    span.end,
                    span.len()
                )
            },
        )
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

    /// An explicit hex query requests byte-level display even when the
    /// containing operator has a readable text preview.
    pub fn select_match(&mut self, query: &str, span: Range<usize>) {
        if query.starts_with("hex:") {
            self.prefer_hex = true;
        }
        self.select_span(span);
    }

    /// Keep a byte selection inspectable even when it lies in whitespace or
    /// another region not represented by the operator list.
    pub fn select_span(&mut self, span: Range<usize>) {
        // Operator previews show only the first 160 bytes. If the match is
        // outside that visible range or spans multiple operators, use hex.
        if self.has_index()
            && !self.overlapping_operator(&span).is_some_and(|index| {
                let op = &self.operators()[index];
                op.start <= span.start && span.end <= op.end.min(op.start.saturating_add(160))
            })
        {
            self.prefer_hex = true;
        }
        self.selected = Some(span);
    }

    pub fn row(&self, row: usize) -> Option<String> {
        let range = self.range(row)?;
        let bytes = self.bytes.get(range.clone())?;
        let prefix = if self
            .selected
            .as_ref()
            .is_some_and(|s| s.start.max(range.start) < s.end.min(range.end))
        {
            "▶"
        } else {
            " "
        };
        let value = if self.hex() {
            // Mark exactly the selected bytes, including matches that
            // cross the 16-byte row boundary. Avoid per-byte allocations.
            let mut value = String::with_capacity(bytes.len() * 3 + 2);
            let selected = self
                .selected
                .as_ref()
                .map(|span| span.start.max(range.start)..span.end.min(range.end))
                .filter(|span| !span.is_empty());
            for (index, byte) in bytes.iter().enumerate() {
                let offset = range.start + index;
                if index > 0 {
                    value.push(' ');
                }
                if selected.as_ref().is_some_and(|span| span.start == offset) {
                    value.push('[');
                }
                write!(value, "{byte:02x}").ok()?;
                if selected.as_ref().is_some_and(|span| span.end == offset + 1) {
                    value.push(']');
                }
            }
            value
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
        let offset = range.start;
        Some(format!("{prefix} {offset:08x}  {value}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexed(bytes: Arc<[u8]>) -> Result<ContentView, &'static str> {
        let index = InstructionIndex::build(&bytes, || true).ok_or("cancelled test index")?;
        Ok(ContentView::new(0, bytes, Some(Arc::new(index)), None))
    }

    #[test]
    fn binary_payload_preserves_exact_bytes_without_operator_interpretation()
    -> Result<(), &'static str> {
        let id = pdf_redox::ObjectId::new(4, 0);
        let mut content = ContentView::binary(id, Arc::from(&b"q Q\x00\xff"[..]));
        assert_eq!(content.stream, id);
        assert_eq!(content.len(), 1);
        let span = content
            .search("hex: 00 ff", SearchDirection::Forward)?
            .ok_or("missing match")?;
        assert_eq!(span, 3..5);
        content.select_span(span);
        assert_eq!(content.row(0).ok_or("row")?, "▶ 00000000  71 20 51 [00 ff]");
        content.select_offset("0X4")?;
        assert_eq!(content.selected, Some(4..5));
        assert!(content.select_offset("5").is_err());
        assert!(content.select_offset("-1").is_err());
        assert_eq!(content.selected, Some(4..5));
        content.select_offset("0")?;
        assert_eq!(content.selected, Some(0..1));
        Ok(())
    }

    #[test]
    fn search_finds_overlapping_bytes_and_wraps_in_both_directions() -> Result<(), &'static str> {
        let mut content = indexed(Arc::from(&b"q (aaaa) Tj Q"[..]))?;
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
        let mut content = indexed(Arc::from(&b"q Q  %\xFF\x00"[..]))?;
        assert_eq!(
            content.search("hex: FF 00", SearchDirection::Forward)?,
            Some(6..8)
        );
        assert!(content.search("hex: 0", SearchDirection::Forward).is_err());
        assert!(content.search("hex: zz", SearchDirection::Forward).is_err());
        assert!(content.search("", SearchDirection::Forward).is_err());
        content.select_span(6..8);
        assert!(content.hex());
        assert_eq!(content.jump(), Some(0));
        assert!(content.row(0).ok_or("hex row")?.contains("[ff 00]"));
        Ok(())
    }

    #[test]
    fn search_beyond_an_operator_preview_is_revealed_at_its_byte_offset() -> Result<(), &'static str>
    {
        let bytes = format!("({}needle) Tj", "x".repeat(200));
        let mut content = indexed(Arc::from(bytes.into_bytes()))?;
        let span = content
            .search("needle", SearchDirection::Forward)?
            .ok_or("match missing")?;
        assert_eq!(span, 201..207);
        content.select_span(span);
        assert!(content.hex());
        assert_eq!(content.jump(), Some(12));
        Ok(())
    }

    #[test]
    fn hex_rows_mark_only_selected_bytes_across_row_boundaries() -> Result<(), &'static str> {
        let bytes = (0_u8..35).collect::<Vec<_>>();
        let mut content = indexed(Arc::from(bytes))?;
        content.set_hex(true);
        content.select_span(14..19);
        assert_eq!(content.jump(), Some(0));
        assert_eq!(
            content.row(0).ok_or("first row")?,
            "▶ 00000000  00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d [0e 0f]"
        );
        assert_eq!(
            content.row(1).ok_or("second row")?,
            "▶ 00000010  [10 11 12] 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f"
        );
        assert_eq!(content.row(2).ok_or("third row")?, "  00000020  20 21 22");
        assert_eq!(
            content.selection_summary(),
            "Selected 0x0000000e–0x00000013 (exclusive) · 5 B"
        );
        Ok(())
    }

    #[test]
    fn reflow_preserves_exact_selection_and_final_partial_row() -> Result<(), &'static str> {
        let mut content = ContentView::binary(0, Arc::from((0_u8..35).collect::<Vec<_>>()));
        content.select_span(14..19);
        content.set_columns(HexColumns::Eight);
        assert_eq!(content.len(), 5);
        assert_eq!(content.jump(), Some(1));
        assert_eq!(content.range(4), Some(32..35));
        assert_eq!(
            content.row(1).ok_or("row")?,
            "▶ 00000008  08 09 0a 0b 0c 0d [0e 0f]"
        );
        content.set_columns(HexColumns::Four);
        assert_eq!(content.jump(), Some(3));
        assert_eq!(content.selected, Some(14..19));
        assert_eq!(content.range(8), Some(32..35));
        content.set_columns(HexColumns::ThirtyTwo);
        assert_eq!(content.jump(), Some(0));
        assert_eq!(content.range(1), Some(32..35));
        Ok(())
    }

    #[test]
    fn operator_navigation_preserves_gap_and_boundary_semantics() -> Result<(), &'static str> {
        let mut content = indexed(Arc::from(&b"q  1 2 m  Q"[..]))?;
        content.select_span(3..8);
        assert!(!content.hex());
        assert_eq!(content.jump(), Some(1));
        content.select_span(1..3);
        assert!(content.hex());
        assert_eq!(content.jump(), Some(0));
        content.set_hex(false);
        assert_eq!(content.jump(), None);
        content.select_span(1..4);
        assert!(content.hex());
        content.set_hex(false);
        assert_eq!(content.jump(), Some(1));
        Ok(())
    }

    #[test]
    fn hex_query_reveals_exact_bytes_inside_an_operator_preview() -> Result<(), &'static str> {
        let mut content = indexed(Arc::from(&b"(abc) Tj"[..]))?;
        let query = "hex: 62 63";
        let span = content
            .search(query, SearchDirection::Forward)?
            .ok_or("match missing")?;
        assert_eq!(span, 2..4);
        content.select_match(query, span);
        assert!(content.hex());
        assert_eq!(
            content.row(0).ok_or("hex row")?,
            "▶ 00000000  28 61 [62 63] 29 20 54 6a"
        );
        Ok(())
    }
}

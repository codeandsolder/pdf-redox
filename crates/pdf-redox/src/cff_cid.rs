//! CID-keyed CFF1 subsetting for embedded PDF `FontFile3` streams.
//!
//! Retain CID identity, glyph programs, FD assignments, and complete local and
//! global subroutine indexes. Only addressing tables and relocated DICT
//! offsets change, so Type 2 subroutine biases remain unchanged.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

const OP_CHARSET: u16 = 15;
const OP_ENCODING: u16 = 16;
const OP_CHAR_STRINGS: u16 = 17;
const OP_PRIVATE: u16 = 18;
const OP_SUBRS: u16 = 19;
const OP_CHARSTRING_TYPE: u16 = 0x0c06;
const OP_SYNTHETIC_BASE: u16 = 0x0c14;
const OP_ROS: u16 = 0x0c1e;
const OP_FD_ARRAY: u16 = 0x0c24;
const OP_FD_SELECT: u16 = 0x0c25;

#[derive(Debug)]
struct CffIndex<'a> {
    offsets: &'a [u8],
    data: &'a [u8],
    off_size: usize,
    count: usize,
    end: usize,
}

impl<'a> CffIndex<'a> {
    fn get(&self, index: usize) -> Option<&'a [u8]> {
        if index >= self.count {
            return None;
        }
        let mut cursor = index.checked_mul(self.off_size)?;
        let start = read_offset(self.offsets, &mut cursor, self.off_size)?.checked_sub(1)?;
        let end = read_offset(self.offsets, &mut cursor, self.off_size)?.checked_sub(1)?;
        self.data.get(start..end)
    }
}

#[derive(Debug, Clone, Copy)]
enum DictNumber {
    Integer(i32),
    Other,
}

#[derive(Debug)]
struct DictEntry<'a> {
    op: u16,
    raw: &'a [u8],
    numbers: smallvec::SmallVec<[DictNumber; 4]>,
}

fn read_offset(bytes: &[u8], offset: &mut usize, size: usize) -> Option<usize> {
    if !(1..=4).contains(&size) {
        return None;
    }
    let end = offset.checked_add(size)?;
    let mut value = 0usize;
    for byte in bytes.get(*offset..end)? {
        value = value.checked_shl(8)?.checked_add(usize::from(*byte))?;
    }
    *offset = end;
    Some(value)
}

/// Validate the complete INDEX but borrow its offsets and payload. Local
/// subroutine pools can contain tens of thousands of entries and callers
/// relocating them do not need a separately allocated item directory.
fn parse_index(bytes: &[u8], start: usize) -> Option<CffIndex<'_>> {
    let count = usize::from(u16::from_be_bytes(
        bytes.get(start..start.checked_add(2)?)?.try_into().ok()?,
    ));
    let off_size_pos = start.checked_add(2)?;
    if count == 0 {
        return Some(CffIndex {
            offsets: &[],
            data: &[],
            off_size: 0,
            count,
            end: off_size_pos,
        });
    }
    let off_size = usize::from(*bytes.get(off_size_pos)?);
    if !(1..=4).contains(&off_size) {
        return None;
    }
    let offset_start = off_size_pos.checked_add(1)?;
    let data_start = offset_start.checked_add(count.checked_add(1)?.checked_mul(off_size)?)?;
    let offsets = bytes.get(offset_start..data_start)?;
    let mut cursor = 0;
    let mut previous = read_offset(offsets, &mut cursor, off_size)?;
    if previous != 1 {
        return None;
    }
    for _ in 0..count {
        let next = read_offset(offsets, &mut cursor, off_size)?;
        if next < previous {
            return None;
        }
        previous = next;
    }
    let end = data_start.checked_add(previous.checked_sub(1)?)?;
    Some(CffIndex {
        offsets,
        data: bytes.get(data_start..end)?,
        off_size,
        count,
        end,
    })
}

fn parse_dict_number(bytes: &[u8], cursor: &mut usize) -> Option<DictNumber> {
    let first = *bytes.get(*cursor)?;
    match first {
        28 => {
            let start = cursor.checked_add(1)?;
            let end = start.checked_add(2)?;
            let value = i16::from_be_bytes(bytes.get(start..end)?.try_into().ok()?);
            *cursor = end;
            Some(DictNumber::Integer(i32::from(value)))
        }
        29 => {
            let start = cursor.checked_add(1)?;
            let end = start.checked_add(4)?;
            let value = i32::from_be_bytes(bytes.get(start..end)?.try_into().ok()?);
            *cursor = end;
            Some(DictNumber::Integer(value))
        }
        30 => {
            *cursor = cursor.checked_add(1)?;
            loop {
                let byte = *bytes.get(*cursor)?;
                *cursor = cursor.checked_add(1)?;
                if byte >> 4 == 0x0f || byte & 0x0f == 0x0f {
                    break;
                }
            }
            Some(DictNumber::Other)
        }
        32..=246 => {
            *cursor = cursor.checked_add(1)?;
            Some(DictNumber::Integer(i32::from(first) - 139))
        }
        247..=250 => {
            let second = i32::from(*bytes.get(cursor.checked_add(1)?)?);
            *cursor = cursor.checked_add(2)?;
            Some(DictNumber::Integer(
                (i32::from(first) - 247) * 256 + second + 108,
            ))
        }
        251..=254 => {
            let second = i32::from(*bytes.get(cursor.checked_add(1)?)?);
            *cursor = cursor.checked_add(2)?;
            Some(DictNumber::Integer(
                -(i32::from(first) - 251) * 256 - second - 108,
            ))
        }
        _ => None,
    }
}

fn parse_dict(bytes: &[u8]) -> Option<Vec<DictEntry<'_>>> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    let mut entry_start = 0usize;
    let mut numbers = smallvec::SmallVec::new();
    let mut seen = BTreeSet::new();

    while cursor < bytes.len() {
        let byte = *bytes.get(cursor)?;
        if byte <= 21 {
            let op = if byte == 12 {
                let escaped = u16::from(*bytes.get(cursor.checked_add(1)?)?);
                cursor = cursor.checked_add(2)?;
                0x0c00 | escaped
            } else {
                cursor = cursor.checked_add(1)?;
                u16::from(byte)
            };
            if !seen.insert(op) {
                return None;
            }
            entries.push(DictEntry {
                op,
                raw: bytes.get(entry_start..cursor)?,
                numbers: std::mem::take(&mut numbers),
            });
            entry_start = cursor;
        } else {
            // The CFF1 DICT operand stack holds at most 48 operands.
            if numbers.len() == 48 {
                return None;
            }
            numbers.push(parse_dict_number(bytes, &mut cursor)?);
        }
    }
    if entry_start != bytes.len() || !numbers.is_empty() {
        return None;
    }
    Some(entries)
}

const fn integer(number: DictNumber) -> Option<i32> {
    match number {
        DictNumber::Integer(value) => Some(value),
        DictNumber::Other => None,
    }
}

fn one_integer(entry: &DictEntry<'_>) -> Option<usize> {
    if entry.numbers.len() != 1 {
        return None;
    }
    usize::try_from(integer(entry.numbers[0])?).ok()
}

fn two_integers(entry: &DictEntry<'_>) -> Option<(usize, usize)> {
    if entry.numbers.len() != 2 {
        return None;
    }
    Some((
        usize::try_from(integer(entry.numbers[0])?).ok()?,
        usize::try_from(integer(entry.numbers[1])?).ok()?,
    ))
}

fn find_entry<'a>(entries: &'a [DictEntry<'a>], op: u16) -> Option<&'a DictEntry<'a>> {
    entries.iter().find(|entry| entry.op == op)
}

fn parse_charset(bytes: &[u8], offset: usize, glyph_count: usize) -> Option<(Vec<u16>, usize)> {
    if glyph_count == 0 || offset < 3 {
        return None;
    }
    let mut cids = Vec::with_capacity(glyph_count);
    cids.push(0);
    let format = *bytes.get(offset)?;
    let mut cursor = offset.checked_add(1)?;
    match format {
        0 => {
            for _ in 1..glyph_count {
                let end = cursor.checked_add(2)?;
                cids.push(u16::from_be_bytes(bytes.get(cursor..end)?.try_into().ok()?));
                cursor = end;
            }
        }
        1 | 2 => {
            while cids.len() < glyph_count {
                let end = cursor.checked_add(2)?;
                let first = u16::from_be_bytes(bytes.get(cursor..end)?.try_into().ok()?);
                cursor = end;
                let left = if format == 1 {
                    let value = usize::from(*bytes.get(cursor)?);
                    cursor = cursor.checked_add(1)?;
                    value
                } else {
                    let end = cursor.checked_add(2)?;
                    let value =
                        usize::from(u16::from_be_bytes(bytes.get(cursor..end)?.try_into().ok()?));
                    cursor = end;
                    value
                };
                for delta in 0..=left {
                    if cids.len() >= glyph_count {
                        return None;
                    }
                    cids.push(first.checked_add(u16::try_from(delta).ok()?)?);
                }
            }
        }
        _ => return None,
    }
    (cids.len() == glyph_count
        && cids.iter().copied().collect::<BTreeSet<_>>().len() == glyph_count)
        .then_some((cids, cursor))
}

const fn encoded_offset_size(max_offset: usize) -> usize {
    if max_offset <= 0xff {
        1
    } else if max_offset <= 0xffff {
        2
    } else if max_offset <= 0x00ff_ffff {
        3
    } else {
        4
    }
}

fn write_offset(output: &mut Vec<u8>, value: usize, size: usize) -> Option<()> {
    let value = u32::try_from(value).ok()?;
    let bytes = value.to_be_bytes();
    output.extend_from_slice(bytes.get(4usize.checked_sub(size)?..)?);
    Some(())
}

fn build_index(items: &[&[u8]]) -> Option<Vec<u8>> {
    let count = u16::try_from(items.len()).ok()?;
    let mut output = Vec::new();
    output.extend_from_slice(&count.to_be_bytes());
    if items.is_empty() {
        return Some(output);
    }

    let data_len = items
        .iter()
        .try_fold(0usize, |sum, item| sum.checked_add(item.len()))?;
    let final_offset = data_len.checked_add(1)?;
    let off_size = encoded_offset_size(final_offset);
    output.push(u8::try_from(off_size).ok()?);
    let mut offset = 1usize;
    write_offset(&mut output, offset, off_size)?;
    for item in items {
        offset = offset.checked_add(item.len())?;
        write_offset(&mut output, offset, off_size)?;
    }
    for item in items {
        output.extend_from_slice(item);
    }
    Some(output)
}

fn encode_dict_integer(value: usize, output: &mut Vec<u8>) -> Option<()> {
    let value = i32::try_from(value).ok()?;
    if (-107..=107).contains(&value) {
        output.push(u8::try_from(value + 139).ok()?);
    } else if (108..=1131).contains(&value) {
        let adjusted = value - 108;
        output.push(u8::try_from(adjusted / 256 + 247).ok()?);
        output.push(u8::try_from(adjusted % 256).ok()?);
    } else if (-1131..=-108).contains(&value) {
        let adjusted = -value - 108;
        output.push(u8::try_from(adjusted / 256 + 251).ok()?);
        output.push(u8::try_from(adjusted % 256).ok()?);
    } else if let Ok(short) = i16::try_from(value) {
        output.push(28);
        output.extend_from_slice(&short.to_be_bytes());
    } else {
        output.push(29);
        output.extend_from_slice(&value.to_be_bytes());
    }
    Some(())
}

fn append_operator(output: &mut Vec<u8>, op: u16) -> Option<()> {
    if op & 0xff00 == 0x0c00 {
        output.push(12);
        output.push(u8::try_from(op & 0xff).ok()?);
    } else {
        output.push(u8::try_from(op).ok()?);
    }
    Some(())
}

fn encode_offset(value: usize, output: &mut Vec<u8>) -> Option<()> {
    output.push(29);
    output.extend_from_slice(&i32::try_from(value).ok()?.to_be_bytes());
    Some(())
}

fn rebuilt_top_dict(
    entries: &[DictEntry<'_>],
    charset: usize,
    char_strings: usize,
    fd_array: usize,
    fd_select: usize,
) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    for entry in entries {
        if matches!(
            entry.op,
            OP_CHARSET | OP_CHAR_STRINGS | OP_FD_ARRAY | OP_FD_SELECT
        ) {
            continue;
        }
        output.extend_from_slice(entry.raw);
    }
    for (value, op) in [
        (charset, OP_CHARSET),
        (char_strings, OP_CHAR_STRINGS),
        (fd_array, OP_FD_ARRAY),
        (fd_select, OP_FD_SELECT),
    ] {
        encode_offset(value, &mut output)?;
        append_operator(&mut output, op)?;
    }
    Some(output)
}

fn rebuilt_fd_dict(
    entries: &[DictEntry<'_>],
    private_size: usize,
    private: usize,
) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    for entry in entries {
        if entry.op != OP_PRIVATE {
            output.extend_from_slice(entry.raw);
        }
    }
    encode_dict_integer(private_size, &mut output)?;
    encode_offset(private, &mut output)?;
    append_operator(&mut output, OP_PRIVATE)?;
    Some(output)
}

fn build_charset(cids: &[u16]) -> Vec<u8> {
    let mut output = Vec::with_capacity(1 + cids.len().saturating_sub(1) * 2);
    output.push(0);
    for cid in cids.iter().skip(1) {
        output.extend_from_slice(&cid.to_be_bytes());
    }
    output
}

fn parse_fd_select(
    bytes: &[u8],
    offset: usize,
    glyph_count: usize,
    fd_count: usize,
) -> Option<(Vec<u8>, usize)> {
    let mut cursor = offset.checked_add(1)?;
    let selection = match *bytes.get(offset)? {
        0 => {
            let end = cursor.checked_add(glyph_count)?;
            let result = bytes.get(cursor..end)?.to_vec();
            cursor = end;
            result
        }
        3 => {
            let count = read_offset(bytes, &mut cursor, 2)?;
            if count == 0 || count > glyph_count {
                return None;
            }
            let mut result = Vec::with_capacity(glyph_count);
            let mut first = read_offset(bytes, &mut cursor, 2)?;
            if first != 0 {
                return None;
            }
            for _ in 0..count {
                let fd = *bytes.get(cursor)?;
                cursor = cursor.checked_add(1)?;
                let end = read_offset(bytes, &mut cursor, 2)?;
                if end <= first || end > glyph_count {
                    return None;
                }
                result.resize(end, fd);
                first = end;
            }
            if first != glyph_count {
                return None;
            }
            result
        }
        _ => return None,
    };
    selection
        .iter()
        .all(|&fd| usize::from(fd) < fd_count)
        .then_some((selection, cursor))
}

fn build_fd_select(selection: &[u8]) -> Option<Vec<u8>> {
    let ranges = 1 + selection
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .count();
    if 5_usize.checked_add(ranges.checked_mul(3)?)? < selection.len().checked_add(1)? {
        let mut output = vec![3];
        output.extend_from_slice(&u16::try_from(ranges).ok()?.to_be_bytes());
        for (index, &fd) in selection.iter().enumerate() {
            if index == 0 || selection[index - 1] != fd {
                output.extend_from_slice(&u16::try_from(index).ok()?.to_be_bytes());
                output.push(fd);
            }
        }
        output.extend_from_slice(&u16::try_from(selection.len()).ok()?.to_be_bytes());
        Some(output)
    } else {
        let mut output = vec![0];
        output.extend_from_slice(selection);
        Some(output)
    }
}

/// Track nonoverlapping physical regions before interpreting their contents.
/// Exact aliases are accepted only through the typed private/subroutine caches,
/// not between unrelated tables that happen to occupy the same byte range.
#[derive(Default)]
struct Regions(BTreeMap<usize, usize>);

impl Regions {
    fn insert(&mut self, range: Range<usize>) -> Option<()> {
        if range.is_empty() {
            return Some(());
        }
        if self
            .0
            .range(..=range.start)
            .next_back()
            .is_some_and(|(_, &end)| end > range.start)
            || self
                .0
                .range(range.start..)
                .next()
                .is_some_and(|(&start, _)| start < range.end)
        {
            return None;
        }
        self.0.insert(range.start, range.end);
        Some(())
    }
}

struct FontDict<'a> {
    entries: Vec<DictEntry<'a>>,
    private: usize,
}

struct SubrRelocation {
    index: usize,
    operand: usize,
}

struct PrivateBlock<'a> {
    data: Cow<'a, [u8]>,
    subrs: Option<SubrRelocation>,
}

/// Preserve exact sharing of private dictionaries and local subroutine INDEXes.
/// Place all unique DICTs before all unique INDEXes; every local Subrs offset
/// is therefore forward from its own private DICT and remains relative to it.
#[derive(Default)]
struct PrivateStorage<'a> {
    blocks: Vec<PrivateBlock<'a>>,
    by_range: BTreeMap<(usize, usize), usize>,
    subrs: Vec<&'a [u8]>,
    subrs_by_offset: BTreeMap<usize, usize>,
    total: usize,
}

impl<'a> PrivateStorage<'a> {
    fn load_subrs(
        &mut self,
        bytes: &'a [u8],
        start: usize,
        regions: &mut Regions,
    ) -> Option<usize> {
        if let Some(&index) = self.subrs_by_offset.get(&start) {
            return Some(index);
        }
        let index = parse_index(bytes, start)?;
        regions.insert(start..index.end)?;
        let data = bytes.get(start..index.end)?;
        self.total = self.total.checked_add(data.len())?;
        let index = self.subrs.len();
        self.subrs.push(data);
        self.subrs_by_offset.insert(start, index);
        Some(index)
    }

    fn load_block(
        &mut self,
        bytes: &'a [u8],
        size: usize,
        offset: usize,
        regions: &mut Regions,
    ) -> Option<usize> {
        if let Some(&index) = self.by_range.get(&(offset, size)) {
            return Some(index);
        }
        let end = offset.checked_add(size)?;
        let original = bytes.get(offset..end)?;
        regions.insert(offset..end)?;
        let entries = parse_dict(original)?;
        if entries.iter().any(|entry| {
            !matches!(
                entry.op, 6..=11 | 19..=21 | 0x0c09..=0x0c0e | 0x0c11..=0x0c13
            )
        }) {
            return None;
        }

        let (data, subrs) = if let Some(entry) = find_entry(&entries, OP_SUBRS) {
            let relative = one_integer(entry)?;
            if relative < size {
                return None;
            }
            let start = offset.checked_add(relative)?;
            let index = self.load_subrs(bytes, start, regions)?;
            let mut private = Vec::new();
            for entry in &entries {
                if entry.op != OP_SUBRS {
                    private.extend_from_slice(entry.raw);
                }
            }
            let operand = private.len().checked_add(1)?;
            encode_offset(0, &mut private)?;
            append_operator(&mut private, OP_SUBRS)?;
            (Cow::Owned(private), Some(SubrRelocation { index, operand }))
        } else {
            (Cow::Borrowed(original), None)
        };
        self.total = self.total.checked_add(data.len())?;
        let index = self.blocks.len();
        self.blocks.push(PrivateBlock { data, subrs });
        self.by_range.insert((offset, size), index);
        Some(index)
    }

    fn block_offsets(&self, mut offset: usize) -> Option<(Vec<usize>, usize)> {
        let mut offsets = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            offsets.push(offset);
            offset = offset.checked_add(block.data.len())?;
        }
        Some((offsets, offset))
    }

    fn write(&self, output: &mut Vec<u8>) -> Option<()> {
        let (block_offsets, mut offset) = self.block_offsets(output.len())?;
        let mut subr_offsets = Vec::with_capacity(self.subrs.len());
        for data in &self.subrs {
            subr_offsets.push(offset);
            offset = offset.checked_add(data.len())?;
        }
        for (block, start) in self.blocks.iter().zip(block_offsets) {
            output.extend_from_slice(&block.data);
            if let Some(relocation) = &block.subrs {
                let relative = subr_offsets.get(relocation.index)?.checked_sub(start)?;
                let encoded = i32::try_from(relative).ok()?.to_be_bytes();
                let operand = start.checked_add(relocation.operand)?;
                output
                    .get_mut(operand..operand.checked_add(4)?)?
                    .copy_from_slice(&encoded);
            }
        }
        for data in &self.subrs {
            output.extend_from_slice(data);
        }
        (output.len() == offset).then_some(())
    }
}

/// All known absolute-offset entries must be relocated or rejected. Unknown
/// CFF1 DICT operators are rejected rather than copying potentially stale
/// addressing information into a new layout.
const fn top_dict_operator(op: u16) -> bool {
    matches!(op, 0..=5 | 13..=18 | 0x0c00..=0x0c08 | 0x0c14..=0x0c17 | 0x0c1e..=0x0c26)
}

fn parse_font_dict<'a>(
    bytes: &'a [u8],
    data: &'a [u8],
    regions: &mut Regions,
    storage: &mut PrivateStorage<'a>,
) -> Option<FontDict<'a>> {
    let entries = parse_dict(data)?;
    if entries.iter().any(|entry| {
        !top_dict_operator(entry.op)
            || matches!(
                entry.op,
                OP_CHARSET
                    | OP_ENCODING
                    | OP_CHAR_STRINGS
                    | OP_FD_ARRAY
                    | OP_FD_SELECT
                    | OP_SYNTHETIC_BASE
            )
    }) || find_entry(&entries, OP_CHARSTRING_TYPE)
        .is_some_and(|entry| one_integer(entry) != Some(2))
    {
        return None;
    }
    let (size, offset) = two_integers(find_entry(&entries, OP_PRIVATE)?)?;
    let private = storage.load_block(bytes, size, offset, regions)?;
    Some(FontDict { entries, private })
}

fn build_fd_array(
    dicts: &[FontDict<'_>],
    storage: &PrivateStorage<'_>,
    private_offset: usize,
) -> Option<Vec<u8>> {
    let (offsets, _) = storage.block_offsets(private_offset)?;
    let items = dicts
        .iter()
        .map(|dict| {
            let size = storage.blocks.get(dict.private)?.data.len();
            rebuilt_fd_dict(&dict.entries, size, *offsets.get(dict.private)?)
        })
        .collect::<Option<Vec<_>>>()?;
    build_index(&items.iter().map(Vec::as_slice).collect::<Vec<_>>())
}

/// Subset a CID-keyed CFF1 font, preserving every retained CID's FD and
/// original charstring as well as the entire local/global subroutine pools.
#[expect(
    clippy::too_many_lines,
    reason = "CFF parsing and relocation validate a single complete font transaction"
)]
pub fn subset_cid_font(bytes: &[u8], requested_cids: &BTreeSet<u16>) -> Option<(Vec<u8>, usize)> {
    if requested_cids.is_empty() || bytes.first().copied()? != 1 {
        return None;
    }
    let header_size = usize::from(*bytes.get(2)?);
    let header_off_size = *bytes.get(3)?;
    if header_size < 4 || header_size > bytes.len() || !(1..=4).contains(&header_off_size) {
        return None;
    }
    let name_index = parse_index(bytes, header_size)?;
    let top_index = parse_index(bytes, name_index.end)?;
    if name_index.count != 1 || top_index.count != 1 {
        return None;
    }
    let string_index = parse_index(bytes, top_index.end)?;
    let global_subrs = parse_index(bytes, string_index.end)?;
    let top_entries = parse_dict(top_index.get(0)?)?;
    if find_entry(&top_entries, OP_CHARSTRING_TYPE)
        .is_some_and(|entry| one_integer(entry) != Some(2))
        || find_entry(&top_entries, OP_ROS)?.numbers.len() != 3
        || top_entries.iter().any(|entry| {
            !top_dict_operator(entry.op)
                || matches!(entry.op, OP_ENCODING | OP_PRIVATE | OP_SYNTHETIC_BASE)
        })
    {
        return None;
    }
    let charset_offset = one_integer(find_entry(&top_entries, OP_CHARSET)?)?;
    let char_strings_offset = one_integer(find_entry(&top_entries, OP_CHAR_STRINGS)?)?;
    let fd_array_offset = one_integer(find_entry(&top_entries, OP_FD_ARRAY)?)?;
    let fd_select_offset = one_integer(find_entry(&top_entries, OP_FD_SELECT)?)?;
    let char_strings = parse_index(bytes, char_strings_offset)?;
    let glyph_count = char_strings.count;
    let (charset, charset_end) = parse_charset(bytes, charset_offset, glyph_count)?;
    let present: BTreeSet<_> = charset.iter().copied().collect();
    if !requested_cids.is_subset(&present) {
        return None;
    }
    let fd_array = parse_index(bytes, fd_array_offset)?;
    let fd_count = fd_array.count;
    if fd_count == 0 || fd_count > 256 {
        return None;
    }
    let (selection, fd_select_end) =
        parse_fd_select(bytes, fd_select_offset, glyph_count, fd_count)?;
    let mut regions = Regions::default();
    for range in [
        0..global_subrs.end,
        charset_offset..charset_end,
        char_strings_offset..char_strings.end,
        fd_array_offset..fd_array.end,
        fd_select_offset..fd_select_end,
    ] {
        regions.insert(range)?;
    }
    let mut dicts = Vec::with_capacity(fd_count);
    let mut storage = PrivateStorage::default();
    for index in 0..fd_count {
        let dict = parse_font_dict(bytes, fd_array.get(index)?, &mut regions, &mut storage)?;
        if storage.total >= bytes.len() {
            return None;
        }
        dicts.push(dict);
    }

    let mut kept_cids = Vec::new();
    let mut kept_charstrings = Vec::new();
    let mut kept_fds = Vec::new();
    for (gid, (&cid, &fd)) in charset.iter().zip(&selection).enumerate() {
        if gid == 0 || requested_cids.contains(&cid) {
            kept_cids.push(cid);
            kept_charstrings.push(char_strings.get(gid)?);
            kept_fds.push(fd);
        }
    }
    if kept_charstrings.len() == glyph_count {
        return None;
    }
    let charset_bytes = build_charset(&kept_cids);
    let fd_select_bytes = build_fd_select(&kept_fds)?;
    let char_strings_bytes = build_index(&kept_charstrings)?;

    // All relocated offsets use the same fixed-width DICT encoding; sizing
    // placeholder INDEXes yields exact final offsets in one pass.
    let top_placeholder = build_index(&[rebuilt_top_dict(&top_entries, 0, 0, 0, 0)?.as_slice()])?;
    let fd_placeholder = build_fd_array(&dicts, &storage, 0)?;
    let prefix = name_index
        .end
        .checked_add(top_placeholder.len())?
        .checked_add(global_subrs.end.checked_sub(top_index.end)?)?;
    let charset_at = prefix;
    let fd_select_at = charset_at.checked_add(charset_bytes.len())?;
    let char_strings_at = fd_select_at.checked_add(fd_select_bytes.len())?;
    let fd_array_at = char_strings_at.checked_add(char_strings_bytes.len())?;
    let private_at = fd_array_at.checked_add(fd_placeholder.len())?;
    let output_len = private_at.checked_add(storage.total)?;
    let removed = bytes.len().checked_sub(output_len)?;
    if removed == 0 {
        return None;
    }
    let top = build_index(&[rebuilt_top_dict(
        &top_entries,
        charset_at,
        char_strings_at,
        fd_array_at,
        fd_select_at,
    )?
    .as_slice()])?;
    let fd = build_fd_array(&dicts, &storage, private_at)?;
    if top.len() != top_placeholder.len() || fd.len() != fd_placeholder.len() {
        return None;
    }
    let mut output = Vec::with_capacity(output_len);
    output.extend_from_slice(bytes.get(..name_index.end)?);
    output.extend_from_slice(&top);
    output.extend_from_slice(bytes.get(top_index.end..global_subrs.end)?);
    output.extend_from_slice(&charset_bytes);
    output.extend_from_slice(&fd_select_bytes);
    output.extend_from_slice(&char_strings_bytes);
    output.extend_from_slice(&fd);
    storage.write(&mut output)?;
    (output.len() == output_len).then_some((output, removed))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn cid_fixture(format: u8) -> Option<(Vec<u8>, usize, usize)> {
        let header = [1, 0, 4, 4];
        let name = build_index(&[b"CIDFixture"])?;
        let strings = build_index(&[b"Adobe", b"Identity"])?;
        // Global subroutine draws a vertical segment. The local subroutine
        // in each FD draws a different horizontal segment.
        let globals = build_index(&[&[139, 189, 5, 11]])?;
        let mut cids = vec![0, 42, 99];
        cids.extend(100..200);
        let mut selection = vec![1; cids.len()];
        selection[..2].fill(0);
        let fd_select = if format == 0 {
            [vec![0], selection].concat()
        } else {
            build_fd_select(&selection)?
        };
        let charset = build_charset(&cids);
        // rmoveto, callsubr(-107), callgsubr(-107), endchar
        let glyph = [139, 139, 21, 32, 10, 32, 29, 14];
        let mut chars: Vec<&[u8]> = vec![&glyph; cids.len()];
        chars[0] = &[14];
        let charstrings = build_index(&chars)?;

        let mut ros = Vec::new();
        for operand in [391, 392, 0] {
            encode_dict_integer(operand, &mut ros)?;
        }
        append_operator(&mut ros, OP_ROS)?;
        let top_entries = parse_dict(&ros)?;
        let mut private_blobs = Vec::new();
        let mut private_sizes = Vec::new();
        for (width, dx) in [(500, 189), (600, 239)] {
            let mut private = Vec::new();
            encode_dict_integer(width, &mut private)?;
            private.push(20); // defaultWidthX
            // Leave a gap before Subrs in the source to exercise relocation
            // of a relative offset, not just copying adjacent data.
            let relative = private.len() + 6 + 7;
            encode_offset(relative, &mut private)?;
            append_operator(&mut private, OP_SUBRS)?;
            private_sizes.push(private.len());
            private.resize(relative, 0);
            private.extend(build_index(&[&[dx, 139, 5, 11]])?);
            private_blobs.push(private);
        }
        let top_size =
            build_index(&[rebuilt_top_dict(&top_entries, 0, 0, 0, 0)?.as_slice()])?.len();
        let fd_placeholder: Vec<_> = private_sizes
            .iter()
            .map(|&size| rebuilt_fd_dict(&[], size, 0))
            .collect::<Option<_>>()?;
        let fd_size =
            build_index(&fd_placeholder.iter().map(Vec::as_slice).collect::<Vec<_>>())?.len();
        let charset_at = header.len() + name.len() + top_size + strings.len() + globals.len();
        let selection_at = charset_at + charset.len();
        let chars_at = selection_at + fd_select.len();
        let array_at = chars_at + charstrings.len();
        let mut private_at = array_at + fd_size;
        let mut fds = Vec::new();
        for (&size, blob) in private_sizes.iter().zip(&private_blobs) {
            fds.push(rebuilt_fd_dict(&[], size, private_at)?);
            private_at += blob.len();
        }
        let top = build_index(&[rebuilt_top_dict(
            &top_entries,
            charset_at,
            chars_at,
            array_at,
            selection_at,
        )?
        .as_slice()])?;
        let fd_array = build_index(&fds.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
        let mut output = Vec::new();
        for part in [
            &header[..],
            &name,
            &top,
            &strings,
            &globals,
            &charset,
            &fd_select,
            &charstrings,
            &fd_array,
        ] {
            output.extend_from_slice(part);
        }
        for blob in private_blobs {
            output.extend(blob);
        }
        Some((output, charset_at, selection_at))
    }

    #[test]
    fn subset_preserves_cid_outlines_and_widths_across_font_dicts_and_subroutines() -> TestResult {
        use write_fonts::{
            read::ps::{Sid, cff::CffFontRef},
            types::GlyphId,
        };
        for format in [0, 3] {
            let (source, _, _) = cid_fixture(format).ok_or("CFF fixture")?;
            let (output, removed) =
                subset_cid_font(&source, &BTreeSet::from([42, 99])).ok_or("CFF subset")?;
            assert_eq!(removed, source.len() - output.len());
            let before = CffFontRef::new(&source, 0, None)?;
            let after = CffFontRef::new(&output, 0, None)?;
            assert_eq!(after.num_glyphs(), 3);
            assert_eq!(after.num_subfonts(), 2);
            assert_eq!(after.global_subrs().get(0), before.global_subrs().get(0));
            let original_charset = before.charset().ok_or("source charset")?;
            let reduced_charset = after.charset().ok_or("output charset")?;
            assert!(reduced_charset.glyph_id(Sid::new(100)).is_none());
            let mut extents = Vec::new();
            for (index, cid) in [0, 42, 99].into_iter().enumerate() {
                let old = original_charset
                    .glyph_id(Sid::new(cid))
                    .ok_or("source glyph")?;
                let new = reduced_charset
                    .glyph_id(Sid::new(cid))
                    .ok_or("output glyph")?;
                assert_eq!(new, GlyphId::new(u32::try_from(index)?));
                let fd = before.subfont_index(old).ok_or("source FD")?;
                assert_eq!(after.subfont_index(new), Some(fd));
                let old_fd = before.subfont(fd, &[])?;
                let new_fd = after.subfont(fd, &[])?;
                assert_eq!(
                    before.evaluate_width(&old_fd, old, &[])?,
                    after.evaluate_width(&new_fd, new, &[])?
                );
                let old_bounds = before.evaluate_extents(&old_fd, old, &[])?;
                let new_bounds = after.evaluate_extents(&new_fd, new, &[])?;
                assert_eq!(old_bounds, new_bounds);
                extents.push(new_bounds);
                assert_eq!(
                    before.charstrings().get(usize::try_from(old.to_u32())?),
                    after.charstrings().get(index)
                );
            }
            assert!(extents[1].is_some());
            assert!(extents[2].is_some());
            assert_ne!(extents[1], extents[2]);
        }
        Ok(())
    }

    fn fixture_fd_dict(source: &[u8], fd: usize) -> Option<&[u8]> {
        let names = parse_index(source, usize::from(*source.get(2)?))?;
        let top = parse_index(source, names.end)?;
        let entries = parse_dict(top.get(0)?)?;
        let offset = one_integer(find_entry(&entries, OP_FD_ARRAY)?)?;
        parse_index(source, offset)?.get(fd)
    }

    fn fixture_private(source: &[u8], fd: usize) -> Option<(usize, usize)> {
        let entries = parse_dict(fixture_fd_dict(source, fd)?)?;
        two_integers(find_entry(&entries, OP_PRIVATE)?)
    }

    #[test]
    fn exact_private_dictionary_alias_is_preserved_in_subsets() -> TestResult {
        use write_fonts::read::ps::cff::CffFontRef;
        let (mut source, _, _) = cid_fixture(3).ok_or("CFF fixture")?;
        let first = fixture_fd_dict(&source, 0).ok_or("first FD")?.to_vec();
        let second = fixture_fd_dict(&source, 1).ok_or("second FD")?;
        let range = source.subslice_range(second).ok_or("FD range")?;
        assert_eq!(first.len(), range.end - range.start);
        source[range.start..range.end].copy_from_slice(&first);

        let (output, _) =
            subset_cid_font(&source, &BTreeSet::from([42, 99])).ok_or("CFF subset")?;
        let before = CffFontRef::new(&source, 0, None)?;
        let after = CffFontRef::new(&output, 0, None)?;
        assert_eq!(fixture_private(&output, 0), fixture_private(&output, 1));
        for fd in [0, 1] {
            let original = before.subfont(fd, &[])?;
            let reduced = after.subfont(fd, &[])?;
            assert_eq!(original.default_width(), reduced.default_width());
        }
        assert_eq!(
            after.subfont(0, &[])?.subrs_offset(),
            after.subfont(1, &[])?.subrs_offset()
        );
        Ok(())
    }

    #[test]
    fn different_private_dicts_can_share_one_relocated_subroutine_pool() -> TestResult {
        use write_fonts::read::ps::{Sid, cff::CffFontRef};
        let (mut source, _, _) = cid_fixture(0).ok_or("CFF fixture")?;
        let second_subrs = usize::try_from(
            CffFontRef::new(&source, 0, None)?
                .subfont(1, &[])?
                .subrs_offset(),
        )?;
        let (first_size, first_start) = fixture_private(&source, 0).ok_or("first private DICT")?;
        let entries =
            parse_dict(&source[first_start..first_start + first_size]).ok_or("private DICT")?;
        let entry = find_entry(&entries, OP_SUBRS).ok_or("Subrs operator")?;
        let range = source.subslice_range(entry.raw).ok_or("Subrs range")?;
        assert_eq!(entry.raw[0], 29);
        let relative = i32::try_from(second_subrs - first_start)?.to_be_bytes();
        source[range.start + 1..range.start + 5].copy_from_slice(&relative);

        let (output, _) =
            subset_cid_font(&source, &BTreeSet::from([42, 99])).ok_or("CFF subset")?;
        let before = CffFontRef::new(&source, 0, None)?;
        let after = CffFontRef::new(&output, 0, None)?;
        assert_ne!(fixture_private(&output, 0), fixture_private(&output, 1));
        assert_eq!(
            after.subfont(0, &[])?.subrs_offset(),
            after.subfont(1, &[])?.subrs_offset()
        );
        let original_charset = before.charset().ok_or("source charset")?;
        let reduced_charset = after.charset().ok_or("output charset")?;
        for (fd, cid) in [(0, 42), (1, 99)] {
            let old = original_charset
                .glyph_id(Sid::new(cid))
                .ok_or("source glyph")?;
            let new = reduced_charset
                .glyph_id(Sid::new(cid))
                .ok_or("output glyph")?;
            let old_fd = before.subfont(fd, &[])?;
            let new_fd = after.subfont(fd, &[])?;
            assert_eq!(
                before.evaluate_width(&old_fd, old, &[])?,
                after.evaluate_width(&new_fd, new, &[])?
            );
            assert_eq!(
                before.evaluate_extents(&old_fd, old, &[])?,
                after.evaluate_extents(&new_fd, new, &[])?
            );
        }
        assert_ne!(
            after.subfont(0, &[])?.default_width(),
            after.subfont(1, &[])?.default_width()
        );
        Ok(())
    }

    #[test]
    fn malformed_cid_mappings_are_not_rewritten() -> TestResult {
        let (source, charset, selection) = cid_fixture(0).ok_or("CFF fixture")?;
        let requested = BTreeSet::from([42, 99]);
        assert!(subset_cid_font(&source, &requested).is_some());
        let mut bad = source.clone();
        bad[selection + 2] = 2; // nonexistent FD
        assert!(subset_cid_font(&bad, &requested).is_none());
        let mut bad = source;
        bad[charset + 3..charset + 5].copy_from_slice(&42_u16.to_be_bytes());
        assert!(subset_cid_font(&bad, &requested).is_none());
        let (mut source, _, selection) = cid_fixture(3).ok_or("CFF fixture")?;
        assert_eq!(source[selection], 3);
        source[selection + 4] = 1; // first range does not start at GID 0
        assert!(subset_cid_font(&source, &requested).is_none());
        Ok(())
    }

    #[test]
    fn cff_index_preserves_empty_entries_and_rejects_nonmonotonic_offsets() -> TestResult {
        let items = [b"abc".as_slice(), b"".as_slice(), b"defgh".as_slice()];
        let encoded = build_index(&items).ok_or("INDEX fixture")?;
        let parsed = parse_index(&encoded, 0).ok_or("INDEX parse")?;
        assert_eq!(parsed.count, items.len());
        assert_eq!(parsed.end, encoded.len());
        for (index, item) in items.into_iter().enumerate() {
            assert_eq!(parsed.get(index), Some(item));
        }
        assert!(parsed.get(items.len()).is_none());
        let mut invalid = encoded;
        invalid[5] = 2;
        assert!(parse_index(&invalid, 0).is_none());
        Ok(())
    }

    #[test]
    fn cff_dict_integer_encoding_round_trips() {
        for value in [0usize, 107, 108, 1131, 1132, 32_767, 32_768, 12_807_299] {
            let mut encoded = Vec::new();
            assert!(encode_dict_integer(value, &mut encoded).is_some());
            let mut cursor = 0usize;
            let decoded = parse_dict_number(&encoded, &mut cursor).and_then(integer);
            assert_eq!(decoded, i32::try_from(value).ok());
            assert_eq!(cursor, encoded.len());
        }
    }
}

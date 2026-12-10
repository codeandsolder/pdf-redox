//! Generic OpenType subsetting backends used by PDF-specific font optimization.
//!
//! PDF graph/addressing policy stays in `font.rs`; this module delegates the
//! actual OpenType glyph/table rewrite to maintained font-subsetting crates.

use skera::{DEFAULT_DROP_TABLES, Plan, SubsetFlags, subset_font};
use std::collections::{BTreeMap, BTreeSet};
use write_fonts::{
    FontBuilder,
    read::{FileRef, FontRef, TableProvider, collections::IntSet},
    types::{GlyphId, NameId, Tag},
};

const PDF_RENDERING_UNUSED_TABLES: [Tag; 14] = [
    Tag::new(b"BASE"),
    Tag::new(b"GDEF"),
    Tag::new(b"GPOS"),
    Tag::new(b"GSUB"),
    Tag::new(b"JSTF"),
    Tag::new(b"MATH"),
    Tag::new(b"kern"),
    Tag::new(b"vhea"),
    Tag::new(b"vmtx"),
    Tag::new(b"DSIG"),
    Tag::new(b"PCLT"),
    Tag::new(b"hdmx"),
    Tag::new(b"LTSH"),
    Tag::new(b"VDMX"),
];

/// Validate directory structure before handing untrusted tables to a builder.
/// The 16-bit `searchRange` field allows at most 4095 16-byte records.
/// Do not let duplicate tags, invalid ranges or overlapping tables silently
/// change the chosen table bytes or amplify a malformed input during rebuild.
pub fn validated_tables<'a>(font: &FontRef<'a>) -> Option<Vec<(Tag, &'a [u8])>> {
    let records = font.table_directory().table_records();
    if records.is_empty() || records.len() > usize::from(u16::MAX) / 16 {
        return None;
    }
    let bytes = font.data().as_bytes();
    // TableDirectory borrows the original font bytes at the selected face's
    // offset (including TTCs). Its address difference gives the directory's
    // range without interpreting the collection header a second time.
    let directory = font.table_directory();
    let directory_start = directory
        .offset_data()
        .as_bytes()
        .as_ptr()
        .addr()
        .checked_sub(bytes.as_ptr().addr())?;
    let directory_end = directory_start.checked_add(directory.table_records_byte_range().end)?;
    bytes.get(directory_start..directory_end)?;
    let mut seen = BTreeSet::new();
    let mut ranges = Vec::with_capacity(records.len());
    let mut tables = Vec::with_capacity(records.len());
    for record in records {
        let tag = record.tag();
        let start = usize::try_from(record.offset()).ok()?;
        let length = usize::try_from(record.length()).ok()?;
        let end = start.checked_add(length)?;
        if start == 0 || !seen.insert(tag) {
            return None;
        }
        let data = bytes.get(start..end)?;
        if tag == Tag::new(b"head") && data.len() < 54 {
            return None;
        }
        if !data.is_empty() {
            if start < directory_end && end > directory_start {
                return None;
            }
            ranges.push(start..end);
        }
        tables.push((tag, data));
    }
    ranges.sort_unstable_by_key(|range| range.start);
    if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return None;
    }
    Some(tables)
}

fn rebuild_font(
    font: &FontRef<'_>,
    mut retain: impl FnMut(Tag) -> bool,
) -> Option<(Vec<u8>, usize)> {
    let mut builder = FontBuilder::new();
    let mut removed = 0_usize;
    let mut retained = 0_usize;
    let mut output_size = 12_u64;
    for (tag, data) in validated_tables(font)? {
        if retain(tag) {
            // Recompute checksums from actual table contents. Embedded
            // subsets frequently have stale directory checksum fields.
            builder.add_raw(tag, data);
            output_size = output_size
                .checked_add(16 + (u64::try_from(data.len()).ok()?.checked_add(3)? & !3))?;
            retained += 1;
        } else {
            removed += data.len();
        }
    }
    u32::try_from(output_size).ok()?;
    (retained > 0).then(|| (builder.build(), removed))
}

/// Extract the sole face of a TrueType/OpenType collection into a standalone
/// SFNT. Multi-face collections are intentionally left untouched because a PDF
/// `FontFile2` stream does not identify which face is semantically selected.
pub fn unwrap_single_face_collection(bytes: &[u8]) -> Option<Vec<u8>> {
    let FileRef::Collection(collection) = FileRef::new(bytes).ok()? else {
        return None;
    };
    if collection.len() != 1 {
        return None;
    }
    let font = collection.get(0).ok()?;
    rebuild_font(&font, |_| true).map(|(bytes, _)| bytes)
}

/// Rebuild a standalone OpenType font while omitting tables that an already-
/// positioned PDF text stream does not use for rendering.
pub fn has_pdf_rendering_unused_tables(bytes: &[u8]) -> bool {
    let Ok(file) = FileRef::new(bytes) else {
        return false;
    };
    match file {
        FileRef::Font(font) => font
            .table_directory()
            .table_records()
            .iter()
            .any(|record| PDF_RENDERING_UNUSED_TABLES.contains(&record.tag())),
        // The existing strip pass unwraps any single-face collection
        // even when it has no removable tables, so it is conservatively
        // a candidate. Multi-face collections are left untouched.
        FileRef::Collection(collection) => collection.len() == 1,
    }
}

pub fn strip_pdf_unused_tables(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    let font = FontRef::new(bytes).ok()?;
    let result = rebuild_font(&font, |tag| !PDF_RENDERING_UNUSED_TABLES.contains(&tag))?;
    (result.1 > 0).then_some(result)
}

/// Remove the internal character-to-glyph map from a TrueType program that is
/// embedded exclusively through PDF `CIDFontType2` dictionaries. PDF supplies
/// CID→GID selection separately for embedded Type 2 `CIDFonts`, so retaining the
/// sfnt `cmap` is both redundant and contrary to the embedded-CIDFont form.
///
/// This helper is intentionally usage-agnostic: callers must first prove that
/// every live PDF user of the program is `CIDFontType2`. In particular, a
/// program shared with a simple `/TrueType` font still needs its `cmap`.
fn cidfont_type2_truetype_font(bytes: &[u8]) -> Option<FontRef<'_>> {
    let font = FontRef::new(bytes).ok()?;
    if font.table_directory().sfnt_version() != 0x0001_0000 {
        return None;
    }
    for tag in [b"glyf", b"head", b"hhea", b"hmtx", b"loca", b"maxp"] {
        font.data_for_tag(Tag::new(tag))?;
    }
    Some(font)
}

pub fn cidfont_type2_cmap_size(bytes: &[u8]) -> Option<usize> {
    cidfont_type2_truetype_font(bytes)?
        .data_for_tag(Tag::new(b"cmap"))
        .map(|data| data.len())
}

pub fn strip_cidfont_type2_cmap(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    let font = cidfont_type2_truetype_font(bytes)?;
    let result = rebuild_font(&font, |tag| tag != Tag::new(b"cmap"))?;
    (result.1 > 0).then_some(result)
}

/// Rebuild an SFNT with replacement tables and every other source table.
/// Missing or repeated replacement tags and invalid source directories reject
/// the entire transformation. The builder recomputes all checksums.
pub fn replace_font_tables<const N: usize>(
    bytes: &[u8],
    replacements: [(Tag, Vec<u8>); N],
) -> Option<Vec<u8>> {
    let font = FontRef::new(bytes).ok()?;
    let tables = validated_tables(&font)?;
    let mut replacements = BTreeMap::from(replacements);
    if replacements.len() != N {
        return None;
    }
    let mut builder = FontBuilder::new();
    let mut output_size = 12_u64 + u64::try_from(tables.len()).ok()? * 16;
    for (tag, data) in tables {
        let data = replacements
            .remove(&tag)
            .map_or(std::borrow::Cow::Borrowed(data), std::borrow::Cow::Owned);
        if tag == Tag::new(b"head") && data.len() < 54 {
            return None;
        }
        // The aligned table and final SFNT must fit the builder's 32-bit
        // directory offsets. Check before allocating the output buffer.
        output_size =
            output_size.checked_add(u64::try_from(data.len()).ok()?.checked_add(3)? & !3)?;
        builder.add_raw(tag, data);
    }
    if !replacements.is_empty() {
        return None;
    }
    u32::try_from(output_size).ok()?;
    Some(builder.build())
}

/// Rebuild an SFNT using replacement `glyf`/`loca` tables.
pub fn replace_glyf_and_loca(bytes: &[u8], glyf: Vec<u8>, loca: Vec<u8>) -> Option<Vec<u8>> {
    replace_font_tables(
        bytes,
        [(Tag::new(b"glyf"), glyf), (Tag::new(b"loca"), loca)],
    )
}

#[derive(Debug)]
pub struct DenseGlyphSubset {
    pub bytes: Vec<u8>,
    pub old_to_new: BTreeMap<u16, u16>,
    pub original_glyph_count: usize,
    pub removed_decoded_bytes: usize,
}

fn requested_glyphs(requested_gids: &BTreeSet<u16>) -> IntSet<GlyphId> {
    let mut gids = IntSet::<GlyphId>::empty();
    for &gid in requested_gids {
        gids.insert(GlyphId::new(u32::from(gid)));
    }
    gids
}

fn default_drop_tables() -> IntSet<Tag> {
    let mut tables = IntSet::<Tag>::empty();
    tables.extend(DEFAULT_DROP_TABLES.iter().copied());
    tables
}

fn plan_for_pdf_gids(font: &FontRef<'_>, requested_gids: &BTreeSet<u16>) -> Plan {
    let flags = SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE
        | SubsetFlags::SUBSET_FLAGS_NO_PRUNE_UNICODE_RANGES
        | SubsetFlags::SUBSET_FLAGS_NO_LAYOUT_CLOSURE;
    Plan::new(
        &requested_glyphs(requested_gids),
        &IntSet::<u32>::empty(),
        font,
        flags,
        &default_drop_tables(),
        &IntSet::<Tag>::all(),
        &IntSet::<Tag>::empty(),
        &IntSet::<NameId>::all(),
        &IntSet::<u16>::all(),
    )
}

/// Densely remap glyph IDs and return the exact old→new assignment. This is
/// only usable when every PDF-side user of the program can be rewritten
/// atomically (for example `CIDFontType2` with explicit `CIDToGIDMap` streams).
pub fn compact_glyph_ids(bytes: &[u8], requested_gids: &BTreeSet<u16>) -> Option<DenseGlyphSubset> {
    let font = FontRef::new(bytes).ok()?;
    validated_tables(&font)?;
    let original_glyph_count = usize::from(font.maxp().ok()?.num_glyphs());
    if original_glyph_count == 0
        || requested_gids
            .iter()
            .any(|&gid| usize::from(gid) >= original_glyph_count)
    {
        return None;
    }
    let mut retained = requested_gids.clone();
    retained.insert(0);
    let plan = plan_for_pdf_gids(&font, &retained);
    let old_to_new = plan
        .old_to_new_glyph_mapping()
        .map(|(old_gid, new_gid)| {
            Some((
                u16::try_from(old_gid.to_u32()).ok()?,
                u16::try_from(new_gid.to_u32()).ok()?,
            ))
        })
        .collect::<Option<BTreeMap<_, _>>>()?;
    if old_to_new.get(&0) != Some(&0)
        || requested_gids
            .iter()
            .any(|gid| !old_to_new.contains_key(gid))
    {
        return None;
    }
    let subset = subset_font(&font, &plan).ok()?;
    let output = FontRef::new(&subset).ok()?;
    let output_count = usize::from(output.maxp().ok()?.num_glyphs());
    let mapped = old_to_new.values().copied().collect::<BTreeSet<_>>();
    if output_count != old_to_new.len()
        || mapped.len() != old_to_new.len()
        || mapped.iter().any(|&gid| usize::from(gid) >= output_count)
    {
        return None;
    }
    Some(DenseGlyphSubset {
        removed_decoded_bytes: bytes.len().saturating_sub(subset.len()),
        bytes: subset,
        old_to_new,
        original_glyph_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use write_fonts::read::tables::compute_checksum;

    fn fixture() -> Vec<u8> {
        let mut builder = FontBuilder::new();
        builder.add_raw(Tag::new(b"head"), vec![0_u8; 54]);
        builder.add_raw(Tag::new(b"glyf"), b"glyphs".as_slice());
        builder.add_raw(Tag::new(b"loca"), b"offsets".as_slice());
        builder.add_raw(Tag::new(b"GSUB"), b"layout".as_slice());
        builder.build()
    }

    fn record(bytes: &[u8], tag: [u8; 4]) -> Option<usize> {
        let count = usize::from(u16::from_be_bytes(bytes.get(4..6)?.try_into().ok()?));
        (0..count)
            .map(|index| 12 + index * 16)
            .find(|&offset| bytes.get(offset..offset + 4) == Some(tag.as_slice()))
    }

    fn required<T>(value: Option<T>) -> crate::Result<T> {
        value.ok_or_else(|| crate::Error::Invalid("invalid SFNT test fixture or output".into()))
    }

    #[test]
    fn font_rebuild_recomputes_stale_checksums() -> crate::Result<()> {
        let mut input = fixture();
        let glyph_record = required(record(&input, *b"glyf"))?;
        input[glyph_record + 4..glyph_record + 8].fill(0);
        let (output, removed) = required(strip_pdf_unused_tables(&input))?;
        assert_eq!(removed, b"layout".len());
        assert_eq!(compute_checksum(&output), 0xB1B0_AFBA);
        let font = required(FontRef::new(&output).ok())?;
        assert_eq!(
            required(font.data_for_tag(Tag::new(b"glyf")))?.as_bytes(),
            b"glyphs"
        );
        let glyph = required(
            font.table_directory()
                .table_records()
                .iter()
                .find(|r| r.tag() == Tag::new(b"glyf")),
        )?;
        assert_eq!(glyph.checksum(), compute_checksum(b"glyphs"));
        Ok(())
    }

    #[test]
    fn malformed_table_directory_is_never_rebuilt_lossily() -> crate::Result<()> {
        let original = fixture();
        let glyph = required(record(&original, *b"glyf"))?;
        let loca = required(record(&original, *b"loca"))?;
        let mut duplicate = original.clone();
        duplicate[loca..loca + 4].copy_from_slice(b"glyf");
        let mut outside = original.clone();
        outside[loca + 8..loca + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut overlapping = original.clone();
        overlapping[loca + 8..loca + 12].copy_from_slice(&original[glyph + 8..glyph + 12]);
        let mut directory_overlap = original.clone();
        directory_overlap[loca + 8..loca + 12].copy_from_slice(&12_u32.to_be_bytes());
        let mut short_head = original.clone();
        let head = required(record(&original, *b"head"))?;
        short_head[head + 12..head + 16].copy_from_slice(&8_u32.to_be_bytes());
        for bytes in [
            duplicate,
            outside,
            overlapping,
            directory_overlap,
            short_head,
        ] {
            assert!(strip_pdf_unused_tables(&bytes).is_none());
            assert!(replace_glyf_and_loca(&bytes, vec![1], vec![2]).is_none());
            assert!(compact_glyph_ids(&bytes, &BTreeSet::from([0])).is_none());
        }
        Ok(())
    }
}

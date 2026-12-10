//! Retain-GID subsetting for OpenType embedded monochrome/grayscale bitmap strikes.
//! PDF glyph usage and ownership must be proven by the caller. Every retained
//! bitmap and its metrics are copied verbatim; composite dependencies are closed
//! per strike. EBLC index formats 1–5 are supported; output uses singleton
//! format-1 (variable metrics) or format-2 (shared metrics) records.
//! Unsupported/invalid font tables reject the entire rewrite.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use write_fonts::{
    read::{FontRef, TableProvider},
    types::Tag,
};

const EBDT: Tag = Tag::new(b"EBDT");
const EBLC: Tag = Tag::new(b"EBLC");

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn checked_slice(bytes: &[u8], offset: usize, len: usize) -> Option<&[u8]> {
    bytes.get(offset..offset.checked_add(len)?)
}
fn usize32(value: usize) -> Option<u32> {
    u32::try_from(value).ok()
}
fn push16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn push32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn put16(out: &mut [u8], index: usize, value: u16) -> Option<()> {
    out.get_mut(index..index.checked_add(2)?)?
        .copy_from_slice(&value.to_be_bytes());
    Some(())
}
fn put32(out: &mut [u8], index: usize, value: u32) -> Option<()> {
    out.get_mut(index..index.checked_add(4)?)?
        .copy_from_slice(&value.to_be_bytes());
    Some(())
}
#[cfg(test)]
fn align4(out: &mut Vec<u8>) {
    out.resize((out.len() + 3) & !3, 0);
}

#[derive(Debug)]
enum LocationIndex<'a> {
    Offsets32(&'a [[u8; 4]]),
    Offsets16(&'a [[u8; 2]]),
    Fixed {
        len: usize,
        metrics: [u8; 8],
    },
    SparseOffsets16(&'a [[u8; 4]]),
    SparseFixed {
        len: usize,
        metrics: [u8; 8],
        gids: &'a [[u8; 2]],
    },
}
#[derive(Debug)]
struct Subtable<'a> {
    first: u16,
    last: u16,
    image_format: u16,
    base: usize,
    index: LocationIndex<'a>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GlyphBitmap<'a> {
    bytes: &'a [u8],
    image_format: u16,
    shared_metrics: Option<[u8; 8]>,
}
impl Subtable<'_> {
    fn glyph<'a>(&self, gid: u16, ebdt: &'a [u8]) -> Option<GlyphBitmap<'a>> {
        if gid < self.first || gid > self.last {
            return None;
        }
        let index = usize::from(gid - self.first);
        let (relative, len, shared_metrics) = match &self.index {
            LocationIndex::Offsets32(offsets) => (
                usize::try_from(u32::from_be_bytes(*offsets.get(index)?)).ok()?,
                usize::try_from(
                    u32::from_be_bytes(*offsets.get(index + 1)?)
                        .checked_sub(u32::from_be_bytes(offsets[index]))?,
                )
                .ok()?,
                None,
            ),
            LocationIndex::Offsets16(offsets) => (
                usize::from(u16::from_be_bytes(*offsets.get(index)?)),
                usize::from(
                    u16::from_be_bytes(*offsets.get(index + 1)?)
                        .checked_sub(u16::from_be_bytes(offsets[index]))?,
                ),
                None,
            ),
            LocationIndex::Fixed { len, metrics } => {
                (index.checked_mul(*len)?, *len, Some(*metrics))
            }
            LocationIndex::SparseOffsets16(pairs) => {
                let place = pairs[..pairs.len().checked_sub(1)?]
                    .binary_search_by_key(&gid, |row| pair_gid(*row))
                    .ok()?;
                (
                    usize::from(pair_offset(pairs[place])),
                    usize::from(
                        pair_offset(pairs[place + 1]).checked_sub(pair_offset(pairs[place]))?,
                    ),
                    None,
                )
            }
            LocationIndex::SparseFixed { len, metrics, gids } => {
                let place = gids.binary_search(&gid.to_be_bytes()).ok()?;
                (place.checked_mul(*len)?, *len, Some(*metrics))
            }
        };
        // A zero-length variable-offset record means no bitmap. A zero-sized
        // fixed-metrics glyph still has meaningful EBLC metrics and must be
        // preserved with a legal format-2 index record.
        if len == 0 && shared_metrics.is_none() {
            return None;
        }
        let offset = self.base.checked_add(relative)?;
        Some(GlyphBitmap {
            bytes: checked_slice(ebdt, offset, len)?,
            image_format: self.image_format,
            shared_metrics,
        })
    }
}
const fn pair_gid(row: [u8; 4]) -> u16 {
    u16::from_be_bytes([row[0], row[1]])
}

const fn pair_offset(row: [u8; 4]) -> u16 {
    u16::from_be_bytes([row[2], row[3]])
}

struct Strike<'a> {
    record: [u8; 48],
    region: StrikeRegion,
    subtables: Rc<[Subtable<'a>]>,
}
impl Strike<'_> {
    fn glyph<'a>(&self, gid: u16, ebdt: &'a [u8]) -> Option<GlyphBitmap<'a>> {
        let index = self.subtables.partition_point(|entry| entry.last < gid);
        self.subtables.get(index)?.glyph(gid, ebdt)
    }
}
fn parse_variable_offsets<'a>(
    eblc: &'a [u8],
    ebdt: &[u8],
    base: usize,
    count: usize,
    fmt: u16,
) -> Option<LocationIndex<'a>> {
    let count = count.checked_add(1)?;
    if fmt == 1 {
        let (values, _) = checked_slice(eblc, 8, count.checked_mul(4)?)?.as_chunks::<4>();
        if !values.windows(2).all(|pair| pair[0] <= pair[1]) {
            return None;
        }
        checked_slice(
            ebdt,
            base,
            usize::try_from(u32::from_be_bytes(*values.last()?)).ok()?,
        )?;
        Some(LocationIndex::Offsets32(values))
    } else {
        let (values, _) = checked_slice(eblc, 8, count.checked_mul(2)?)?.as_chunks::<2>();
        if !values.windows(2).all(|pair| pair[0] <= pair[1]) {
            return None;
        }
        checked_slice(ebdt, base, usize::from(u16::from_be_bytes(*values.last()?)))?;
        Some(LocationIndex::Offsets16(values))
    }
}

fn parse_subtable<'a>(eblc: &'a [u8], ebdt: &[u8], first: u16, last: u16) -> Option<Subtable<'a>> {
    let fmt = u16_at(eblc, 0)?;
    let image_format = u16_at(eblc, 2)?;
    let base = usize::try_from(u32_at(eblc, 4)?).ok()?;
    if base < 4 || first > last || !matches!(image_format, 1 | 2 | 5 | 6 | 7 | 8 | 9) {
        return None;
    }
    // Shared metrics belong to image format 5 and index formats 2/5.
    if (matches!(fmt, 2 | 5) && image_format != 5)
        || (matches!(fmt, 1 | 3 | 4) && image_format == 5)
    {
        return None;
    }
    let count = usize::from(last - first) + 1;
    let index = match fmt {
        1 | 3 => parse_variable_offsets(eblc, ebdt, base, count, fmt)?,
        2 => {
            let len = usize::try_from(u32_at(eblc, 8)?).ok()?;
            let metrics = checked_slice(eblc, 12, 8)?.try_into().ok()?;
            checked_slice(ebdt, base, count.checked_mul(len)?)?;
            LocationIndex::Fixed { len, metrics }
        }
        4 => {
            let n = usize::try_from(u32_at(eblc, 8)?).ok()?;
            if n == 0 || n > count {
                return None;
            }
            let (pairs, _) =
                checked_slice(eblc, 12, n.checked_add(1)?.checked_mul(4)?)?.as_chunks::<4>();
            if !pairs[..n]
                .iter()
                .all(|row| (first..=last).contains(&pair_gid(*row)))
                || !pairs[..n]
                    .windows(2)
                    .all(|v| pair_gid(v[0]) < pair_gid(v[1]))
                || !pairs
                    .windows(2)
                    .all(|v| pair_offset(v[0]) <= pair_offset(v[1]))
            {
                return None;
            }
            checked_slice(ebdt, base, usize::from(pair_offset(*pairs.last()?)))?;
            LocationIndex::SparseOffsets16(pairs)
        }
        5 => {
            let len = usize::try_from(u32_at(eblc, 8)?).ok()?;
            let metrics = checked_slice(eblc, 12, 8)?.try_into().ok()?;
            let n = usize::try_from(u32_at(eblc, 20)?).ok()?;
            if n == 0 || n > count {
                return None;
            }
            let (gids, _) = checked_slice(eblc, 24, n.checked_mul(2)?)?.as_chunks::<2>();
            if !gids
                .iter()
                .all(|gid| (first..=last).contains(&u16::from_be_bytes(*gid)))
                || !gids.windows(2).all(|v| v[0] < v[1])
            {
                return None;
            }
            checked_slice(ebdt, base, n.checked_mul(len)?)?;
            LocationIndex::SparseFixed { len, metrics, gids }
        }
        _ => return None,
    };
    Some(Subtable {
        first,
        last,
        image_format,
        base,
        index,
    })
}

/// The byte region of an index array plus its subtables. Identical strike
/// locations may be shared; partial overlaps or conflicting interpretations
/// of the same region are not valid independent index arrays.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct StrikeRegion {
    start: usize,
    end: usize,
    count: usize,
}

impl StrikeRegion {
    fn read(record: &[u8; 48], table_len: usize, header_end: usize) -> Option<Self> {
        let start = usize::try_from(u32_at(record, 0)?).ok()?;
        let total = usize::try_from(u32_at(record, 4)?).ok()?;
        let count = usize::try_from(u32_at(record, 8)?).ok()?;
        let end = start.checked_add(total)?;
        if start < header_end || end > table_len || count.checked_mul(8)? > total {
            return None;
        }
        Some(Self { start, end, count })
    }
}

fn parse_strike_region<'a>(
    region: StrikeRegion,
    eblc: &'a [u8],
    ebdt: &[u8],
    num_glyphs: u16,
) -> Option<Rc<[Subtable<'a>]>> {
    let bytes = eblc.get(region.start..region.end)?;
    let array_len = region.count.checked_mul(8)?;
    let (rows, _) = bytes.get(..array_len)?.as_chunks::<8>();
    let mut offsets = BTreeSet::new();
    let mut previous = None;
    for row in rows {
        let first = u16_at(row, 0)?;
        let last = u16_at(row, 2)?;
        let offset = usize::try_from(u32_at(row, 4)?).ok()?;
        if first > last
            || last >= num_glyphs
            || previous.is_some_and(|prev| first <= prev)
            || offset < array_len
            || offset >= bytes.len()
        {
            return None;
        }
        offsets.insert(offset);
        previous = Some(last);
    }
    let mut subtables = Vec::with_capacity(rows.len());
    for row in rows {
        let offset = usize::try_from(u32_at(row, 4)?).ok()?;
        let end = offsets
            .range((
                std::ops::Bound::Excluded(offset),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .copied()
            .unwrap_or(bytes.len());
        subtables.push(parse_subtable(
            bytes.get(offset..end)?,
            ebdt,
            u16_at(row, 0)?,
            u16_at(row, 2)?,
        )?);
    }
    Some(subtables.into())
}

fn parse_strikes<'a>(eblc: &'a [u8], ebdt: &[u8], num_glyphs: u16) -> Option<Vec<Strike<'a>>> {
    if u32_at(eblc, 0)? != 0x0002_0000 || u32_at(ebdt, 0)? != 0x0002_0000 {
        return None;
    }
    let n = usize::try_from(u32_at(eblc, 4)?).ok()?;
    let header_end = 8_usize.checked_add(n.checked_mul(48)?)?;
    let (records, _) = eblc.get(8..header_end)?.as_chunks::<48>();
    let regions: Vec<_> = records
        .iter()
        .map(|record| StrikeRegion::read(record, eblc.len(), header_end))
        .collect::<Option<_>>()?;
    let distinct: BTreeSet<_> = regions
        .iter()
        .copied()
        .filter(|region| region.start != region.end)
        .collect();
    let mut previous_end = header_end;
    for region in distinct {
        if region.start < previous_end {
            return None;
        }
        previous_end = region.end;
    }
    let mut shared = BTreeMap::<StrikeRegion, Rc<[Subtable<'a>]>>::new();
    let mut strikes = Vec::with_capacity(records.len());
    for (&record, region) in records.iter().zip(regions) {
        let subtables = match shared.entry(region) {
            std::collections::btree_map::Entry::Occupied(entry) => Rc::clone(entry.get()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let parsed = parse_strike_region(region, eblc, ebdt, num_glyphs)?;
                entry.insert(Rc::clone(&parsed));
                parsed
            }
        };
        strikes.push(Strike {
            record,
            region,
            subtables,
        });
    }
    Some(strikes)
}

fn composite_components(glyph: GlyphBitmap<'_>) -> Option<&[[u8; 4]]> {
    match glyph.image_format {
        1 | 2 => {
            checked_slice(glyph.bytes, 0, 5)?;
            Some(&[])
        }
        5 => {
            glyph.shared_metrics?;
            Some(&[])
        }
        6 | 7 => {
            checked_slice(glyph.bytes, 0, 8)?;
            Some(&[])
        }
        8 | 9 => {
            let header = if glyph.image_format == 8 { 8 } else { 10 };
            let count = usize::from(u16_at(glyph.bytes, header - 2)?);
            let bytes = glyph.bytes.get(header..)?;
            if bytes.len() != count.checked_mul(4)? {
                return None;
            }
            Some(bytes.as_chunks::<4>().0)
        }
        _ => None,
    }
}

/// Compute a strike's live dependency closure. Traverse one borrowed
/// component at a time; even deep composites cannot build a pending queue
/// proportional to the product of depth and branching factor. Reject
/// cycles/missing dependencies and unprofitable expansion before copying data.
fn required_bitmaps<'a>(
    strike: &Strike<'_>,
    ebdt: &'a [u8],
    live: &BTreeSet<u16>,
    mut remaining: usize,
) -> Option<BTreeMap<u16, GlyphBitmap<'a>>> {
    enum Task<'a> {
        Visit(u16, GlyphBitmap<'a>),
        Components(u16, GlyphBitmap<'a>, &'a [[u8; 4]]),
    }
    let mut finished = BTreeMap::new();
    let mut active = BTreeSet::new();
    let mut pending = Vec::new();
    // A strike need not contain most of the font's live glyphs. Intersect
    // sorted ranges instead of looking up every glyph in every strike.
    for gid in strike
        .subtables
        .iter()
        .flat_map(|sub| live.range(sub.first..=sub.last).copied())
    {
        let Some(glyph) = strike.glyph(gid, ebdt) else {
            continue;
        };
        pending.push(Task::Visit(gid, glyph));
        while let Some(task) = pending.pop() {
            match task {
                Task::Visit(gid, glyph) => {
                    if finished.contains_key(&gid) {
                        continue;
                    }
                    if !active.insert(gid) {
                        return None;
                    }
                    // Both singleton index formats and the array row have
                    // four-byte-aligned lengths.
                    let index_bytes = if glyph.shared_metrics.is_some() {
                        20
                    } else {
                        16
                    };
                    remaining = remaining
                        .checked_sub(8 + index_bytes)?
                        .checked_sub(glyph.bytes.len())?;
                    pending.push(Task::Components(gid, glyph, composite_components(glyph)?));
                }
                Task::Components(gid, glyph, components) => {
                    if let Some((head, tail)) = components.split_first() {
                        let dependency = pair_gid(*head);
                        pending.push(Task::Components(gid, glyph, tail));
                        pending.push(Task::Visit(dependency, strike.glyph(dependency, ebdt)?));
                    } else {
                        active.remove(&gid);
                        finished.insert(gid, glyph);
                    }
                }
            }
        }
    }
    Some(finished)
}

#[derive(Clone, Copy)]
struct RebuiltLocation {
    start: usize,
    size: usize,
    count: usize,
    first: u16,
    last: u16,
}

impl RebuiltLocation {
    fn install(self, record: &mut [u8]) -> Option<()> {
        put32(record, 0, usize32(self.start)?)?;
        put32(record, 4, usize32(self.size)?)?;
        put32(record, 8, usize32(self.count)?)?;
        put16(record, 40, self.first)?;
        put16(record, 42, self.last)
    }
}

fn write_strike_location(
    new_eblc: &mut Vec<u8>,
    new_ebdt: &mut Vec<u8>,
    glyphs: &BTreeMap<u16, GlyphBitmap<'_>>,
) -> Option<RebuiltLocation> {
    let array_start = new_eblc.len();
    let records_len = glyphs.len().checked_mul(8)?;
    new_eblc.resize(array_start.checked_add(records_len)?, 0);
    for (i, (&gid, glyph)) in glyphs.iter().enumerate() {
        let sub_offset = new_eblc.len().checked_sub(array_start)?;
        let arr_offset = array_start.checked_add(i.checked_mul(8)?)?;
        put16(new_eblc, arr_offset, gid)?;
        put16(new_eblc, arr_offset + 2, gid)?;
        put32(new_eblc, arr_offset + 4, usize32(sub_offset)?)?;
        let out_format = if glyph.shared_metrics.is_some() { 2 } else { 1 };
        push16(new_eblc, out_format);
        push16(new_eblc, glyph.image_format);
        push32(new_eblc, usize32(new_ebdt.len())?);
        if let Some(metrics) = glyph.shared_metrics {
            push32(new_eblc, usize32(glyph.bytes.len())?);
            new_eblc.extend_from_slice(&metrics);
        } else {
            push32(new_eblc, 0);
            push32(new_eblc, usize32(glyph.bytes.len())?);
        }
        new_ebdt.extend_from_slice(glyph.bytes);
    }
    Some(RebuiltLocation {
        start: array_start,
        size: new_eblc.len().checked_sub(array_start)?,
        count: glyphs.len(),
        first: glyphs.first_key_value().map_or(0, |(&gid, _)| gid),
        last: glyphs.last_key_value().map_or(0, |(&gid, _)| gid),
    })
}

fn rebuild_strikes(
    eblc: &[u8],
    ebdt: &[u8],
    strikes: &[Strike<'_>],
    live: &BTreeSet<u16>,
    max_bytes: usize,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let header_len = 8_usize.checked_add(strikes.len().checked_mul(48)?)?;
    if header_len.checked_add(4)? > max_bytes {
        return None;
    }
    let mut new_eblc = eblc[..8].to_vec();
    new_eblc.resize(header_len, 0);
    let mut new_ebdt = ebdt[..4].to_vec();
    let mut locations = BTreeMap::new();
    for (strike_number, strike) in strikes.iter().enumerate() {
        let location = match locations.entry(strike.region) {
            std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let remaining = max_bytes
                    .checked_sub(new_eblc.len())?
                    .checked_sub(new_ebdt.len())?;
                let glyphs = required_bitmaps(strike, ebdt, live, remaining)?;
                let location = write_strike_location(&mut new_eblc, &mut new_ebdt, &glyphs)?;
                entry.insert(location);
                location
            }
        };
        // Preserve each strike's ppem, bit depth and metrics, even when
        // different strikes share one exact index region or become empty.
        let record_offset = 8 + strike_number * 48;
        let record = new_eblc.get_mut(record_offset..record_offset + 48)?;
        record.copy_from_slice(&strike.record);
        location.install(record)?;
    }
    Some((new_eblc, new_ebdt))
}
/// Retains bitmaps for all PDF-proven live GIDs (plus composite components)
/// with unchanged GID addressing, metrics, ppem, and image data. The caller
/// applies the strict final *encoded* size gate and handles PDF ownership.
pub fn subset_embedded_bitmaps(
    bytes: &[u8],
    used_gids: &BTreeSet<u16>,
) -> Option<(Vec<u8>, usize)> {
    let font = FontRef::new(bytes).ok()?;
    crate::font_subset::validated_tables(&font)?;
    let eblc = font.data_for_tag(EBLC)?;
    let eblc = eblc.as_bytes();
    let ebdt = font.data_for_tag(EBDT)?;
    let ebdt = ebdt.as_bytes();
    let glyph_count = font.maxp().ok()?.num_glyphs();
    let mut live = used_gids.clone();
    live.insert(0);
    if live.iter().any(|&gid| gid >= glyph_count) {
        return None;
    }
    let strikes = parse_strikes(eblc, ebdt, glyph_count)?;
    let max_bytes = eblc.len().checked_add(ebdt.len())?.checked_sub(1)?;
    let (new_eblc, new_ebdt) = rebuild_strikes(eblc, ebdt, &strikes, &live, max_bytes)?;
    let result =
        crate::font_subset::replace_font_tables(bytes, [(EBLC, new_eblc), (EBDT, new_ebdt)])?;
    let output = FontRef::new(&result).ok()?;
    let out_eblc = output.data_for_tag(EBLC)?;
    let out_eblc = out_eblc.as_bytes();
    let out_ebdt = output.data_for_tag(EBDT)?;
    let out_ebdt = out_ebdt.as_bytes();
    let new_strikes = parse_strikes(out_eblc, out_ebdt, glyph_count)?;
    if new_strikes.len() != strikes.len() {
        return None;
    }
    let mut verified = BTreeSet::new();
    for (original, reduced) in strikes.iter().zip(&new_strikes) {
        if original.record[12..40] != reduced.record[12..40]
            || original.record[44..48] != reduced.record[44..48]
        {
            return None;
        }
        if verified.insert((original.region, reduced.region)) {
            let keep = required_bitmaps(original, ebdt, &live, max_bytes)?;
            for (gid, glyph) in keep {
                if Some(glyph) != reduced.glyph(gid, out_ebdt) {
                    return None;
                }
            }
        }
    }
    let removed_bytes = eblc.len() + ebdt.len() - (out_eblc.len() + out_ebdt.len());
    Some((result, removed_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use write_fonts::FontBuilder;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn font_from_tables(eblc: Vec<u8>, ebdt: Vec<u8>) -> Vec<u8> {
        let mut builder = FontBuilder::new();
        let mut maxp = vec![0_u8; 32];
        maxp[..6].copy_from_slice(&[0, 1, 0, 0, 0, 4]);
        builder.add_raw(Tag::new(b"maxp"), maxp);
        builder.add_raw(EBLC, eblc);
        builder.add_raw(EBDT, ebdt);
        builder.build()
    }

    fn image_data(image_format: u16, marker: u8) -> Vec<u8> {
        // Three bitmaps with actual ink. Correct 80x80 1-bit pixels require
        // 800 bytes; a glyph with 8-byte metrics precedes the pixel data.
        let mut result = match image_format {
            1 | 2 => vec![80, 80, 0, 0, 80],
            6 | 7 => vec![80, 80, 0, 0, 80, 0, 0, 80],
            5 => Vec::new(),
            8 => vec![80, 80, 0, 0, 80, 0, 0, 1, 0, 1, 0, 0],
            9 => vec![80, 80, 0, 0, 80, 0, 0, 80, 0, 1, 0, 1, 0, 0],
            _ => unreachable!(),
        };
        if !matches!(image_format, 8 | 9) {
            result.extend(std::iter::repeat_n(marker, 800));
        }
        result
    }

    fn fixture(index_format: u16, image_format: u16) -> TestResult<(Vec<u8>, Vec<u8>)> {
        let mut images = [
            image_data(image_format, 0xf0),
            image_data(image_format, 0x0f),
            image_data(image_format, 0x55),
        ];
        if matches!(image_format, 8 | 9) {
            // gid1 is the leaf (zero components); gid2 references gid1.
            let header = if image_format == 8 { 8 } else { 10 };
            images[0].truncate(header);
            images[0][header - 2..header].copy_from_slice(&0u16.to_be_bytes());
        }
        let len = images[0].len();
        let offsets = [
            0,
            images[0].len(),
            images[0].len() + images[1].len(),
            images.iter().map(Vec::len).sum::<usize>(),
        ];
        let mut ebdt = vec![0, 2, 0, 0];
        for b in &images {
            ebdt.extend_from_slice(b);
        }
        let mut table = Vec::new();
        push16(&mut table, index_format);
        push16(&mut table, image_format);
        push32(&mut table, 4);
        match index_format {
            1 => {
                for x in offsets {
                    push32(&mut table, u32::try_from(x)?);
                }
            }
            3 => {
                for x in offsets {
                    push16(&mut table, u16::try_from(x)?);
                }
            }
            2 => {
                push32(
                    &mut table,
                    usize32(len).ok_or("bitmap test fixture offset exceeds u32")?,
                );
                table.extend([80, 80, 0, 0, 80, 0, 0, 80]);
            }
            4 => {
                push32(&mut table, 3);
                for (gid, offset) in [
                    (1, offsets[0]),
                    (2, offsets[1]),
                    (3, offsets[2]),
                    (u16::MAX, offsets[3]),
                ] {
                    push16(&mut table, gid);
                    push16(&mut table, u16::try_from(offset)?);
                }
            }
            5 => {
                push32(
                    &mut table,
                    usize32(len).ok_or("bitmap test fixture offset exceeds u32")?,
                );
                table.extend([80, 80, 0, 0, 80, 0, 0, 80]);
                push32(&mut table, 3);
                for gid in [1, 2, 3] {
                    push16(&mut table, gid);
                }
            }
            _ => unreachable!(),
        }
        align4(&mut table);
        let array_start = 8 + 48;
        let mut eblc = vec![0, 2, 0, 0];
        push32(&mut eblc, 1);
        let mut rec = [0_u8; 48];
        put32(
            &mut rec,
            0,
            usize32(array_start).ok_or("bitmap test fixture offset exceeds u32")?,
        )
        .ok_or("bitmap fixture or parse failed")?;
        put32(
            &mut rec,
            4,
            usize32(8 + table.len()).ok_or("bitmap test fixture offset exceeds u32")?,
        )
        .ok_or("bitmap fixture or parse failed")?;
        put32(&mut rec, 8, 1).ok_or("bitmap fixture or parse failed")?;
        put16(&mut rec, 40, 1).ok_or("bitmap fixture or parse failed")?;
        put16(&mut rec, 42, 3).ok_or("bitmap fixture or parse failed")?;
        rec[44..48].copy_from_slice(&[12, 12, 1, 1]);
        eblc.extend_from_slice(&rec);
        push16(&mut eblc, 1);
        push16(&mut eblc, 3);
        push32(&mut eblc, 8);
        eblc.extend(table);
        Ok((eblc, ebdt))
    }

    #[test]
    fn round_trip_all_five_index_formats_with_live_ink_and_orig_gids() -> TestResult {
        for (index_fmt, image_fmt) in [(1, 7), (2, 5), (3, 6), (4, 1), (5, 5)] {
            let (eblc, ebdt) = fixture(index_fmt, image_fmt)?;
            let source = parse_strikes(&eblc, &ebdt, 4).ok_or("bitmap fixture or parse failed")?;
            let used = BTreeSet::from([2]);
            let (new_eblc, new_ebdt) = rebuild_strikes(&eblc, &ebdt, &source, &used, usize::MAX)
                .ok_or("bitmap fixture or parse failed")?;
            let new =
                parse_strikes(&new_eblc, &new_ebdt, 4).ok_or("bitmap fixture or parse failed")?;
            assert_eq!(new[0].glyph(2, &new_ebdt), source[0].glyph(2, &ebdt));
            assert!(new[0].glyph(1, &new_ebdt).is_none(), "{index_fmt}");
            assert!(new[0].glyph(3, &new_ebdt).is_none(), "{index_fmt}");
            assert_eq!(new_eblc[8 + 44], 12);
            let original_font = font_from_tables(eblc, ebdt);
            let subset = subset_embedded_bitmaps(&original_font, &used);
            assert!(subset.is_some(), "index {index_fmt} must be profitable");
            let (out, _) = subset.ok_or("bitmap fixture or parse failed")?;
            let parsed = FontRef::new(&out)?;
            assert!(parsed.maxp().is_ok());
            let out_ebdt = parsed
                .data_for_tag(EBDT)
                .ok_or("bitmap fixture or parse failed")?;
            let out_eblc = parsed
                .data_for_tag(EBLC)
                .ok_or("bitmap fixture or parse failed")?;
            let after = parse_strikes(out_eblc.as_bytes(), out_ebdt.as_bytes(), 4)
                .ok_or("bitmap fixture or parse failed")?;
            assert_eq!(
                after[0]
                    .glyph(2, out_ebdt.as_bytes())
                    .ok_or("bitmap fixture or parse failed")?
                    .bytes
                    .len(),
                len_for(image_fmt)
            );
        }
        Ok(())
    }

    fn len_for(image_fmt: u16) -> usize {
        match image_fmt {
            5 => 800,
            1 | 2 => 805,
            6 | 7 => 808,
            _ => unreachable!(),
        }
    }

    #[test]
    fn composite_bitmaps_keep_recursive_components_and_reject_cycles() -> TestResult {
        for (fmt, index_fmt) in [(8, 1), (9, 4)] {
            let (eblc, mut ebdt) = fixture(index_fmt, fmt)?;
            // img format 8/9 uses gid2 as a composite of gid1, and gid3 is
            // irrelevant. The raw component bytes survive without remapping.
            let original =
                parse_strikes(&eblc, &ebdt, 4).ok_or("bitmap fixture or parse failed")?;
            let keep = BTreeSet::from([2]);
            let (new_eblc, new_ebdt) = rebuild_strikes(&eblc, &ebdt, &original, &keep, usize::MAX)
                .ok_or("bitmap fixture or parse failed")?;
            let result =
                parse_strikes(&new_eblc, &new_ebdt, 4).ok_or("bitmap fixture or parse failed")?;
            for gid in [1, 2] {
                assert_eq!(
                    result[0].glyph(gid, &new_ebdt),
                    original[0].glyph(gid, &ebdt)
                );
            }
            assert!(result[0].glyph(3, &new_ebdt).is_none());
            // Make gid2 reference itself, creating a cyclic bitmap.
            let composite = original[0]
                .glyph(2, &ebdt)
                .ok_or("bitmap fixture or parse failed")?;
            let offset = composite.bytes.as_ptr() as usize - ebdt.as_ptr() as usize;
            let header = if fmt == 8 { 8 } else { 10 };
            ebdt[offset + header..offset + header + 2].copy_from_slice(&2u16.to_be_bytes());
            let source = parse_strikes(&eblc, &ebdt, 4).ok_or("bitmap fixture or parse failed")?;
            assert!(rebuild_strikes(&eblc, &ebdt, &source, &keep, usize::MAX).is_none());
        }
        Ok(())
    }

    #[test]
    fn zero_length_shared_metrics_are_still_a_present_glyph() -> TestResult {
        let (mut eblc, ebdt) = fixture(2, 5)?;
        // The three indexed glyphs have zero image bytes but retain shared
        // advances/bearings in EBLC. This is distinct from a missing glyph.
        put32(&mut eblc, 8 + 48 + 8 + 8, 0).ok_or("bitmap fixture or parse failed")?;
        let src = parse_strikes(&eblc, &ebdt, 4).ok_or("bitmap fixture or parse failed")?;
        let metrics = src[0]
            .glyph(2, &ebdt)
            .ok_or("bitmap fixture or parse failed")?
            .shared_metrics
            .ok_or("bitmap fixture or parse failed")?;
        let (new_eblc, new_ebdt) =
            rebuild_strikes(&eblc, &ebdt, &src, &BTreeSet::from([2]), usize::MAX)
                .ok_or("bitmap fixture or parse failed")?;
        let dst = parse_strikes(&new_eblc, &new_ebdt, 4).ok_or("bitmap fixture or parse failed")?;
        let glyph = dst[0]
            .glyph(2, &new_ebdt)
            .ok_or("bitmap fixture or parse failed")?;
        assert_eq!(glyph.bytes.len(), 0);
        assert_eq!(glyph.shared_metrics, Some(metrics));
        assert!(dst[0].glyph(1, &new_ebdt).is_none());
        Ok(())
    }

    #[test]
    fn bitmap_reconstruction_rejects_malformed_unrelated_tables() -> TestResult {
        let (eblc, ebdt) = fixture(1, 7)?;
        let mut font = font_from_tables(eblc, ebdt);
        let used = BTreeSet::from([2]);
        assert!(subset_embedded_bitmaps(&font, &used).is_some());
        // Append an unrelated table through the normal builder, then corrupt
        // only its offset. The bitmap tables remain readable.
        let mut builder = FontBuilder::new();
        builder.copy_missing_tables(FontRef::new(&font)?);
        builder.add_raw(Tag::new(b"name"), b"other table".as_slice());
        font = builder.build();
        let count = usize::from(u16_at(&font, 4).ok_or("table count")?);
        let record = (0..count)
            .map(|index| 12 + index * 16)
            .find(|&offset| font.get(offset..offset + 4) == Some(b"name"))
            .ok_or("name table")?;
        assert!(subset_embedded_bitmaps(&font, &used).is_some());
        put32(&mut font, record + 8, u32::MAX).ok_or("table offset")?;
        assert!(subset_embedded_bitmaps(&font, &used).is_none());
        Ok(())
    }

    #[test]
    fn shared_strike_locations_preserve_each_size_and_live_bitmap_without_expansion() -> TestResult
    {
        use write_fonts::{
            read::tables::bitmap::{BitmapContent, BitmapMetrics},
            types::GlyphId,
        };
        let (source, ebdt) = fixture(1, 7)?;
        let mut eblc = source[..8].to_vec();
        put32(&mut eblc, 4, 2).ok_or("strike count")?;
        let mut first: [u8; 48] = source[8..56].try_into()?;
        put32(&mut first, 0, 104).ok_or("index offset")?;
        let mut second = first;
        second[44..46].copy_from_slice(&[24, 24]);
        eblc.extend_from_slice(&first);
        eblc.extend_from_slice(&second);
        eblc.extend_from_slice(&source[56..]);
        let original = font_from_tables(eblc, ebdt);
        let (output, _) =
            subset_embedded_bitmaps(&original, &BTreeSet::from([2])).ok_or("subset")?;
        let font = FontRef::new(&output)?;
        let eblc = font.eblc()?;
        let ebdt = font.ebdt()?;
        assert_eq!(eblc.bitmap_sizes().len(), 2);
        for (size, ppem) in eblc.bitmap_sizes().iter().zip([12, 24]) {
            assert_eq!(size.ppem_x(), ppem);
            assert_eq!(size.ppem_y(), ppem);
            let location = size.location(eblc.offset_data(), GlyphId::new(2))?;
            let bitmap = ebdt.data(&location)?;
            let BitmapContent::Data(_, pixels) = bitmap.content else {
                return Err("not a bitmap".into());
            };
            let BitmapMetrics::Big(metrics) = bitmap.metrics else {
                return Err("not big metrics".into());
            };
            assert_eq!(
                (metrics.width(), metrics.height(), metrics.hori_advance()),
                (80, 80, 80)
            );
            assert_eq!(pixels, &[0x0f; 800]);
            assert!(size.location(eblc.offset_data(), GlyphId::new(1)).is_err());
        }
        // Only one retained 808-byte bitmap, even with two size records.
        assert_eq!(font.data_for_tag(EBDT).ok_or("EBDT")?.len(), 812);
        Ok(())
    }

    #[test]
    fn index_subtable_cannot_borrow_offsets_from_its_neighbor() -> TestResult {
        let (mut eblc, ebdt) = fixture(1, 7)?;
        eblc.truncate(56);
        put32(&mut eblc, 16, 2).ok_or("subtable count")?;
        // GID 1 claims a format-3 offset pair but contains only its first
        // offset. The next valid format-1 header used to supply the missing
        // second offset, letting an unrelated live GID be rewritten.
        push16(&mut eblc, 1);
        push16(&mut eblc, 1);
        push32(&mut eblc, 16);
        push16(&mut eblc, 2);
        push16(&mut eblc, 3);
        push32(&mut eblc, 26);
        push16(&mut eblc, 3);
        push16(&mut eblc, 7);
        push32(&mut eblc, 4);
        push16(&mut eblc, 0);
        push16(&mut eblc, 1);
        push16(&mut eblc, 7);
        push32(&mut eblc, 812);
        for offset in [0, 808, 1616] {
            push32(&mut eblc, offset);
        }
        let size = usize32(eblc.len() - 56).ok_or("index size")?;
        put32(&mut eblc, 12, size).ok_or("index size field")?;
        let malformed = font_from_tables(eblc, ebdt);
        assert!(subset_embedded_bitmaps(&malformed, &BTreeSet::from([2])).is_none());
        Ok(())
    }

    #[test]
    fn index_array_cannot_extend_past_strike_region() -> TestResult {
        let (mut eblc, ebdt) = fixture(1, 7)?;
        put32(&mut eblc, 12, 7).ok_or("index size")?;
        assert!(
            subset_embedded_bitmaps(&font_from_tables(eblc, ebdt), &BTreeSet::from([2])).is_none()
        );
        Ok(())
    }

    #[test]
    fn truncated_offsets_and_unknown_formats_reject_whole_font() -> TestResult {
        let (mut eblc, ebdt) = fixture(1, 7)?;
        let table = 8 + 48 + 8;
        put32(&mut eblc, table + 8 + 3 * 4, u32::MAX).ok_or("bitmap fixture or parse failed")?;
        assert!(parse_strikes(&eblc, &ebdt, 4).is_none());
        let (mut eblc, ebdt) = fixture(3, 7)?;
        put16(&mut eblc, 8 + 48 + 8 + 2, 3).ok_or("bitmap fixture or parse failed")?;
        assert!(parse_strikes(&eblc, &ebdt, 4).is_none());
        let (mut eblc, ebdt) = fixture(1, 7)?;
        put16(&mut eblc, 8 + 48 + 8 + 2, 4).ok_or("bitmap fixture or parse failed")?; // image format 4 unsupported
        assert!(parse_strikes(&eblc, &ebdt, 4).is_none());
        Ok(())
    }
}

use std::ops::Range;

/// Byte-exact APP/COM locations. Entropy-coded bytes never enter this inventory.
pub struct MetadataSegment {
    pub code: u8,
    pub range: Range<usize>,
    pub after_scan: bool,
}

pub struct JpegMetadata {
    pub segments: Vec<MetadataSegment>,
    pub eoi: Range<usize>,
}

/// Find the next non-entropy marker. Stuffed bytes, restart markers,
/// fill bytes and TEM are part of the scan, not metadata.
fn next_scan_marker(data: &[u8], mut position: usize) -> Option<usize> {
    loop {
        position += data
            .get(position..)?
            .iter()
            .position(|&byte| byte == 0xff)?;
        let start = position;
        while data.get(position) == Some(&0xff) {
            position += 1;
        }
        match *data.get(position)? {
            0x00 | 0x01 | 0xd0..=0xd7 => position += 1,
            _ => return Some(start),
        }
    }
}

/// Validate marker boundaries all the way to EOI, including progressive
/// and other multi-scan JPEGs. Bytes after EOI are outside the marker stream.
pub fn jpeg_metadata(data: &[u8]) -> Option<JpegMetadata> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut position = 2;
    let mut segments = Vec::new();
    let mut after_scan = false;
    loop {
        let start = position;
        if data.get(position) != Some(&0xff) {
            return None;
        }
        while data.get(position) == Some(&0xff) {
            position += 1;
        }
        let code = *data.get(position)?;
        position += 1;
        match code {
            0x00 | 0xd8 => return None,
            0xd9 => {
                return Some(JpegMetadata {
                    segments,
                    eoi: start..position,
                });
            }
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes(
            data.get(position..position.checked_add(2)?)?
                .try_into()
                .ok()?,
        ));
        if length < 2 {
            return None;
        }
        let end = position.checked_add(length)?;
        data.get(position..end)?;
        if matches!(code, 0xe0..=0xef | 0xfe) {
            segments.push(MetadataSegment {
                code,
                range: start..end,
                after_scan,
            });
        }
        position = if code == 0xda {
            after_scan = true;
            next_scan_marker(data, end)?
        } else {
            end
        };
    }
}

/// Append the portions of a source range not covered by ordered marker spans.
pub fn append_excluding_markers<'a>(
    output: &mut Vec<u8>,
    data: &[u8],
    range: Range<usize>,
    removed: impl Iterator<Item = &'a MetadataSegment>,
) {
    let mut cursor = range.start;
    for marker in removed {
        output.extend_from_slice(&data[cursor..marker.range.start]);
        cursor = marker.range.end;
    }
    output.extend_from_slice(&data[cursor..range.end]);
}

/// APP1, APP13 and COM are the default privacy policy's metadata markers.
pub const fn is_private_metadata_marker(code: u8) -> bool {
    matches!(code, 0xe1 | 0xed | 0xfe)
}

/// Count structurally verified default-privacy markers, including between scans.
pub fn private_metadata_marker_count(data: &[u8]) -> usize {
    jpeg_metadata(data).map_or(0, |metadata| {
        metadata
            .segments
            .iter()
            .filter(|marker| is_private_metadata_marker(marker.code))
            .count()
    })
}

/// Strip metadata-only JPEG marker segments without touching quantized DCT
/// coefficients or entropy-coded scan data. Returns None when the input is not
/// a structurally recognizable JPEG or no bytes would be removed.
pub fn strip_jpeg_metadata(data: &[u8], aggressive: bool) -> Option<(Vec<u8>, usize)> {
    let metadata = jpeg_metadata(data)?;
    let removed = metadata.segments.iter().filter(|marker| {
        is_private_metadata_marker(marker.code)
            || (aggressive
                && matches!(marker.code, 0xe0..=0xef)
                && !matches!(marker.code, 0xe0 | 0xe2 | 0xee))
    });
    let count = removed
        .clone()
        .map(|marker| marker.range.len())
        .sum::<usize>();
    if count == 0 {
        return None;
    }
    let mut output = Vec::with_capacity(data.len() - count);
    append_excluding_markers(&mut output, data, 0..data.len(), removed);
    Some((output, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_exif_without_touching_scan() -> crate::Result<()> {
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe1, 0x00, 0x06, b'E', b'X', b'I', b'F', 0xff, 0xda, 0x00, 0x02,
            0x11, 0x22, 0xff, 0xd9,
        ];
        let Some((out, n)) = strip_jpeg_metadata(&jpeg, false) else {
            return Err(crate::Error::Invalid(
                "test JPEG should contain removable EXIF metadata".to_owned(),
            ));
        };
        assert_eq!(n, 8);
        assert_eq!(
            out,
            [0xff, 0xd8, 0xff, 0xda, 0x00, 0x02, 0x11, 0x22, 0xff, 0xd9]
        );
        Ok(())
    }
    #[test]
    fn strips_inter_scan_metadata_and_preserves_every_other_byte() -> crate::Result<()> {
        // Stuffed FF E1-looking entropy, restart and TEM markers, marker fill,
        // two scan headers, a table between them, and bytes following EOI.
        let first = [
            0xff, 0xd8, 0xff, 0xda, 0, 2, 0x12, 0xff, 0, 0xe1, 0xff, 0xd0, 0xff, 1, 0x34,
        ];
        let table = [0xff, 0xc4, 0, 4, 0xff, 0xe1];
        let second = [0xff, 0xda, 0, 2, 0x56, 0xff, 0, 0xfe];
        let end = [0xff, 0xd9, 0xaa, 0xff, 0xe1];
        let app = [0xff, 0xff, 0xe1, 0, 4, 0x61, 0x62];
        let comment = [0xff, 0xfe, 0, 3, 0x63];
        let original = [first.as_slice(), &app, &table, &second, &comment, &end].concat();
        let expected = [first.as_slice(), &table, &second, &end].concat();
        let (output, removed) = strip_jpeg_metadata(&original, false).ok_or_else(|| {
            crate::Error::Invalid("multi-scan JPEG marker stripping failed".to_owned())
        })?;
        assert_eq!(output, expected);
        assert_eq!(removed, app.len() + comment.len());
        assert!(strip_jpeg_metadata(&original[..original.len() - end.len()], false).is_none());
        Ok(())
    }

    #[test]
    fn progressive_jpeg_strip_keeps_decoded_pixels_and_exact_non_metadata_bytes()
    -> crate::Result<()> {
        use libjpeg_turbo_rs::{
            Encoder, PixelFormat,
            decode::boundary::{MarkerBoundary, find_first_sos, scan_next_boundary},
            decompress,
        };
        let pixels: Vec<u8> = (0u8..=255).cycle().take(32 * 32 * 3).collect();
        let generated = Encoder::new(&pixels, 32, 32, PixelFormat::Rgb)
            .progressive(true)
            .encode()
            .map_err(|error| crate::Error::Invalid(error.to_string()))?;
        let first = find_first_sos(&generated)
            .ok_or_else(|| crate::Error::Invalid("missing first scan".into()))?;
        let MarkerBoundary::Sos(second) = scan_next_boundary(&generated, first) else {
            return Err(crate::Error::Invalid("missing second scan".into()));
        };
        let second_start = generated[first..second]
            .windows(2)
            .rposition(|w| w == [0xff, 0xda])
            .map(|index| first + index)
            .ok_or_else(|| crate::Error::Invalid("missing second scan marker".into()))?;
        let comment = [0xff, 0xfe, 0, 5, b'a', b'b', b'c'];
        let source = [
            &generated[..second_start],
            &comment,
            &generated[second_start..],
        ]
        .concat();
        let (clean, removed) = strip_jpeg_metadata(&source, false)
            .ok_or_else(|| crate::Error::Invalid("progressive metadata not stripped".into()))?;
        assert_eq!(removed, comment.len());
        assert_eq!(clean, generated);
        let before =
            decompress(&source).map_err(|error| crate::Error::Invalid(error.to_string()))?;
        let after = decompress(&clean).map_err(|error| crate::Error::Invalid(error.to_string()))?;
        assert_eq!(before.data, after.data);

        // Entropy optimization changes scan organization, but must retain
        // markers seen after the first scan and opaque trailing bytes.
        let mut with_trailer = source;
        let trailer = b"opaque bytes after EOI";
        with_trailer.extend_from_slice(trailer);
        let optimized =
            crate::jpeg_optimize::optimized_jpeg_bytes(&with_trailer).ok_or_else(|| {
                crate::Error::Invalid("progressive entropy optimization failed".into())
            })?;
        assert!(optimized.ends_with(trailer));
        let metadata = jpeg_metadata(&optimized)
            .ok_or_else(|| crate::Error::Invalid("invalid optimized marker stream".into()))?;
        assert!(
            metadata
                .segments
                .iter()
                .any(|marker| marker.after_scan && optimized[marker.range.clone()] == comment)
        );
        let optimized_image =
            decompress(&optimized).map_err(|error| crate::Error::Invalid(error.to_string()))?;
        assert_eq!(optimized_image.data, before.data);
        Ok(())
    }
}

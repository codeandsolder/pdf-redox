use crate::{EditDocument, OwnedDictionary, OwnedObject, Result, StreamData};
use libjpeg_turbo_rs::{
    MarkerCopyMode, TransformOp, TransformOptions, transform_jpeg_with_options,
};

const MIN_JPEG_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JpegEntropyStats {
    pub streams_considered: usize,
    pub streams_optimized: usize,
    pub original_encoded_bytes: usize,
    pub optimized_encoded_bytes: usize,
}

impl JpegEntropyStats {
    pub(crate) const fn saved_bytes(self) -> usize {
        self.original_encoded_bytes
            .saturating_sub(self.optimized_encoded_bytes)
    }
}

fn jpeg_filter_config<'a>(
    document: &EditDocument,
    dictionary: &'a OwnedDictionary,
) -> Result<Option<crate::stream_codec::InlineFilterConfiguration<'a>>> {
    let Ok(config) = crate::stream_codec::InlineFilterConfiguration::from_dictionary(dictionary)
    else {
        return Ok(None);
    };
    let Some(subtype) = dictionary.get(b"Subtype".as_slice()) else {
        return Ok(None);
    };
    Ok(matches!(
        document.resolve_owned_value(subtype)?,
        Some(OwnedObject::Name(name)) if name == b"Image"
    )
    .then_some(config))
}

fn image_decode_params(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
) -> Result<Option<hayro_syntax::object::stream::ImageDecodeParams>> {
    use crate::source::{CurrentValue, NumericValue};
    let integer = |key: &[u8]| -> Result<Option<i64>> {
        let Some(value) = dictionary.get(key) else {
            return Ok(None);
        };
        let Some(value) = document.resolve_current_value(CurrentValue::Owned(value))? else {
            return Ok(None);
        };
        Ok(match value.number() {
            Some(NumericValue::Integer(value)) => Some(value),
            _ => None,
        })
    };
    let Some(width) = integer(b"Width")?
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
    else {
        return Ok(None);
    };
    let Some(height) = integer(b"Height")?
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
    else {
        return Ok(None);
    };
    Ok(Some(hayro_syntax::object::stream::ImageDecodeParams {
        width,
        height,
        bpc: integer(b"BitsPerComponent")?.and_then(|v| u8::try_from(v).ok()),
        // DCT determines component count from its frame. The standalone
        // comparison above also proves unchanged dimensions and pixel format.
        ..Default::default()
    }))
}

fn compatible_decode(data: &[u8]) -> Option<libjpeg_turbo_rs::Image> {
    libjpeg_turbo_rs::decompress(data).ok()
}

fn restore_source_app_com_markers(source: &[u8], transformed: &[u8]) -> Option<Vec<u8>> {
    use crate::jpeg::{append_excluding_markers, jpeg_metadata};
    let original = jpeg_metadata(source)?;
    let replacement = jpeg_metadata(transformed)?;
    let mut output = Vec::with_capacity(transformed.len());
    output.extend_from_slice(&source[..2]);
    for marker in original.segments.iter().filter(|marker| !marker.after_scan) {
        output.extend_from_slice(&source[marker.range.clone()]);
    }
    append_excluding_markers(
        &mut output,
        transformed,
        2..replacement.eoi.start,
        replacement.segments.iter(),
    );
    // Entropy optimization may collapse several scans into one. Keep late
    // metadata after the scan rather than turning it into header metadata.
    for marker in original.segments.iter().filter(|marker| marker.after_scan) {
        output.extend_from_slice(&source[marker.range.clone()]);
    }
    output.extend_from_slice(&transformed[replacement.eoi]);
    // Never silently discard source bytes beyond the JPEG EOI marker.
    output.extend_from_slice(&source[original.eoi.end..]);
    Some(output)
}

pub fn optimized_jpeg_bytes(data: &[u8]) -> Option<Vec<u8>> {
    let optimized = transform_jpeg_with_options(
        data,
        &TransformOptions {
            op: TransformOp::None,
            optimize: true,
            // The coefficient writer synthesizes JFIF APP0. Strip all of its
            // APP/COM output and restore the source marker sequence exactly below.
            copy_markers: MarkerCopyMode::None,
            ..Default::default()
        },
    )
    .ok()?;
    let optimized = restore_source_app_com_markers(data, &optimized)?;

    // The coefficient reader can accept streams rejected by the pixel decoder.
    // Require both JPEGs to decode to exactly the same pixels before considering
    // the rewrite.
    let before = compatible_decode(data)?;
    let after = compatible_decode(&optimized)?;
    (before.width == after.width
        && before.height == after.height
        && before.pixel_format == after.pixel_format
        && before.precision == after.precision
        && before.data == after.data)
        .then_some(optimized)
}

pub fn optimize_jpeg_entropy(
    document: &mut EditDocument,
    min_savings_bytes: usize,
    min_savings_percent: u8,
) -> Result<JpegEntropyStats> {
    let mut stats = JpegEntropyStats::default();
    for handle in document.reachable_streams_with_subtype(b"Image")? {
        let Some(object) = document.current_owned_object_cow(handle)? else {
            continue;
        };
        let OwnedObject::Stream { dictionary, data } = object.as_ref() else {
            continue;
        };
        let Some(config) = jpeg_filter_config(document, dictionary)? else {
            continue;
        };
        let raw = data.bytes(document.source())?;
        let original_len = raw.len();
        let Ok(Some(jpeg)) = config.dct_payload(document, raw) else {
            continue;
        };
        if jpeg.bytes.len() < MIN_JPEG_BYTES {
            continue;
        }
        stats.streams_considered += 1;

        let Some(optimized) = optimized_jpeg_bytes(jpeg.bytes.as_ref()) else {
            continue;
        };
        let saving = original_len.saturating_sub(optimized.len());
        if saving == 0
            || saving < min_savings_bytes
            || saving.saturating_mul(100)
                < original_len.saturating_mul(usize::from(min_savings_percent))
        {
            continue;
        }

        // A standalone JPEG decoder cannot certify the PDF-specific decode
        // path (including ColorTransform and repaired image dimensions).
        let Some(params) = image_decode_params(document, dictionary)? else {
            continue;
        };
        if !matches!(
            jpeg.image_decoding_matches(document, &optimized, &params),
            Ok(true)
        ) {
            continue;
        }

        let optimized_len = optimized.len();
        let replacement = jpeg.replacement_filters();
        // Drop the borrowed image before replacing its encoded payload.
        drop(object);
        let object = document.edit_handle(handle)?;
        if let OwnedObject::Stream { dictionary, data } = object {
            crate::stream_codec::install_replacement_filters(dictionary, replacement);
            *data = StreamData::Owned(optimized.into());
            stats.streams_optimized += 1;
            stats.original_encoded_bytes += original_len;
            stats.optimized_encoded_bytes += optimized_len;
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libjpeg_turbo_rs::{PixelFormat, Subsampling, compress, read_coefficients};

    fn source_app_com_markers(data: &[u8]) -> Option<Vec<&[u8]>> {
        Some(
            crate::jpeg::jpeg_metadata(data)?
                .segments
                .into_iter()
                .map(|marker| &data[marker.range])
                .collect(),
        )
    }

    #[test]
    fn jpeg_rewrite_excludes_all_external_file_stream_entries() -> crate::Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let mut dictionary = OwnedDictionary::new();
        dictionary.insert(b"Filter".to_vec(), OwnedObject::Name(b"DCTDecode".to_vec()));
        dictionary.insert(b"Subtype".to_vec(), OwnedObject::Name(b"Image".to_vec()));
        assert!(jpeg_filter_config(&document, &dictionary)?.is_some());
        for key in [b"F".as_slice(), b"FFilter", b"FDecodeParms"] {
            dictionary.insert(key.to_vec(), OwnedObject::String(b"remote.jpeg".to_vec()));
            assert!(jpeg_filter_config(&document, &dictionary)?.is_none());
            dictionary.remove(key);
        }
        Ok(())
    }

    #[test]
    fn huffman_optimization_preserves_source_app_markers_without_synthesizing_jfif()
    -> crate::Result<()> {
        let width = 32usize;
        let height = 32usize;
        let pixels = vec![96u8; width * height * 3];
        let generated = compress(
            &pixels,
            width,
            height,
            PixelFormat::Rgb,
            88,
            Subsampling::S444,
        )
        .map_err(|error| crate::Error::Invalid(error.to_string()))?;
        let stripped = restore_source_app_com_markers(&[0xff, 0xd8, 0xff, 0xd9], &generated)
            .ok_or_else(|| {
                crate::Error::Invalid("generated JPEG marker parse failed".to_owned())
            })?;
        let adobe = [
            0xff, 0xee, 0x00, 0x0e, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut source = Vec::with_capacity(stripped.len() + adobe.len());
        source.extend_from_slice(&[0xff, 0xd8]);
        source.extend_from_slice(&adobe);
        source.extend_from_slice(&stripped[2..]);

        let optimized = optimized_jpeg_bytes(&source).ok_or_else(|| {
            crate::Error::Invalid("Adobe-only JPEG should be transformable".to_owned())
        })?;
        assert_eq!(
            source_app_com_markers(&optimized),
            source_app_com_markers(&source)
        );
        assert_eq!(
            source_app_com_markers(&optimized),
            Some(vec![adobe.as_slice()])
        );
        Ok(())
    }

    #[test]
    fn huffman_optimization_preserves_quantized_dct_coefficients() -> crate::Result<()> {
        let width = 96usize;
        let height = 80usize;
        let mut pixels = Vec::with_capacity(width * height * 3);
        let mut state = 0x1234_5678u32;
        for y in 0..height {
            for x in 0..width {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let x_gradient = u8::try_from(x * 255 / width)
                    .map_err(|_| crate::Error::Invalid("x gradient exceeds u8".to_owned()))?;
                let y_gradient = u8::try_from(y * 255 / height)
                    .map_err(|_| crate::Error::Invalid("y gradient exceeds u8".to_owned()))?;
                let diagonal = u8::try_from(x + y)
                    .map_err(|_| crate::Error::Invalid("diagonal fixture exceeds u8".to_owned()))?;
                pixels.push(x_gradient.wrapping_add((state >> 27) as u8));
                pixels.push(y_gradient.wrapping_add((state >> 24) as u8));
                pixels.push(diagonal.wrapping_add((state >> 29) as u8));
            }
        }

        let original = compress(
            &pixels,
            width,
            height,
            PixelFormat::Rgb,
            88,
            Subsampling::S420,
        )
        .map_err(|error| crate::Error::Invalid(error.to_string()))?;
        let optimized = optimized_jpeg_bytes(&original).ok_or_else(|| {
            crate::Error::Invalid("generated JPEG should be transformable".to_owned())
        })?;

        let before = read_coefficients(&original)
            .map_err(|error| crate::Error::Invalid(error.to_string()))?;
        let after = read_coefficients(&optimized)
            .map_err(|error| crate::Error::Invalid(error.to_string()))?;
        assert_eq!(before.width, after.width);
        assert_eq!(before.height, after.height);
        assert_eq!(before.components.len(), after.components.len());
        for (left, right) in before.components.iter().zip(&after.components) {
            assert_eq!(left.h_sampling, right.h_sampling);
            assert_eq!(left.v_sampling, right.v_sampling);
            assert_eq!(left.blocks, right.blocks);
        }
        assert!(optimized.len() < original.len());
        Ok(())
    }
}

//! Stream filter decoding and encoding for the copy-on-write document layer.

use crate::{
    EditDocument, Error, ObjectHandle, OwnedDictionary, OwnedObject, Result,
    source::{CurrentChildKey, CurrentChildren, CurrentValue},
};
use hayro_syntax::object::stream::{ImageColorSpace, ImageData, ImageDecodeParams};
use smallvec::SmallVec;
use std::{borrow::Cow, collections::HashSet};

const EXTERNAL_STREAM_KEYS: [&[u8]; 3] = [b"F", b"FFilter", b"FDecodeParms"];

/// Canonical PDF filter names, including the inline-image abbreviations.
pub fn canonical_filter_name(name: &[u8]) -> Option<&'static [u8]> {
    Some(match name {
        b"AHx" | b"ASCIIHexDecode" => b"ASCIIHexDecode",
        b"A85" | b"ASCII85Decode" => b"ASCII85Decode",
        b"LZW" | b"LZWDecode" => b"LZWDecode",
        b"Fl" | b"FlateDecode" => b"FlateDecode",
        b"RL" | b"RunLengthDecode" => b"RunLengthDecode",
        b"CCF" | b"CCITTFaxDecode" => b"CCITTFaxDecode",
        b"DCT" | b"DCTDecode" => b"DCTDecode",
        b"JBIG2Decode" => b"JBIG2Decode",
        b"JPXDecode" => b"JPXDecode",
        b"Crypt" => b"Crypt",
        _ => return None,
    })
}

struct FilterStage<'a> {
    name: &'static [u8],
    parameters: Option<CurrentValue<'a>>,
}

impl FilterStage<'_> {
    fn serialize(&self, document: &EditDocument) -> Result<Vec<u8>> {
        let mut output = b"<< /Filter ".to_vec();
        crate::writer::write_pdf_name(&mut output, self.name);
        if let Some(value) = self.parameters.as_ref() {
            output.extend_from_slice(b" /DecodeParms ");
            // Borrow the resolved view without materializing the COS tree.
            let value = match value {
                CurrentValue::Owned(value) => CurrentValue::Owned(value),
                CurrentValue::Source(value, id) => {
                    use hayro_syntax::object::MaybeRef;
                    let value = match value {
                        MaybeRef::Ref(reference) => MaybeRef::Ref(*reference),
                        MaybeRef::NotRef(object) => MaybeRef::NotRef(object.clone()),
                    };
                    CurrentValue::Source(value, *id)
                }
            };
            write_resolved_value(document, value, &mut output)?;
        }
        output.extend_from_slice(b" >>");
        Ok(output)
    }

    const fn is_lossless_byte_filter(&self) -> bool {
        matches!(
            self.name,
            b"ASCIIHexDecode"
                | b"ASCII85Decode"
                | b"FlateDecode"
                | b"LZWDecode"
                | b"RunLengthDecode"
        )
    }

    /// Complete byte-filter proof cannot consume an image codec.
    fn decode_verified_bytes(&self, document: &EditDocument, encoded: &[u8]) -> Result<Vec<u8>> {
        use hayro_syntax::object::stream::{
            decode_standalone_lossless_filter, decode_standalone_stream,
        };
        let dictionary = self.serialize(document)?;
        let result = if self.is_lossless_byte_filter() {
            decode_standalone_lossless_filter(&dictionary, encoded)
        } else if self.name == b"Crypt" {
            // The source payload has already passed through decryption.
            decode_standalone_stream(&dictionary, encoded)
        } else {
            return Err(Error::Invalid(
                "image codec cannot establish complete byte-stream evidence".into(),
            ));
        };
        result.map_err(|error| Error::Invalid(format!("failed to decode stream filter: {error:?}")))
    }

    fn decode_verified_image(
        &self,
        document: &EditDocument,
        encoded: &[u8],
        params: &ImageDecodeParams,
    ) -> Result<DecodedImageSamples> {
        let dictionary = self.serialize(document)?;
        let result = hayro_syntax::object::stream::decode_standalone_complete_image_filter(
            &dictionary,
            encoded,
            params,
        )
        .map_err(|error| Error::Invalid(format!("failed to decode image filter: {error:?}")))?;
        let metadata = result
            .image_data
            .ok_or_else(|| Error::Invalid("image codec returned no sample metadata".into()))?;
        DecodedImageSamples::from_codec(result.data.into_owned(), metadata, params)
    }
}

/// Resolve one filter or parameter value. Missing source objects have COS
/// null semantics, but a reference cycle is not a valid filter configuration.
fn resolve_filter_reference<'a>(
    document: &'a EditDocument,
    mut value: CurrentValue<'a>,
) -> Result<Option<CurrentValue<'a>>> {
    let mut seen = HashSet::new();
    while let Some(handle) = value.reference() {
        if !seen.insert(handle) {
            return Err(Error::Invalid("cyclic stream filter parameters".to_owned()));
        }
        let Some(next) = document.current_value(handle)? else {
            return Ok(None);
        };
        value = next;
    }
    Ok(Some(value))
}

/// A validated chain has one parameter slot per filter. Only byte-oriented
/// reversible wrappers can be removed ahead of a terminal JPEG.
pub struct FilterPipeline<'a> {
    stages: SmallVec<[FilterStage<'a>; 2]>,
}

impl<'a> FilterPipeline<'a> {
    /// Serialize only the validated stages, with one parameter slot per
    /// filter. The tolerant upstream decoder must never silently discard an
    /// unknown filter or shift parameters past a malformed array entry.
    fn serialize(mut self, document: &EditDocument) -> Result<Option<Vec<u8>>> {
        if self.stages.is_empty() {
            return Ok(None);
        }
        if self.stages.len() == 1 {
            return self
                .stages
                .pop()
                .map(|stage| stage.serialize(document))
                .transpose();
        }
        let mut output = b"<< /Filter [".to_vec();
        for (index, stage) in self.stages.iter().enumerate() {
            if index != 0 {
                output.push(b' ');
            }
            crate::writer::write_pdf_name(&mut output, stage.name);
            check_filter_expansion(&output)?;
        }
        output.push(b']');
        if self.stages.iter().any(|stage| stage.parameters.is_some()) {
            output.extend_from_slice(b" /DecodeParms [");
            for (index, stage) in self.stages.into_iter().enumerate() {
                if index != 0 {
                    output.push(b' ');
                }
                if let Some(value) = stage.parameters {
                    write_resolved_value(document, value, &mut output)?;
                } else {
                    output.extend_from_slice(b"null");
                }
                check_filter_expansion(&output)?;
            }
            output.push(b']');
        }
        output.extend_from_slice(b" >>");
        Ok(Some(output))
    }

    pub fn is_unfiltered(&self) -> bool {
        self.stages.is_empty()
    }

    pub fn is_lone_flate(&self) -> bool {
        matches!(self.stages.as_slice(), [stage] if stage.name == b"FlateDecode")
    }

    pub fn decode<'b>(
        self,
        document: &EditDocument,
        encoded: Cow<'b, [u8]>,
    ) -> Result<Cow<'b, [u8]>> {
        let Some(filter_dictionary) = self.serialize(document)? else {
            return Ok(encoded);
        };
        hayro_syntax::object::stream::decode_standalone_stream(&filter_dictionary, encoded.as_ref())
            .map(Cow::Owned)
            .map_err(|error| Error::Invalid(format!("failed to decode stream filters: {error:?}")))
    }

    /// Decode rewrite inputs with complete verification of every lossless
    /// byte-filter member.
    pub fn decode_with_complete_lossless_filters<'b>(
        self,
        document: &EditDocument,
        mut bytes: Cow<'b, [u8]>,
    ) -> Result<Cow<'b, [u8]>> {
        for stage in self.stages {
            bytes = Cow::Owned(stage.decode_verified_bytes(document, bytes.as_ref())?);
        }
        Ok(bytes)
    }

    /// Image codecs are terminal stages: their output has a sample layout
    /// and possibly an alpha plane, neither of which may be discarded by
    /// treating the result as an ordinary byte-filter payload.
    fn decode_image(
        mut self,
        document: &EditDocument,
        encoded: &[u8],
        params: &ImageDecodeParams,
    ) -> Result<DecodedImageSamples> {
        let terminal = self
            .stages
            .last()
            .is_some_and(|stage| !stage.is_lossless_byte_filter() && stage.name != b"Crypt")
            .then(|| self.stages.pop())
            .flatten();
        let data = self.decode_with_complete_lossless_filters(document, Cow::Borrowed(encoded))?;
        match terminal {
            Some(stage) => stage.decode_verified_image(document, data.as_ref(), params),
            None => Ok(DecodedImageSamples {
                data: data.into_owned(),
                embedded_alpha: None,
            }),
        }
    }

    pub fn contains_compact_image_codec(&self) -> bool {
        self.stages
            .iter()
            .any(|stage| matches!(stage.name, b"DCTDecode" | b"JPXDecode"))
    }

    pub fn contains_dct(&self) -> bool {
        self.stages.iter().any(|stage| stage.name == b"DCTDecode")
    }

    pub fn dct_payload(
        mut self,
        document: &'a EditDocument,
        mut bytes: Cow<'a, [u8]>,
    ) -> Option<DctPayload<'a>> {
        let terminal = self.stages.pop()?;
        if terminal.name != b"DCTDecode"
            || self
                .stages
                .iter()
                .any(|stage| !stage.is_lossless_byte_filter())
        {
            return None;
        }
        let wrapped = !self.stages.is_empty();
        for stage in self.stages {
            let Ok(decoded) = stage.decode_verified_bytes(document, bytes.as_ref()) else {
                return None;
            };
            bytes = Cow::Owned(decoded);
        }
        Some(DctPayload {
            bytes,
            terminal,
            wrapped,
        })
    }
}

pub struct DctPayload<'a> {
    pub bytes: Cow<'a, [u8]>,
    terminal: FilterStage<'a>,
    wrapped: bool,
}

impl DctPayload<'_> {
    pub const fn has_parameters(&self) -> bool {
        self.terminal.parameters.is_some()
    }

    pub fn image_decoding_matches(
        &self,
        document: &EditDocument,
        candidate: &[u8],
        params: &hayro_syntax::object::stream::ImageDecodeParams,
    ) -> bool {
        let decode = |data| self.terminal.decode_verified_image(document, data, params);
        let Ok(before) = decode(self.bytes.as_ref()) else {
            return false;
        };
        decode(candidate).is_ok_and(|after| before == after)
    }

    /// Keep a lone DCT filter exactly as written. For a wrapped stream,
    /// replace the complete pipeline by its terminal DCT stage only.
    pub fn replacement_filters(self) -> Option<OwnedDictionary> {
        self.wrapped.then(|| self.into_terminal_filter_dictionary())
    }

    /// The terminal JPEG decoder and its own parameter dictionary,
    /// independent of the original reversible wrapper chain.
    pub fn into_terminal_filter_dictionary(self) -> OwnedDictionary {
        let mut dictionary =
            OwnedDictionary::from([(b"Filter".to_vec(), OwnedObject::Name(b"DCTDecode".to_vec()))]);
        if let Some(value) = self.terminal.parameters {
            dictionary.insert(b"DecodeParms".to_vec(), value.into_cow().into_owned());
        }
        dictionary
    }
}

pub fn install_replacement_filters(
    dictionary: &mut OwnedDictionary,
    replacement: Option<OwnedDictionary>,
) {
    if let Some(replacement) = replacement {
        dictionary.remove(b"Filter".as_slice());
        dictionary.remove(b"DecodeParms".as_slice());
        dictionary.extend(replacement);
    }
}

struct FilterFrame<'a> {
    children: CurrentChildren<'a>,
    reference_start: usize,
}

fn release_references(
    active: &mut HashSet<ObjectHandle>,
    path: &mut SmallVec<[ObjectHandle; 4]>,
    start: usize,
) {
    for handle in path.drain(start..) {
        active.remove(&handle);
    }
}

fn check_filter_expansion(output: &[u8]) -> Result<()> {
    // Resolving a shared indirect DAG can expand exponentially even without
    // cycles. Bound this auxiliary serialization by the same byte budget
    // that Hayro uses for decoded streams.
    if hayro_syntax::Limits::DEFAULT
        .max_decoded_stream_size
        .permits(output.len())
    {
        Ok(())
    } else {
        Err(Error::Invalid(
            "resolved filter dictionary exceeds decoder byte limit".to_owned(),
        ))
    }
}

pub fn write_resolved_value<'a>(
    document: &'a EditDocument,
    value: CurrentValue<'a>,
    output: &mut Vec<u8>,
) -> Result<()> {
    let mut frames = SmallVec::<[FilterFrame<'a>; 4]>::new();
    let mut active = HashSet::new();
    let mut path = SmallVec::<[ObjectHandle; 4]>::new();
    let mut next = Some(value);

    loop {
        if let Some(mut value) = next.take() {
            let start = path.len();
            let missing = loop {
                let Some(handle) = value.reference() else {
                    break false;
                };
                if !active.insert(handle) {
                    return Err(Error::Invalid("cyclic stream filter parameters".to_owned()));
                }
                path.push(handle);
                let Some(resolved) = document.current_value(handle)? else {
                    break true;
                };
                value = resolved;
            };

            if missing {
                // Missing source objects have the ordinary COS null semantics.
                output.extend_from_slice(b"null");
                release_references(&mut active, &mut path, start);
            } else if value.is_stream() {
                return Err(Error::Invalid(
                    "stream cannot be embedded in stream filter parameters".to_owned(),
                ));
            } else if let Some(children) = value.children(false) {
                match &children {
                    CurrentChildren::Array(_) => output.push(b'['),
                    CurrentChildren::Dictionary(_) => output.extend_from_slice(b"<<"),
                }
                frames.push(FilterFrame {
                    children,
                    reference_start: start,
                });
            } else {
                crate::writer::write_direct_scalar(output, &value)?;
                release_references(&mut active, &mut path, start);
            }
            check_filter_expansion(output)?;
        }

        let Some(frame) = frames.last_mut() else {
            return Ok(());
        };
        if let Some((key, child)) = frame.children.next() {
            match key {
                CurrentChildKey::Array(index) => {
                    if index != 0 {
                        output.push(b' ');
                    }
                }
                CurrentChildKey::Dictionary(name) => {
                    output.push(b' ');
                    crate::writer::write_pdf_name(output, name.as_ref());
                    output.push(b' ');
                }
            }
            next = Some(child);
        } else {
            match &frame.children {
                CurrentChildren::Array(_) => output.push(b']'),
                CurrentChildren::Dictionary(_) => output.extend_from_slice(b" >>"),
            }
            release_references(&mut active, &mut path, frame.reference_start);
            frames.pop();
        }
        check_filter_expansion(output)?;
    }
}

/// The only COS entries needed to decode an inline payload. Read them once
/// and retain the original source/overlay views while serializing the
/// detached filter dictionary.
pub struct InlineFilterConfiguration<'a> {
    filter: Option<CurrentValue<'a>>,
    parameters: Option<CurrentValue<'a>>,
}

impl<'a> InlineFilterConfiguration<'a> {
    fn from_lookup(lookup: impl Fn(&[u8]) -> Option<CurrentValue<'a>>) -> Result<Self> {
        if EXTERNAL_STREAM_KEYS
            .into_iter()
            .any(|key| lookup(key).is_some())
        {
            return Err(Error::Invalid(
                "external-file stream data cannot be decoded as inline payload".to_owned(),
            ));
        }
        Ok(Self {
            filter: lookup(b"Filter"),
            parameters: lookup(b"DecodeParms"),
        })
    }

    pub fn from_stream(stream: &CurrentValue<'a>) -> Result<Self> {
        if !stream.is_stream() {
            return Err(Error::Invalid("object is not a stream".to_owned()));
        }
        Self::from_lookup(|key| stream.dictionary_entry(key))
    }

    pub(crate) fn from_dictionary(dictionary: &'a OwnedDictionary) -> Result<Self> {
        Self::from_lookup(|key| dictionary.get(key).map(CurrentValue::Owned))
    }

    /// Inline image /F and /DP are filter abbreviations, not the
    /// external-file stream keys of an indirect stream dictionary.
    pub fn from_inline_image(dictionary: &hayro_syntax::object::Dict<'a>) -> Option<Self> {
        fn entry<'a>(
            dictionary: &hayro_syntax::object::Dict<'a>,
            full: &[u8],
            short: &[u8],
        ) -> std::result::Result<Option<CurrentValue<'a>>, ()> {
            let full = dictionary.get_raw(full);
            let short = dictionary.get_raw(short);
            match (full, short) {
                (Some(_), Some(_)) => Err(()),
                (full, short) => Ok(full
                    .or(short)
                    .map(|value| CurrentValue::Source(value, None))),
            }
        }
        Some(Self {
            filter: entry(dictionary, b"Filter", b"F").ok()?,
            parameters: entry(dictionary, b"DecodeParms", b"DP").ok()?,
        })
    }

    pub const fn is_unfiltered(&self) -> bool {
        self.filter.is_none()
    }

    /// Resolve a scalar filter name or the sole entry of a filter array.
    /// Keep a multi-stage pipeline distinct from a single codec.
    pub(crate) fn single_filter_name(self, document: &EditDocument) -> Result<Option<Vec<u8>>> {
        let Some(filter) = self.filter else {
            return Ok(None);
        };
        let Some(mut filter) = document.resolve_current_value(filter)? else {
            return Ok(None);
        };
        if let Some(mut filters) = filter.array_items() {
            let Some(first) = filters.next() else {
                return Ok(None);
            };
            if filters.next().is_some() {
                return Ok(None);
            }
            let Some(resolved) = document.resolve_current_value(first)? else {
                return Ok(None);
            };
            filter = resolved;
        }
        Ok(filter.name().map(<[u8]>::to_vec))
    }

    pub fn pipeline(self, document: &'a EditDocument) -> Result<Option<FilterPipeline<'a>>> {
        let Some(filter) = self.filter else {
            return Ok(Some(FilterPipeline {
                stages: SmallVec::new(),
            }));
        };
        let Some(filter) = resolve_filter_reference(document, filter)? else {
            return Ok(Some(FilterPipeline {
                stages: SmallVec::new(),
            }));
        };
        if filter.is_null() {
            return Ok(Some(FilterPipeline {
                stages: SmallVec::new(),
            }));
        }

        let is_array = filter.array_items().is_some();
        let mut stages = SmallVec::<[FilterStage<'a>; 2]>::new();
        if let Some(values) = filter.array_items() {
            for value in values {
                let Some(value) = resolve_filter_reference(document, value)? else {
                    return Ok(None);
                };
                let Some(name) = value.name().and_then(canonical_filter_name) else {
                    return Ok(None);
                };
                if name == b"Crypt" && !stages.is_empty() {
                    return Ok(None);
                }
                stages.push(FilterStage {
                    name,
                    parameters: None,
                });
            }
        } else {
            let Some(name) = filter.name().and_then(canonical_filter_name) else {
                return Ok(None);
            };
            stages.push(FilterStage {
                name,
                parameters: None,
            });
        }
        let parameters = match self.parameters {
            Some(value) => resolve_filter_reference(document, value)?,
            None => None,
        }
        .filter(|value| !value.is_null());

        if let Some(parameters) = parameters {
            if is_array {
                let Some(values) = parameters.array_items() else {
                    return Ok(None);
                };
                for (index, value) in values.enumerate() {
                    let Some(stage) = stages.get_mut(index) else {
                        return Ok(None);
                    };
                    let parameter =
                        resolve_filter_reference(document, value)?.filter(|value| !value.is_null());
                    if parameter
                        .as_ref()
                        .is_some_and(|value| !value.is_dictionary())
                    {
                        return Ok(None);
                    }
                    stage.parameters = parameter;
                }
            } else if parameters.is_dictionary() {
                stages
                    .first_mut()
                    .ok_or_else(|| Error::Invalid("missing filter stage".to_owned()))?
                    .parameters = Some(parameters);
            } else {
                return Ok(None);
            }
        }
        Ok(Some(FilterPipeline { stages }))
    }

    pub fn dct_payload(
        self,
        document: &'a EditDocument,
        bytes: Cow<'a, [u8]>,
    ) -> Result<Option<DctPayload<'a>>> {
        let Some(pipeline) = self.pipeline(document)? else {
            return Ok(None);
        };
        Ok(pipeline.dct_payload(document, bytes))
    }

    pub fn is_direct(&self) -> bool {
        self.filter
            .iter()
            .chain(&self.parameters)
            .all(|value| !value.contains_indirect_reference())
    }

    pub fn decode(self, document: &EditDocument, encoded: Cow<'_, [u8]>) -> Result<Vec<u8>> {
        Ok(self
            .pipeline(document)?
            .ok_or_else(|| {
                Error::Invalid("invalid or unsupported stream filter pipeline".to_owned())
            })?
            .decode(document, encoded)?
            .into_owned())
    }
}

/// Decode bytes using the stream's current `/Filter` and `/DecodeParms`.
pub fn decode_stream(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    encoded: &[u8],
) -> Result<Vec<u8>> {
    Ok(InlineFilterConfiguration::from_dictionary(dictionary)?
        .pipeline(document)?
        .ok_or_else(|| Error::Invalid("invalid or unsupported stream filter pipeline".into()))?
        .decode_with_complete_lossless_filters(document, Cow::Borrowed(encoded))?
        .into_owned())
}

/// Color samples in the declared packed PDF layout. Embedded codec alpha
/// remains a separate plane until the caller applies the PDF `SMaskInData` policy.
#[derive(Debug, PartialEq, Eq)]
pub struct DecodedImageSamples {
    pub data: Vec<u8>,
    pub embedded_alpha: Option<Vec<u8>>,
}

impl DecodedImageSamples {
    fn from_codec(data: Vec<u8>, metadata: ImageData, params: &ImageDecodeParams) -> Result<Self> {
        let components = metadata.color_space.map(ImageColorSpace::num_components);
        let Some(components) = components.filter(|&count| count != 0) else {
            return Err(Error::Invalid(
                "image codec returned unknown sample layout".into(),
            ));
        };
        if (params.width != 0 && metadata.width != params.width)
            || (params.height != 0 && metadata.height != params.height)
            || params
                .bpc
                .is_some_and(|bpc| bpc != metadata.bits_per_component)
            || params
                .num_components
                .is_some_and(|count| count != components)
        {
            return Err(Error::Invalid(
                "decoded image layout differs from PDF image dictionary".into(),
            ));
        }
        let expected = packed_image_bytes(
            metadata.width,
            metadata.height,
            metadata.bits_per_component,
            components,
        )
        .ok_or_else(|| Error::Invalid("decoded image exceeds sample layout limits".into()))?;
        let pixels = u64::from(metadata.width) * u64::from(metadata.height);
        if data.len() != expected
            || metadata
                .alpha
                .as_ref()
                .is_some_and(|alpha| u64::try_from(alpha.len()).ok() != Some(pixels))
        {
            return Err(Error::Invalid(
                "decoded image planes do not match reported layout".into(),
            ));
        }
        Ok(Self {
            data,
            embedded_alpha: metadata.alpha,
        })
    }
}

/// Checked row-aligned PDF sample size, bounded before allocation.
pub fn packed_image_bytes(width: u32, height: u32, bpc: u8, components: u8) -> Option<usize> {
    let limits = hayro_syntax::Limits::DEFAULT;
    if width == 0
        || height == 0
        || components == 0
        || !matches!(bpc, 1 | 2 | 4 | 8 | 16)
        || !limits.permits_image(width, height)
    {
        return None;
    }
    let row_bits = usize::try_from(width)
        .ok()?
        .checked_mul(usize::from(bpc))?
        .checked_mul(usize::from(components))?;
    let size = row_bits
        .div_ceil(8)
        .checked_mul(usize::try_from(height).ok()?)?;
    limits.max_decoded_stream_size.permits(size).then_some(size)
}

/// Decode image-stream bytes using complete filter evidence and retain any
/// codec-supplied alpha. Byte-only streams must cover at least the declared
/// sample grid; PDF renderers ignore trailing decoded sample bytes.
pub fn decode_image_stream(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    encoded: &[u8],
    params: &ImageDecodeParams,
) -> Result<DecodedImageSamples> {
    let expected = params
        .bpc
        .zip(params.num_components)
        .and_then(|(bpc, components)| {
            packed_image_bytes(params.width, params.height, bpc, components)
        })
        .ok_or_else(|| Error::Invalid("invalid or oversized PDF image sample layout".into()))?;
    let decoded = InlineFilterConfiguration::from_dictionary(dictionary)?
        .pipeline(document)?
        .ok_or_else(|| Error::Invalid("invalid or unsupported stream filter pipeline".into()))?
        .decode_image(document, encoded, params)?;
    if decoded.data.len() < expected {
        return Err(Error::Invalid(
            "decoded image does not cover the declared sample grid".into(),
        ));
    }
    Ok(decoded)
}

fn flate_config(level: crate::FlateLevel) -> zlib_rs::DeflateConfig {
    zlib_rs::DeflateConfig::new(level.value())
}

fn compression_code_error(code: zlib_rs::ReturnCode) -> Error {
    Error::Compression(format!("zlib-rs returned {code:?}"))
}

/// Encode ordinary zlib/Flate data at an explicit PDF compression level.
pub fn encode_flate(decoded: &[u8], level: crate::FlateLevel) -> Result<Vec<u8>> {
    let mut output = vec![0_u8; zlib_rs::compress_bound(decoded.len())];
    let (encoded, code) = zlib_rs::compress_slice(&mut output, decoded, flate_config(level));
    if code != zlib_rs::ReturnCode::Ok {
        return Err(compression_code_error(code));
    }
    let encoded_len = encoded.len();
    output.truncate(encoded_len);
    Ok(output)
}

/// Persistent whole-stream Flate executor used by document-level batch phases.
pub struct FlateBatchEncoder {
    #[cfg(not(target_family = "wasm"))]
    compressor: Option<zlib_rs::BatchCodec>,
}

impl FlateBatchEncoder {
    pub fn new(workers: std::num::NonZeroUsize) -> Result<Self> {
        #[cfg(target_family = "wasm")]
        {
            let _ = workers;
            Ok(Self {})
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let compressor = if workers.get() > 1 {
                Some(zlib_rs::BatchCodec::new(workers).map_err(|error| {
                    Error::Compression(format!("failed to create Flate worker pool: {error}"))
                })?)
            } else {
                None
            };
            Ok(Self { compressor })
        }
    }

    // Encode directly into bounded outputs. A failed cap is a normal rejection
    // of a candidate, not a compression error. For unrestricted callers the
    // zlib compress_bound provides an output size guaranteed to succeed.
    fn encode_many_with_limits(
        &self,
        inputs: &[&[u8]],
        maximum_lengths: &[usize],
        level: crate::FlateLevel,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        if inputs.len() != maximum_lengths.len() {
            return Err(Error::Invalid(
                "Flate input and output-limit counts differ".to_owned(),
            ));
        }
        let mut outputs = vec![Vec::new(); inputs.len()];
        let mut jobs = inputs
            .iter()
            .zip(maximum_lengths)
            .zip(&mut outputs)
            .map(|((input, &limit), output)| {
                zlib_rs::BatchJob::with_vec(
                    input,
                    output,
                    limit.min(zlib_rs::compress_bound(input.len())),
                )
                .map_err(|error| {
                    Error::Compression(format!("failed to reserve Flate output: {error}"))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let config = flate_config(level);
        #[cfg(not(target_family = "wasm"))]
        let results = match &self.compressor {
            Some(compressor) => compressor.compress(&mut jobs, config),
            None => zlib_rs::compress_slices_batch(&mut jobs, config),
        };
        #[cfg(target_family = "wasm")]
        let results = zlib_rs::compress_slices_batch(&mut jobs, config);
        drop(jobs);
        outputs
            .into_iter()
            .zip(results)
            .map(|(output, result)| {
                Ok(flate_length_with_limit(result.written, result.code)?.map(|_| output))
            })
            .collect()
    }

    /// Compress into at most each requested output limit. None indicates
    /// the candidate cannot fit; successful outputs are the exact zlib bytes,
    /// without recompressing the input.
    pub fn encode_many_capped(
        &self,
        inputs: &[&[u8]],
        maximum_lengths: &[usize],
        level: crate::FlateLevel,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.encode_many_with_limits(inputs, maximum_lengths, level)
    }

    /// Exact encoded lengths, provided they fit within the corresponding output
    /// limit. None means that compression exceeded that limit, without needing
    /// to allocate the worst-case compressed bound for the decoded input.
    pub fn encode_many_capped_lengths(
        &self,
        inputs: &[&[u8]],
        maximum_lengths: &[usize],
        level: crate::FlateLevel,
    ) -> Result<Vec<Option<usize>>> {
        Ok(self
            .encode_many_with_limits(inputs, maximum_lengths, level)?
            .into_iter()
            .map(|output| output.map(|bytes| bytes.len()))
            .collect())
    }
}

fn flate_length_with_limit(written: usize, code: zlib_rs::ReturnCode) -> Result<Option<usize>> {
    match code {
        zlib_rs::ReturnCode::Ok => Ok(Some(written)),
        zlib_rs::ReturnCode::BufError => Ok(None),
        other => Err(compression_code_error(other)),
    }
}

/// Exact Flate length when it fits in the provided output byte limit.
///
/// A full output would be larger when the output buffer fills, so no exact-size compression
/// candidate can be lost by rejecting it.
pub fn flate_capped_encoded_len(
    decoded: &[u8],
    maximum_length: usize,
    level: crate::FlateLevel,
) -> Result<Option<usize>> {
    Ok(encode_flate_capped(decoded, maximum_length, level)?.map(|bytes| bytes.len()))
}

/// The ordinary zlib encoding, only if it fits the exact byte budget.
pub fn encode_flate_capped(
    decoded: &[u8],
    maximum_length: usize,
    level: crate::FlateLevel,
) -> Result<Option<Vec<u8>>> {
    let mut output = vec![0_u8; maximum_length.min(zlib_rs::compress_bound(decoded.len()))];
    let (encoded, code) = zlib_rs::compress_slice(&mut output, decoded, flate_config(level));
    let Some(length) = flate_length_with_limit(encoded.len(), code)? else {
        return Ok(None);
    };
    output.truncate(length);
    Ok(Some(output))
}

/// Return the encoded byte length of ordinary zlib/Flate data.
pub fn flate_encoded_len(decoded: &[u8], level: crate::FlateLevel) -> Result<usize> {
    Ok(encode_flate(decoded, level)?.len())
}

/// Return true when the stream is unfiltered or has exactly one Flate filter.
///
/// This intentionally accepts `/Filter /FlateDecode`, `/Filter /Fl`, and
/// one-element arrays containing either name.
pub fn is_unfiltered_or_lone_flate(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
) -> Result<bool> {
    let Ok(config) = InlineFilterConfiguration::from_dictionary(dictionary) else {
        return Ok(false);
    };
    if config.is_unfiltered() {
        return Ok(true);
    }
    Ok(matches!(
        config.single_filter_name(document)?.as_deref(),
        Some(b"FlateDecode" | b"Fl")
    ))
}

/// Normalize a rewritten stream to plain Flate with no predictor parameters.
pub fn set_plain_flate(dictionary: &mut OwnedDictionary) {
    dictionary.insert(
        b"Filter".to_vec(),
        OwnedObject::Name(b"FlateDecode".to_vec()),
    );
    dictionary.remove(b"DecodeParms".as_slice());
    dictionary.remove(b"F".as_slice());
    dictionary.remove(b"FFilter".as_slice());
    dictionary.remove(b"FDecodeParms".as_slice());
    dictionary.remove(b"Length".as_slice());
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    fn image_params(width: u32, height: u32, bpc: u8, components: u8) -> ImageDecodeParams {
        ImageDecodeParams {
            width,
            height,
            bpc: Some(bpc),
            num_components: Some(components),
            ..Default::default()
        }
    }

    #[test]
    fn external_file_streams_are_not_decoded_or_used_as_flate_inputs() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let payload = b"inline fallback data";
        let mut ordinary = OwnedDictionary::new();
        assert_eq!(decode_stream(&document, &ordinary, payload)?, payload);
        assert_eq!(
            decode_image_stream(&document, &ordinary, payload, &image_params(1, 1, 8, 3))?.data,
            payload
        );
        assert!(is_unfiltered_or_lone_flate(&document, &ordinary)?);

        for key in [b"F".as_slice(), b"FFilter", b"FDecodeParms"] {
            ordinary.insert(key.to_vec(), OwnedObject::String(b"external".to_vec()));
            for filtered in [false, true] {
                if filtered {
                    ordinary.insert(
                        b"Filter".to_vec(),
                        OwnedObject::Name(b"FlateDecode".to_vec()),
                    );
                }
                assert!(
                    !is_unfiltered_or_lone_flate(&document, &ordinary)?,
                    "external entry {key:?}, filtered={filtered} admitted for compression"
                );
                assert!(
                    decode_stream(&document, &ordinary, payload).is_err(),
                    "external entry {key:?}, filtered={filtered} decoded as inline stream"
                );
                assert!(
                    decode_image_stream(&document, &ordinary, payload, &image_params(1, 1, 8, 3))
                        .is_err(),
                    "external entry {key:?}, filtered={filtered} decoded as inline image"
                );
                ordinary.remove(b"Filter".as_slice());
            }
            ordinary.remove(key);
        }
        Ok(())
    }

    #[test]
    fn filter_parameters_resolve_shared_deep_graphs_but_reject_cycles() -> Result<()> {
        use crate::{ObjectId, test_support::ClassicPdfBuilder};

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        pdf.object(4, b"<< /Predictor 1 /Private [5 0 R 5 0 R] >>")?;
        pdf.object(5, b"0")?;
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let parameters = ObjectHandle::Existing(ObjectId::new(4, 0));
        let shared = ObjectHandle::Existing(ObjectId::new(5, 0));
        let mut nested = OwnedObject::Integer(42);
        for _ in 0..300 {
            nested = OwnedObject::array(vec![nested]);
        }
        *document.edit_handle(shared)? = nested;

        let dictionary = OwnedDictionary::from([
            (
                b"Filter".to_vec(),
                OwnedObject::Name(b"FlateDecode".to_vec()),
            ),
            (b"DecodeParms".to_vec(), OwnedObject::Reference(parameters)),
        ]);
        let original = b"deep shared filter parameters";
        let encoded = encode_flate(original, crate::FlateLevel::PROCESSING)?;
        assert_eq!(decode_stream(&document, &dictionary, &encoded)?, original);

        // A back edge through a container is different from a shared child.
        *document.edit_handle(shared)? =
            OwnedObject::array(vec![OwnedObject::Reference(parameters)]);
        assert!(matches!(
            decode_stream(&document, &dictionary, &encoded),
            Err(Error::Invalid(message)) if message.contains("cyclic")
        ));

        // An alias-only cycle must also be rejected, rather than silently
        // replacing the decoder's parameters with a null.
        *document.edit_handle(parameters)? = OwnedObject::Reference(shared);
        *document.edit_handle(shared)? = OwnedObject::Reference(parameters);
        assert!(matches!(
            decode_stream(&document, &dictionary, &encoded),
            Err(Error::Invalid(message)) if message.contains("cyclic")
        ));
        Ok(())
    }

    #[test]
    fn shared_filter_preparation_resolves_indirect_filters_and_parameters() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        pdf.object(4, b"/FlateDecode")?;
        pdf.object(5, b"<< /Predictor 1 >>")?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let raw = b"x";
        let encoded = encode_flate(raw, crate::FlateLevel::PROCESSING)?;
        let filter =
            OwnedObject::Reference(crate::ObjectHandle::Existing(crate::ObjectId::new(4, 0)));
        let parms =
            OwnedObject::Reference(crate::ObjectHandle::Existing(crate::ObjectId::new(5, 0)));
        for (filter, parms) in [
            (filter.clone(), parms.clone()),
            (
                OwnedObject::array(vec![filter]),
                OwnedObject::array(vec![parms]),
            ),
        ] {
            let dictionary = OwnedDictionary::from([
                (b"Filter".to_vec(), filter),
                (b"DecodeParms".to_vec(), parms),
            ]);
            assert_eq!(decode_stream(&document, &dictionary, &encoded)?, raw);
            assert_eq!(
                decode_image_stream(&document, &dictionary, &encoded, &image_params(1, 1, 8, 1))?
                    .data,
                raw
            );
        }
        Ok(())
    }

    #[test]
    fn decoder_preserves_filter_slot_alignment_and_rejects_unknown_stages() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;

        // Two rows of three samples, encoded with the PNG Up filter.
        let encoded = encode_flate(&[2, 10, 20, 30, 2, 5, 6, 7], crate::FlateLevel::SIZE)?;
        let mut ascii = Vec::with_capacity(encoded.len() * 2 + 1);
        for byte in encoded {
            ascii.extend([HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]]);
        }
        ascii.push(b'>');
        let ascii = ascii.as_slice();
        let name = |value: &[u8]| OwnedObject::Name(value.to_vec());
        let params = OwnedObject::Dictionary(OwnedDictionary::from([
            (b"Predictor".to_vec(), OwnedObject::Integer(12)),
            (b"Columns".to_vec(), OwnedObject::Integer(3)),
        ]));
        let dictionary = |filters, parameters| {
            OwnedDictionary::from([
                (b"Filter".to_vec(), OwnedObject::array(filters)),
                (b"DecodeParms".to_vec(), OwnedObject::array(parameters)),
            ])
        };
        let valid = dictionary(
            vec![name(b"AHx"), name(b"Fl")],
            vec![OwnedObject::Null, params.clone()],
        );
        let expected = [10, 20, 30, 15, 26, 37];
        assert_eq!(decode_stream(&document, &valid, ascii)?, expected);
        assert_eq!(
            decode_image_stream(&document, &valid, ascii, &image_params(3, 2, 8, 1))?.data,
            expected
        );

        for malformed in [
            dictionary(
                vec![name(b"AHx"), name(b"UnknownFilter"), name(b"Fl")],
                vec![OwnedObject::Null, OwnedObject::Null, params.clone()],
            ),
            dictionary(
                vec![name(b"AHx"), OwnedObject::Integer(7), name(b"Fl")],
                vec![OwnedObject::Null, OwnedObject::Null, params.clone()],
            ),
            dictionary(
                vec![name(b"AHx"), name(b"Fl")],
                vec![OwnedObject::Null, OwnedObject::Integer(7)],
            ),
            dictionary(
                vec![name(b"AHx"), name(b"Fl")],
                vec![OwnedObject::Null, params.clone(), OwnedObject::Null],
            ),
            dictionary(
                vec![name(b"AHx"), name(b"Crypt"), name(b"Fl")],
                vec![OwnedObject::Null, OwnedObject::Null, params],
            ),
        ] {
            assert!(decode_stream(&document, &malformed, ascii).is_err());
            assert!(
                decode_image_stream(&document, &malformed, ascii, &image_params(3, 2, 8, 1))
                    .is_err()
            );
        }
        let unknown = OwnedDictionary::from([(b"Filter".to_vec(), name(b"UnknownFilter"))]);
        assert!(decode_stream(&document, &unknown, b"not decoded").is_err());
        Ok(())
    }

    #[test]
    fn complete_byte_filter_pipeline_rejects_recoverable_wrappers() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let dictionary = OwnedDictionary::from([(
            b"Filter".to_vec(),
            OwnedObject::array(vec![
                OwnedObject::Name(b"AHx".to_vec()),
                OwnedObject::Name(b"RL".to_vec()),
            ]),
        )]);
        assert_eq!(decode_stream(&document, &dictionary, b"01414280>")?, b"AB");
        for malformed in [
            b"01414280".as_slice(),
            b"014180>",
            b"014142",
            b"0141428000>",
        ] {
            assert!(decode_stream(&document, &dictionary, malformed).is_err());
        }
        // The ordinary decoder deliberately recovers the absent terminator.
        assert_eq!(
            InlineFilterConfiguration::from_dictionary(&dictionary)?
                .decode(&document, Cow::Borrowed(b"01414280"))?,
            b"AB"
        );
        Ok(())
    }

    #[test]
    fn verified_flate_requires_complete_predictor_rows() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        )?;
        let document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let mut dictionary = OwnedDictionary::from([
            (
                b"Filter".to_vec(),
                OwnedObject::Name(b"FlateDecode".to_vec()),
            ),
            (
                b"DecodeParms".to_vec(),
                OwnedObject::Dictionary(OwnedDictionary::from([
                    (b"Predictor".to_vec(), OwnedObject::Integer(12)),
                    (b"Columns".to_vec(), OwnedObject::Integer(3)),
                ])),
            ),
        ]);
        let valid = encode_flate(&[2, 10, 20, 30, 2, 5, 6, 7], crate::FlateLevel::SIZE)?;
        assert_eq!(
            decode_stream(&document, &dictionary, &valid)?,
            [10, 20, 30, 15, 26, 37]
        );
        for raw in [
            &[2, 10, 20][..],
            &[5, 10, 20, 30][..],
            &[2, 10, 20, 30, 2][..],
        ] {
            let encoded = encode_flate(raw, crate::FlateLevel::SIZE)?;
            assert!(decode_stream(&document, &dictionary, &encoded).is_err());
            assert!(
                decode_image_stream(&document, &dictionary, &encoded, &image_params(3, 1, 8, 1))
                    .is_err()
            );
        }
        let params = dictionary
            .get_mut(b"DecodeParms".as_slice())
            .and_then(OwnedObject::as_dictionary_mut)
            .ok_or_else(|| Error::Invalid("fixture predictor dictionary missing".into()))?;
        params.insert(b"Predictor".to_vec(), OwnedObject::Integer(2));
        let valid = encode_flate(&[10, 10, 10, 15, 11, 11], crate::FlateLevel::SIZE)?;
        assert_eq!(
            decode_stream(&document, &dictionary, &valid)?,
            [10, 20, 30, 15, 26, 37]
        );
        let partial = encode_flate(&[1, 2, 3, 4], crate::FlateLevel::SIZE)?;
        assert!(decode_stream(&document, &dictionary, &partial).is_err());
        Ok(())
    }

    #[test]
    fn capped_lengths_match_scalar_exact_at_overflow_boundaries() -> Result<()> {
        let mut random = vec![0_u8; 2 * 1024 * 1024];
        let mut state = 0x0123_4567_89ab_cdef_u64;
        for byte in &mut random {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state.to_le_bytes()[0];
        }
        let buffers = [
            Vec::new(),
            b"short hello".to_vec(),
            b"BT /F1 12 Tf (hello) Tj ET".repeat(100),
            vec![0_u8; 4 * 1024 * 1024],
            random,
            (0_u8..=255).cycle().take(128 * 1024).collect(),
        ];
        let inputs = buffers.iter().map(Vec::as_slice).collect::<Vec<_>>();

        for level in [crate::FlateLevel::PROCESSING, crate::FlateLevel::SIZE] {
            let canonical = inputs
                .iter()
                .map(|input| encode_flate(input, level))
                .collect::<Result<Vec<_>>>()?;
            let exact = canonical.iter().map(Vec::len).collect::<Vec<_>>();
            for adjustment in [-1_i64, 0, 1, 1024] {
                let caps = exact
                    .iter()
                    .map(|&size| match adjustment {
                        -1 => size.saturating_sub(1),
                        0 => size,
                        1 => size.saturating_add(1),
                        1024 => size.saturating_add(1024),
                        _ => unreachable!("test adjustment is from fixed cases"),
                    })
                    .collect::<Vec<_>>();
                let expected = exact
                    .iter()
                    .zip(&caps)
                    .map(|(&size, &cap)| (size <= cap).then_some(size))
                    .collect::<Vec<_>>();
                for workers in [1, 4] {
                    let encoder = FlateBatchEncoder::new(
                        std::num::NonZeroUsize::new(workers).unwrap_or(std::num::NonZeroUsize::MIN),
                    )?;
                    let capped = encoder.encode_many_capped(&inputs, &caps, level)?;
                    let expected_bytes = canonical
                        .iter()
                        .zip(&caps)
                        .map(|(bytes, &cap)| (bytes.len() <= cap).then(|| bytes.clone()))
                        .collect::<Vec<_>>();
                    assert_eq!(
                        capped,
                        expected_bytes,
                        "capped bytes: level={}, adjustment={adjustment}, workers={workers}",
                        level.value()
                    );
                    assert_eq!(
                        encoder.encode_many_capped_lengths(&inputs, &caps, level)?,
                        expected,
                        "capped lengths: level={}, adjustment={adjustment}, workers={workers}",
                        level.value()
                    );
                }
                let scalar = inputs
                    .iter()
                    .zip(&caps)
                    .map(|(&input, &cap)| flate_capped_encoded_len(input, cap, level))
                    .collect::<Result<Vec<_>>>()?;
                assert_eq!(scalar, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn batch_encoder_is_byte_exact_across_worker_counts() -> Result<()> {
        let buffers = [
            b"BT /F1 12 Tf (hello) Tj ET".repeat(64),
            (0_u8..=255).cycle().take(256 * 1024).collect::<Vec<_>>(),
            vec![0_u8; 1024 * 1024],
            b"pdf-redox-zlib-batch/".repeat(40_000),
        ];
        let inputs = buffers.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let serial = FlateBatchEncoder::new(std::num::NonZeroUsize::MIN)?;
        let parallel = FlateBatchEncoder::new(
            std::num::NonZeroUsize::new(4).unwrap_or(std::num::NonZeroUsize::MIN),
        )?;

        let limits = inputs
            .iter()
            .map(|input| zlib_rs::compress_bound(input.len()))
            .collect::<Vec<_>>();
        for level in [crate::FlateLevel::PROCESSING, crate::FlateLevel::SIZE] {
            assert_eq!(
                parallel.encode_many_capped(&inputs, &limits, level)?,
                serial.encode_many_capped(&inputs, &limits, level)?
            );
        }
        Ok(())
    }
}

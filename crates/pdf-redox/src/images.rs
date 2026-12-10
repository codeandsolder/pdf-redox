use crate::{
    EditDocument, Error, ObjectHandle, OwnedDictionary, OwnedObject, Result, StreamData,
    content::{
        object_subtype, page_xobject_bindings, resolved_bool, resolved_integer, resolved_name,
        resolved_non_null, resolved_number, resource_xobject_bindings,
    },
    content_scopes::{ContentScopes, ResourceOwnerPaths, ResourceOwnerProperties},
    direct_object::DirectPathStep,
    paper_indexed,
    source::{CurrentChildKey, CurrentChildren, CurrentValue},
    stream_codec::{
        decode_image_stream, decode_stream, encode_flate, is_unfiltered_or_lone_flate,
        packed_image_bytes,
    },
};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image as ResizeImage,
};
use hayro_syntax::object::stream::ImageDecodeParams;
use libjpeg_turbo_rs::{
    PixelFormat, Subsampling, compress,
    encode::tables::{
        STD_CHROMINANCE_QUANT_TABLE, STD_LUMINANCE_QUANT_TABLE, quality_scale_quant_table,
    },
    read_coefficients,
};
use smallvec::SmallVec;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

const LOCAL_PALETTE_LAYER_OVERHEAD_BYTES: usize = 512;
const LOCAL_PALETTE_FORM_OVERHEAD_BYTES: usize = 256;
const LOCAL_PALETTE_ALLOWED_SOURCE_KEYS: [&[u8]; 10] = [
    b"Type",
    b"Subtype",
    b"Width",
    b"Height",
    b"ColorSpace",
    b"BitsPerComponent",
    b"Filter",
    b"DecodeParms",
    b"SMask",
    b"Length",
];
const OPAQUE_SMASK_ALLOWED_KEYS: [&[u8]; 9] = [
    b"Type",
    b"Subtype",
    b"Width",
    b"Height",
    b"ColorSpace",
    b"BitsPerComponent",
    b"Filter",
    b"DecodeParms",
    b"Length",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageResizeEncoding {
    Jpeg,
    Flate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageResizeTarget {
    pub width: u32,
    pub height: u32,
    pub encoding: ImageResizeEncoding,
}

impl ImageResizeTarget {
    pub const fn jpeg(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            encoding: ImageResizeEncoding::Jpeg,
        }
    }

    pub const fn flate(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            encoding: ImageResizeEncoding::Flate,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageOptimizationOptions {
    pub min_width: u32,
    pub min_height: u32,
    pub min_area: u32,
    pub inline_min_bytes: usize,
    pub keep_inline_images: bool,
    pub jpeg_quality: u8,
    pub min_savings_bytes: u64,
    pub min_savings_percent: u8,
}

impl Default for ImageOptimizationOptions {
    fn default() -> Self {
        Self {
            min_width: 128,
            min_height: 128,
            min_area: 16_384,
            inline_min_bytes: 1_024,
            keep_inline_images: false,
            jpeg_quality: 75,
            min_savings_bytes: 1,
            min_savings_percent: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageOptimizationStats {
    pub images_optimized: usize,
    pub paper_indexed_images: usize,
    pub paper_indexed_layered_images: usize,
    pub paper_indexed_residual_images: usize,
    pub images_resized: usize,
    pub jpeg_images_resized: usize,
    pub flate_images_resized: usize,
    pub original_encoded_bytes: u64,
    pub optimized_encoded_bytes: u64,
    pub original_pixels: u64,
    pub optimized_pixels: u64,
    pub references_reused: usize,
}

impl ImageOptimizationStats {
    pub const fn saved_bytes(self) -> u64 {
        self.original_encoded_bytes
            .saturating_sub(self.optimized_encoded_bytes)
    }
}

#[derive(Debug)]
struct LayeredIndexedLayerTransform {
    encoded: Vec<u8>,
    palette: Vec<u8>,
}

#[derive(Debug)]
struct ResidualIndexedTransform {
    base_encoded: Vec<u8>,
    base_palette: Vec<u8>,
    residual_encoded: Vec<u8>,
    residual_palette: Vec<u8>,
    base_color_space: OwnedObject,
}

#[derive(Debug)]
enum LayeredIndexedTransform {
    Local {
        layers: Vec<LayeredIndexedLayerTransform>,
        base_color_space: OwnedObject,
    },
    Residual(ResidualIndexedTransform),
}

#[derive(Debug)]
struct ImageTransform {
    encoded: Vec<u8>,
    width: u32,
    height: u32,
    filter: Vec<u8>,
    color_space: Option<OwnedObject>,
    layered_indexed: Option<LayeredIndexedTransform>,
    original_encoded_bytes: u64,
    optimized_encoded_bytes: u64,
    original_pixels: u64,
    optimized_pixels: u64,
    resized: bool,
    paper_indexed: bool,
    encoding: ImageResizeEncoding,
}

pub fn encode_jpeg_raster(
    width: u32,
    height: u32,
    components: usize,
    data: &[u8],
    jpeg_quality: u8,
) -> Result<Vec<u8>> {
    let pixel_format = match components {
        1 => PixelFormat::Grayscale,
        3 => PixelFormat::Rgb,
        4 => PixelFormat::Cmyk,
        _ => {
            return Err(Error::Invalid(format!(
                "JPEG raster encoding supports 1, 3, or 4 components, got {components}"
            )));
        }
    };
    let width_usize = usize::try_from(width)
        .map_err(|_| Error::Invalid("JPEG width exceeds usize".to_owned()))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| Error::Invalid("JPEG height exceeds usize".to_owned()))?;
    let expected = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(components))
        .ok_or_else(|| Error::Invalid("JPEG raster dimensions overflow".to_owned()))?;
    if data.len() != expected {
        return Err(Error::Invalid(format!(
            "JPEG raster buffer length {} does not match expected {expected}",
            data.len()
        )));
    }
    let subsampling = if pixel_format == PixelFormat::Cmyk {
        Subsampling::S444
    } else {
        Subsampling::S420
    };
    compress(
        data,
        width_usize,
        height_usize,
        pixel_format,
        jpeg_quality.clamp(1, 100),
        subsampling,
    )
    .map_err(|error| Error::Invalid(format!("JPEG encode failed: {error}")))
}

fn is_image_value(document: &EditDocument, object: &OwnedObject) -> Result<bool> {
    let OwnedObject::Stream { dictionary, .. } = object else {
        return Ok(false);
    };
    let Some(subtype) = dictionary.get(b"Subtype".as_slice()) else {
        return Ok(false);
    };
    Ok(
        matches!(document.resolve_owned_value(subtype)?, Some(OwnedObject::Name(name)) if name == b"Image"),
    )
}

fn accumulate_xobject_bindings(
    document: &EditDocument,
    xobjects: &BTreeMap<Vec<u8>, ObjectHandle>,
    counts: &mut BTreeMap<ObjectHandle, usize>,
    forms: &mut VecDeque<(ObjectHandle, BTreeMap<Vec<u8>, ObjectHandle>)>,
) -> Result<()> {
    for handle in xobjects.values().copied() {
        match object_subtype(document, handle)?.as_deref() {
            Some(b"Image") => *counts.entry(handle).or_default() += 1,
            Some(b"Form") => forms.push_back((handle, xobjects.clone())),
            _ => {}
        }
    }
    Ok(())
}

fn image_binding_counts(
    document: &EditDocument,
    pages: &[ObjectHandle],
) -> Result<BTreeMap<ObjectHandle, usize>> {
    let mut counts = BTreeMap::new();
    for &page in pages {
        let page_xobjects = page_xobject_bindings(document, page)?.handles;
        let mut forms = VecDeque::new();
        accumulate_xobject_bindings(document, &page_xobjects, &mut counts, &mut forms)?;
        let mut seen_forms = HashSet::new();
        while let Some((form, inherited_xobjects)) = forms.pop_front() {
            if !seen_forms.insert(form) {
                continue;
            }
            let Some(object) = document.current_value(form)? else {
                continue;
            };
            if !object.has_dictionary() {
                continue;
            }
            let xobjects = if let Some(resources) = object.dictionary_entry(b"Resources") {
                resource_xobject_bindings(document, Some(resources))?.handles
            } else {
                inherited_xobjects
            };
            accumulate_xobject_bindings(document, &xobjects, &mut counts, &mut forms)?;
        }
    }
    Ok(counts)
}

pub fn dimension(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    key: &[u8],
) -> Result<Option<u32>> {
    Ok(resolved_integer(document, dictionary.get(key))?
        .and_then(|value| u32::try_from(value).ok())
        .filter(|&value| value != 0))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BindingScope {
    ResourceOwner(ResourceOwnerProperties),
    Resources,
    XObjects,
    XObjectEntry,
    Other,
}

impl BindingScope {
    fn child(self, key: &CurrentChildKey<'_>) -> Self {
        match (self, key) {
            (Self::ResourceOwner(properties), CurrentChildKey::Dictionary(name))
                if properties.accepts(name.as_ref()) =>
            {
                Self::Resources
            }
            (Self::Resources, CurrentChildKey::Dictionary(name)) if name.as_ref() == b"XObject" => {
                Self::XObjects
            }
            (Self::XObjects, CurrentChildKey::Dictionary(_)) => Self::XObjectEntry,
            _ => Self::Other,
        }
    }

    fn container(self, object: &CurrentValue<'_>, owner: Option<ResourceOwnerProperties>) -> Self {
        if matches!(self, Self::Resources | Self::XObjects) && object.is_dictionary() {
            return self;
        }
        owner
            .filter(|_| object.has_dictionary())
            .map_or(Self::Other, Self::ResourceOwner)
    }
}

/// Follow all incoming graph roles, including aliases. A shared dictionary
/// reached both as a resource map and through another semantic property is
/// visited in both roles; one non-binding use is sufficient to block an
/// lossy image transformation. The finite role state space also bounds cycles.
fn non_xobject_reference_targets(document: &EditDocument) -> Result<HashSet<ObjectHandle>> {
    let (pages, nodes) = crate::preservation::preservation_page_tree_targets(document)?;
    let graph = ContentScopes::collect(document, &pages, &nodes)?;
    let roots = document.output_roots();
    let mut unsafe_targets = roots.iter().copied().collect::<HashSet<_>>();
    let mut pending = roots
        .into_iter()
        .map(|handle| (handle, BindingScope::Other))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    while let Some((handle, scope)) = pending.pop() {
        if !seen.insert((handle, scope)) {
            continue;
        }
        let Some(object) = document.current_value(handle)? else {
            continue;
        };
        walk_binding_roles(
            object,
            scope,
            graph.resource_owners(handle),
            |target, scope| {
                if scope != BindingScope::XObjectEntry {
                    unsafe_targets.insert(target);
                }
                if !seen.contains(&(target, scope)) {
                    pending.push((target, scope));
                }
            },
        );
    }
    Ok(unsafe_targets)
}

/// Keep one cursor per active direct container. Only roots containing a
/// semantic resource owner need direct-path tracking at all.
fn walk_binding_roles(
    object: CurrentValue<'_>,
    scope: BindingScope,
    owners: Option<&ResourceOwnerPaths>,
    mut visit: impl FnMut(ObjectHandle, BindingScope),
) {
    let mut path = Vec::new();
    let mut frames = SmallVec::<[(CurrentChildren<'_>, BindingScope); 4]>::new();
    let mut next = Some((object, scope));
    loop {
        if let Some((value, scope)) = next.take() {
            if let Some(target) = value.reference() {
                visit(target, scope);
                path.pop();
            } else if let Some(children) = value.children(true) {
                let owner = owners.and_then(|owners| owners.get(path.as_slice()).copied());
                frames.push((children, scope.container(&value, owner)));
            } else {
                path.pop();
            }
        }
        let Some((children, scope)) = frames.last_mut() else {
            break;
        };
        if let Some((key, child)) = children.next() {
            let child_scope = scope.child(&key);
            if owners.is_some() {
                path.push(match key {
                    CurrentChildKey::Dictionary(key) => {
                        DirectPathStep::DictKey(key.as_ref().to_vec())
                    }
                    CurrentChildKey::Array(index) => DirectPathStep::ArrayIndex(index),
                });
            }
            next = Some((child, child_scope));
        } else {
            frames.pop();
            path.pop();
        }
    }
}

fn bpc_is_8(document: &EditDocument, dictionary: &OwnedDictionary) -> Result<bool> {
    Ok(matches!(
        document.resolve_owned_value(
            dictionary
                .get(b"BitsPerComponent".as_slice())
                .unwrap_or(&OwnedObject::Null)
        )?,
        Some(OwnedObject::Integer(8))
    ))
}

fn color_info(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
) -> Result<Option<(usize, PixelFormat, PixelType)>> {
    let Some(name) = resolved_name(document, dictionary.get(b"ColorSpace".as_slice()))? else {
        return Ok(None);
    };
    Ok(match name.as_slice() {
        b"DeviceGray" => Some((1, PixelFormat::Grayscale, PixelType::U8)),
        b"DeviceRGB" => Some((3, PixelFormat::Rgb, PixelType::U8x3)),
        b"DeviceCMYK" => Some((4, PixelFormat::Cmyk, PixelType::U8x4)),
        _ => None,
    })
}

fn indexed_rgb_base_color_space(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
) -> Result<Option<OwnedObject>> {
    let Some(source) = dictionary.get(b"ColorSpace".as_slice()) else {
        return Ok(None);
    };
    let Some(resolved_source) = document.resolve_owned_value(source)? else {
        return Ok(None);
    };
    if matches!(&resolved_source, OwnedObject::Name(name) if name.as_slice() == b"DeviceRGB") {
        return Ok(Some(source.clone()));
    }
    let OwnedObject::Array(values) = resolved_source else {
        return Ok(None);
    };
    if values.len() != 2 {
        return Ok(None);
    }
    let Some(OwnedObject::Name(kind)) = document.resolve_owned_value(&values[0])? else {
        return Ok(None);
    };
    if kind.as_slice() != b"ICCBased" {
        return Ok(None);
    }
    let Some(profile_value) = values.get(1) else {
        return Ok(None);
    };
    let Some(OwnedObject::Stream {
        dictionary: profile_dictionary,
        data,
    }) = document.resolve_owned_value(profile_value)?
    else {
        return Ok(None);
    };
    if profile_dictionary.contains_key(b"Range".as_slice())
        || resolved_number(document, profile_dictionary.get(b"N".as_slice()))? != Some(3.0)
    {
        return Ok(None);
    }
    let encoded = data.bytes(document.source())?;
    let Ok(profile) = decode_stream(document, &profile_dictionary, encoded.as_ref()) else {
        return Ok(None);
    };
    if profile.len() < 40
        || profile.get(16..20) != Some(b"RGB ".as_slice())
        || profile.get(36..40) != Some(b"acsp".as_slice())
    {
        return Ok(None);
    }
    Ok(Some(source.clone()))
}

fn source_filter(document: &EditDocument, dictionary: &OwnedDictionary) -> Result<Option<Vec<u8>>> {
    let Ok(config) = crate::stream_codec::InlineFilterConfiguration::from_dictionary(dictionary)
    else {
        return Ok(None);
    };
    config.single_filter_name(document)
}

fn indexed_color_space(base_color_space: OwnedObject, palette: &[u8]) -> Result<OwnedObject> {
    if palette.is_empty() || !palette.len().is_multiple_of(3) {
        return Err(Error::Invalid(
            "Indexed palette is empty or not RGB-aligned".to_owned(),
        ));
    }
    let colors = palette.len() / 3;
    if colors > 256 {
        return Err(Error::Invalid(
            "Indexed palette exceeds 256 colors".to_owned(),
        ));
    }
    let hival = i64::try_from(colors - 1)
        .map_err(|_| Error::Invalid("Indexed palette size exceeds i64".to_owned()))?;
    Ok(OwnedObject::array(vec![
        OwnedObject::Name(b"Indexed".to_vec()),
        base_color_space,
        OwnedObject::Integer(hival),
        OwnedObject::String(palette.to_vec()),
    ]))
}

fn indexed_color_space_with_transparent_zero(
    base_color_space: OwnedObject,
    palette: &[u8],
) -> Result<OwnedObject> {
    let mut lookup = vec![0_u8; 3];
    lookup.extend_from_slice(palette);
    let colors = lookup.len() / 3;
    let hival = colors
        .checked_sub(1)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| Error::Invalid("Indexed palette is empty or too large".to_owned()))?;
    if colors > 256 {
        return Err(Error::Invalid(
            "Indexed palette exceeds 256 colors".to_owned(),
        ));
    }
    Ok(OwnedObject::array(vec![
        OwnedObject::Name(b"Indexed".to_vec()),
        base_color_space,
        OwnedObject::Integer(hival),
        OwnedObject::String(lookup),
    ]))
}

/// Turn the replacement image layers into a unit-square Form `XObject`.
fn install_indexed_form_wrapper(
    document: &mut EditDocument,
    handle: ObjectHandle,
    resources: OwnedDictionary,
    content: Vec<u8>,
) -> Result<()> {
    *document.edit_handle(handle)? = OwnedObject::Stream {
        dictionary: OwnedDictionary::from([
            (b"Type".to_vec(), OwnedObject::Name(b"XObject".to_vec())),
            (b"Subtype".to_vec(), OwnedObject::Name(b"Form".to_vec())),
            (b"FormType".to_vec(), OwnedObject::Integer(1)),
            (
                b"BBox".to_vec(),
                OwnedObject::array(vec![
                    OwnedObject::Integer(0),
                    OwnedObject::Integer(0),
                    OwnedObject::Integer(1),
                    OwnedObject::Integer(1),
                ]),
            ),
            (
                b"Resources".to_vec(),
                OwnedObject::Dictionary(OwnedDictionary::from([(
                    b"XObject".to_vec(),
                    OwnedObject::Dictionary(resources),
                )])),
            ),
        ]),
        data: StreamData::Owned(content.into()),
    };
    Ok(())
}

/// Install one indexed image layer in a palette Form.
fn install_indexed_image_layer(
    document: &mut EditDocument,
    width: u32,
    height: u32,
    color_space: OwnedObject,
    encoded: Vec<u8>,
    transparent_zero: bool,
) -> ObjectHandle {
    let mut dictionary = OwnedDictionary::from([
        (b"Type".to_vec(), OwnedObject::Name(b"XObject".to_vec())),
        (b"Subtype".to_vec(), OwnedObject::Name(b"Image".to_vec())),
        (b"Width".to_vec(), OwnedObject::Integer(i64::from(width))),
        (b"Height".to_vec(), OwnedObject::Integer(i64::from(height))),
        (b"ColorSpace".to_vec(), color_space),
        (b"BitsPerComponent".to_vec(), OwnedObject::Integer(8)),
        (
            b"Filter".to_vec(),
            OwnedObject::Name(b"FlateDecode".to_vec()),
        ),
    ]);
    if transparent_zero {
        dictionary.insert(
            b"Mask".to_vec(),
            OwnedObject::array(vec![OwnedObject::Integer(0), OwnedObject::Integer(0)]),
        );
    }
    ObjectHandle::New(document.add_object(OwnedObject::Stream {
        dictionary,
        data: StreamData::Owned(encoded.into()),
    }))
}

fn install_local_layered_indexed_transform(
    document: &mut EditDocument,
    handle: ObjectHandle,
    width: u32,
    height: u32,
    layers: Vec<LayeredIndexedLayerTransform>,
    base_color_space: &OwnedObject,
) -> Result<()> {
    let mut resources = OwnedDictionary::new();
    let mut content = Vec::new();
    for (index, layer) in layers.into_iter().enumerate() {
        let name = format!("PdfRedoxLocalPalette{index}").into_bytes();
        let color_space =
            indexed_color_space_with_transparent_zero(base_color_space.clone(), &layer.palette)?;
        let child =
            install_indexed_image_layer(document, width, height, color_space, layer.encoded, true);
        resources.insert(name.clone(), OwnedObject::Reference(child));
        content.push(b'/');
        content.extend_from_slice(&name);
        content.extend_from_slice(b" Do\n");
    }

    install_indexed_form_wrapper(document, handle, resources, content)
}

fn install_residual_indexed_transform(
    document: &mut EditDocument,
    handle: ObjectHandle,
    width: u32,
    height: u32,
    transform: ResidualIndexedTransform,
) -> Result<()> {
    let base_name = b"PdfRedoxResidualBase".to_vec();
    let residual_name = b"PdfRedoxResidualCorrection".to_vec();
    let base_color_space =
        indexed_color_space(transform.base_color_space.clone(), &transform.base_palette)?;
    let residual_color_space = indexed_color_space_with_transparent_zero(
        transform.base_color_space,
        &transform.residual_palette,
    )?;
    let base = install_indexed_image_layer(
        document,
        width,
        height,
        base_color_space,
        transform.base_encoded,
        false,
    );
    let residual = install_indexed_image_layer(
        document,
        width,
        height,
        residual_color_space,
        transform.residual_encoded,
        true,
    );
    let resources = OwnedDictionary::from([
        (base_name.clone(), OwnedObject::Reference(base)),
        (residual_name.clone(), OwnedObject::Reference(residual)),
    ]);
    let mut content = Vec::new();
    for name in [&base_name, &residual_name] {
        content.push(b'/');
        content.extend_from_slice(name);
        content.extend_from_slice(b" Do\n");
    }
    install_indexed_form_wrapper(document, handle, resources, content)
}

fn install_layered_indexed_transform(
    document: &mut EditDocument,
    handle: ObjectHandle,
    width: u32,
    height: u32,
    transform: LayeredIndexedTransform,
) -> Result<()> {
    match transform {
        LayeredIndexedTransform::Local {
            layers,
            base_color_space,
        } => install_local_layered_indexed_transform(
            document,
            handle,
            width,
            height,
            layers,
            &base_color_space,
        ),
        LayeredIndexedTransform::Residual(transform) => {
            install_residual_indexed_transform(document, handle, width, height, transform)
        }
    }
}

fn install_transform(
    document: &mut EditDocument,
    handle: ObjectHandle,
    transform: ImageTransform,
) -> Result<()> {
    if let Some(layered) = transform.layered_indexed {
        return install_layered_indexed_transform(
            document,
            handle,
            transform.width,
            transform.height,
            layered,
        );
    }
    let object = document.edit_handle(handle)?;
    let OwnedObject::Stream { dictionary, data } = object else {
        return Ok(());
    };
    dictionary.insert(
        b"Width".to_vec(),
        OwnedObject::Integer(i64::from(transform.width)),
    );
    dictionary.insert(
        b"Height".to_vec(),
        OwnedObject::Integer(i64::from(transform.height)),
    );
    dictionary.insert(b"Filter".to_vec(), OwnedObject::Name(transform.filter));
    if let Some(color_space) = transform.color_space {
        dictionary.insert(b"ColorSpace".to_vec(), color_space);
    }
    dictionary.remove(b"DecodeParms".as_slice());
    dictionary.remove(b"Length".as_slice());
    *data = StreamData::Owned(transform.encoded.into());
    Ok(())
}

fn passes_savings(options: ImageOptimizationOptions, original: u64, optimized: usize) -> bool {
    let optimized = u64::try_from(optimized).unwrap_or(u64::MAX);
    let savings = original.saturating_sub(optimized);
    optimized < original
        && savings >= options.min_savings_bytes
        && u128::from(savings) * 100
            >= u128::from(original) * u128::from(options.min_savings_percent)
}

fn finalize_jpeg_candidate(
    encoded: Vec<u8>,
    original: u64,
    options: ImageOptimizationOptions,
) -> Option<Vec<u8>> {
    // Lossy eligibility is decided on the raw encoder output. Coefficient-preserving
    // entropy optimization may shrink an already-admitted JPEG, but must never make
    // a visually marginal candidate cross the material-savings threshold.
    if !passes_savings(options, original, encoded.len()) {
        return None;
    }
    Some(
        crate::jpeg_optimize::optimized_jpeg_bytes(&encoded)
            .filter(|optimized| optimized.len() < encoded.len())
            .unwrap_or(encoded),
    )
}

fn jpeg_transcode_candidate(
    decoded: &[u8],
    width: u32,
    height: u32,
    components: usize,
    original: u64,
    options: ImageOptimizationOptions,
) -> Result<Option<ImageTransform>> {
    let encoded = encode_jpeg_raster(width, height, components, decoded, options.jpeg_quality)?;
    let Some(encoded) = finalize_jpeg_candidate(encoded, original, options) else {
        return Ok(None);
    };
    let optimized_encoded_bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
    let pixels = u64::from(width) * u64::from(height);
    Ok(Some(ImageTransform {
        encoded,
        width,
        height,
        filter: b"DCTDecode".to_vec(),
        color_space: None,
        layered_indexed: None,
        original_encoded_bytes: original,
        optimized_encoded_bytes,
        original_pixels: pixels,
        optimized_pixels: pixels,
        resized: false,
        paper_indexed: false,
        encoding: ImageResizeEncoding::Jpeg,
    }))
}

fn paper_indexed_source_safe(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    source_filter: Option<&[u8]>,
) -> Result<bool> {
    if !matches!(source_filter, Some(b"FlateDecode" | b"Fl")) {
        return Ok(false);
    }
    for key in [
        b"Decode".as_slice(),
        b"Mask".as_slice(),
        b"SMask".as_slice(),
        b"SMaskInData".as_slice(),
    ] {
        if resolved_non_null(document, dictionary.get(key))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn redundant_opaque_smask(document: &EditDocument, dictionary: &OwnedDictionary) -> Result<bool> {
    let Some(smask) = dictionary.get(b"SMask".as_slice()) else {
        return Ok(true);
    };
    let Some(smask) = document.resolve_owned_value(smask)? else {
        return Ok(false);
    };
    let OwnedObject::Stream {
        dictionary: mask_dictionary,
        data,
    } = smask
    else {
        return Ok(match smask {
            OwnedObject::Null => true,
            OwnedObject::Name(name) => name.as_slice() == b"None",
            _ => false,
        });
    };
    if !mask_dictionary
        .keys()
        .all(|key| OPAQUE_SMASK_ALLOWED_KEYS.contains(&key.as_slice()))
        || resolved_name(document, mask_dictionary.get(b"Subtype".as_slice()))?.as_deref()
            != Some(b"Image")
        || resolved_name(document, mask_dictionary.get(b"ColorSpace".as_slice()))?.as_deref()
            != Some(b"DeviceGray")
        || !bpc_is_8(document, &mask_dictionary)?
        || !mask_dictionary.contains_key(b"Filter".as_slice())
        || !is_unfiltered_or_lone_flate(document, &mask_dictionary)?
    {
        return Ok(false);
    }
    let Some(width) = dimension(document, &mask_dictionary, b"Width")? else {
        return Ok(false);
    };
    let Some(height) = dimension(document, &mask_dictionary, b"Height")? else {
        return Ok(false);
    };
    let encoded = data.bytes(document.source())?;
    let params = ImageDecodeParams {
        width,
        height,
        bpc: Some(8),
        num_components: Some(1),
        ..Default::default()
    };
    let Ok(decoded) = decode_image_stream(document, &mask_dictionary, encoded.as_ref(), &params)
    else {
        return Ok(false);
    };
    Ok(decoded.embedded_alpha.is_none()
        && packed_image_bytes(width, height, 8, 1) == Some(decoded.data.len())
        && decoded.data.iter().all(|&sample| sample == u8::MAX))
}

fn paper_indexed_layered_source_safe(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
) -> Result<bool> {
    if !dictionary.contains_key(b"Filter".as_slice())
        || !is_unfiltered_or_lone_flate(document, dictionary)?
    {
        return Ok(false);
    }
    for key in [
        b"Decode".as_slice(),
        b"Mask".as_slice(),
        b"SMaskInData".as_slice(),
    ] {
        if resolved_non_null(document, dictionary.get(key))? {
            return Ok(false);
        }
    }
    if !redundant_opaque_smask(document, dictionary)? {
        return Ok(false);
    }
    Ok(dictionary
        .keys()
        .all(|key| LOCAL_PALETTE_ALLOWED_SOURCE_KEYS.contains(&key.as_slice())))
}

fn paper_indexed_candidate_transform(
    candidate: paper_indexed::IndexedPaperImage,
    width: u32,
    height: u32,
    original: u64,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
    base_color_space: OwnedObject,
) -> Result<Option<ImageTransform>> {
    let encoded = encode_flate(&candidate.indices, flate_level)?;
    // Binary lookup strings are serialized as hexadecimal by the compact writer.
    // Account for that representation conservatively in both admission and stats.
    let palette_cost = candidate.palette.len().saturating_mul(2).saturating_add(2);
    let optimized_payload = encoded.len().saturating_add(palette_cost);
    if !passes_savings(options, original, optimized_payload) {
        return Ok(None);
    }
    let hival = candidate.palette.len() / 3;
    let Some(hival) = hival
        .checked_sub(1)
        .and_then(|value| i64::try_from(value).ok())
    else {
        return Ok(None);
    };
    let color_space = OwnedObject::array(vec![
        OwnedObject::Name(b"Indexed".to_vec()),
        base_color_space,
        OwnedObject::Integer(hival),
        OwnedObject::String(candidate.palette),
    ]);
    let pixels = u64::from(width) * u64::from(height);
    Ok(Some(ImageTransform {
        encoded,
        width,
        height,
        filter: b"FlateDecode".to_vec(),
        color_space: Some(color_space),
        layered_indexed: None,
        original_encoded_bytes: original,
        optimized_encoded_bytes: u64::try_from(optimized_payload).unwrap_or(u64::MAX),
        original_pixels: pixels,
        optimized_pixels: pixels,
        resized: false,
        paper_indexed: true,
        encoding: ImageResizeEncoding::Flate,
    }))
}

fn paper_indexed_transform(
    decoded: &[u8],
    width: u32,
    height: u32,
    original: u64,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
    base_color_space: OwnedObject,
) -> Result<Option<ImageTransform>> {
    let Some(candidate) = paper_indexed::quantize_rgb(decoded) else {
        return Ok(None);
    };
    paper_indexed_candidate_transform(
        candidate,
        width,
        height,
        original,
        options,
        flate_level,
        base_color_space,
    )
}

fn paper_indexed_foreground_transform(
    decoded: &[u8],
    width: u32,
    height: u32,
    original: u64,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
    base_color_space: OwnedObject,
) -> Result<Option<ImageTransform>> {
    let Some(candidate) = paper_indexed::quantize_rgb_foreground_weighted_or_residual(decoded)
    else {
        return Ok(None);
    };
    match candidate {
        paper_indexed::ForegroundIndexedPaperImage::Weighted(candidate) => {
            paper_indexed_candidate_transform(
                candidate,
                width,
                height,
                original,
                options,
                flate_level,
                base_color_space,
            )
        }
        paper_indexed::ForegroundIndexedPaperImage::Residual(candidate) => {
            let pixel_count = usize::try_from(width)
                .ok()
                .and_then(|width| {
                    usize::try_from(height)
                        .ok()
                        .and_then(|height| width.checked_mul(height))
                })
                .ok_or_else(|| Error::Invalid("residual palette dimensions overflow".to_owned()))?;
            if candidate.base_indices.len() != pixel_count
                || candidate.residual_indices.len() != pixel_count
                || candidate.base_palette.len() != 256 * 3
                || candidate.residual_palette.is_empty()
                || !candidate.residual_palette.len().is_multiple_of(3)
                || candidate.residual_palette.len() > 255 * 3
            {
                return Ok(None);
            }
            let base_encoded = encode_flate(&candidate.base_indices, flate_level)?;
            let residual_encoded = encode_flate(&candidate.residual_indices, flate_level)?;
            let base_palette_cost = candidate
                .base_palette
                .len()
                .saturating_mul(2)
                .saturating_add(2);
            let residual_palette_bytes = candidate.residual_palette.len().saturating_add(3);
            let residual_palette_cost = residual_palette_bytes.saturating_mul(2).saturating_add(2);
            let optimized_payload = LOCAL_PALETTE_FORM_OVERHEAD_BYTES
                .saturating_add(base_encoded.len())
                .saturating_add(base_palette_cost)
                .saturating_add(LOCAL_PALETTE_LAYER_OVERHEAD_BYTES)
                .saturating_add(residual_encoded.len())
                .saturating_add(residual_palette_cost)
                .saturating_add(LOCAL_PALETTE_LAYER_OVERHEAD_BYTES);
            if !passes_savings(options, original, optimized_payload) {
                return Ok(None);
            }
            let pixels = u64::from(width) * u64::from(height);
            Ok(Some(ImageTransform {
                encoded: Vec::new(),
                width,
                height,
                filter: Vec::new(),
                color_space: None,
                layered_indexed: Some(LayeredIndexedTransform::Residual(
                    ResidualIndexedTransform {
                        base_encoded,
                        base_palette: candidate.base_palette,
                        residual_encoded,
                        residual_palette: candidate.residual_palette,
                        base_color_space,
                    },
                )),
                original_encoded_bytes: original,
                optimized_encoded_bytes: u64::try_from(optimized_payload).unwrap_or(u64::MAX),
                original_pixels: pixels,
                optimized_pixels: pixels,
                resized: false,
                paper_indexed: true,
                encoding: ImageResizeEncoding::Flate,
            }))
        }
    }
}

fn paper_indexed_layered_transform(
    decoded: &[u8],
    width: u32,
    height: u32,
    original: u64,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
    base_color_space: OwnedObject,
) -> Result<Option<ImageTransform>> {
    let width_usize = usize::try_from(width)
        .map_err(|_| Error::Invalid("local palette width exceeds usize".to_owned()))?;
    let height_usize = usize::try_from(height)
        .map_err(|_| Error::Invalid("local palette height exceeds usize".to_owned()))?;
    let pixels = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| Error::Invalid("local palette dimensions overflow".to_owned()))?;

    for layer_count in paper_indexed::LOCAL_LAYER_COUNTS {
        for sample_factor in paper_indexed::LOCAL_QUANTIZER_SAMPLE_FACTORS {
            let Some(candidate) = paper_indexed::quantize_rgb_layer_count_with_sample_factor(
                decoded,
                width,
                height,
                layer_count,
                sample_factor,
            ) else {
                continue;
            };
            let mut layers = Vec::with_capacity(candidate.layers.len());
            let mut optimized_payload = LOCAL_PALETTE_FORM_OVERHEAD_BYTES;
            for layer in candidate.layers {
                let row_pixels = layer
                    .row_end
                    .checked_sub(layer.row_start)
                    .and_then(|rows| rows.checked_mul(width_usize))
                    .ok_or_else(|| Error::Invalid("local palette row range overflow".to_owned()))?;
                if layer.indices.len() != row_pixels {
                    return Ok(None);
                }
                let start = layer
                    .row_start
                    .checked_mul(width_usize)
                    .ok_or_else(|| Error::Invalid("local palette start overflow".to_owned()))?;
                let end = start
                    .checked_add(row_pixels)
                    .ok_or_else(|| Error::Invalid("local palette end overflow".to_owned()))?;
                let mut full_grid = vec![0_u8; pixels];
                for (output, &index) in full_grid
                    .get_mut(start..end)
                    .ok_or_else(|| Error::Invalid("local palette row range is invalid".to_owned()))?
                    .iter_mut()
                    .zip(&layer.indices)
                {
                    *output = index.checked_add(1).ok_or_else(|| {
                        Error::Invalid(
                            "local palette index exceeds reserved 8-bit range".to_owned(),
                        )
                    })?;
                }
                let encoded = encode_flate(&full_grid, flate_level)?;
                let palette_bytes = layer.palette.len().saturating_add(3);
                optimized_payload = optimized_payload
                    .saturating_add(encoded.len())
                    .saturating_add(palette_bytes.saturating_mul(2).saturating_add(2))
                    .saturating_add(LOCAL_PALETTE_LAYER_OVERHEAD_BYTES);
                layers.push(LayeredIndexedLayerTransform {
                    encoded,
                    palette: layer.palette,
                });
            }
            if !passes_savings(options, original, optimized_payload) {
                continue;
            }
            let pixel_count = u64::from(width) * u64::from(height);
            return Ok(Some(ImageTransform {
                encoded: Vec::new(),
                width,
                height,
                filter: Vec::new(),
                color_space: None,
                layered_indexed: Some(LayeredIndexedTransform::Local {
                    layers,
                    base_color_space,
                }),
                original_encoded_bytes: original,
                optimized_encoded_bytes: u64::try_from(optimized_payload).unwrap_or(u64::MAX),
                original_pixels: pixel_count,
                optimized_pixels: pixel_count,
                resized: false,
                paper_indexed: true,
                encoding: ImageResizeEncoding::Flate,
            }));
        }
    }
    Ok(None)
}

fn decoded_pixels(
    document: &EditDocument,
    image: &OwnedObject,
    width: u32,
    height: u32,
    components: usize,
) -> Result<Option<Vec<u8>>> {
    let OwnedObject::Stream { dictionary, data } = image else {
        return Ok(None);
    };
    let Ok(components) = u8::try_from(components) else {
        return Ok(None);
    };
    let Some(expected) = packed_image_bytes(width, height, 8, components) else {
        return Ok(None);
    };
    // These transforms retain separate PDF mask references but cannot retain
    // an alpha channel stored inside the image codec itself.
    if resolved_non_null(document, dictionary.get(b"SMaskInData".as_slice()))?
        && resolved_integer(document, dictionary.get(b"SMaskInData".as_slice()))? != Some(0)
    {
        return Ok(None);
    }
    let encoded = data.bytes(document.source())?;
    let params = ImageDecodeParams {
        width,
        height,
        bpc: Some(8),
        num_components: Some(components),
        ..Default::default()
    };
    let Ok(decoded) = decode_image_stream(document, dictionary, encoded.as_ref(), &params) else {
        return Ok(None);
    };
    Ok((expected == decoded.data.len()).then_some(decoded.data))
}

fn direct_jpeg_is_strictly_finer_than_target(
    encoded: &[u8],
    expected_components: usize,
    target_quality: u8,
) -> bool {
    if !matches!(expected_components, 1 | 3) {
        return false;
    }
    let Ok(coefficients) = read_coefficients(encoded) else {
        return false;
    };
    if coefficients.effective_precision() != 8
        || coefficients.components.len() != expected_components
    {
        return false;
    }

    let target_luma =
        quality_scale_quant_table(&STD_LUMINANCE_QUANT_TABLE, target_quality.clamp(1, 100));
    let target_chroma =
        quality_scale_quant_table(&STD_CHROMINANCE_QUANT_TABLE, target_quality.clamp(1, 100));
    let mut strictly_finer = false;
    for (component_index, component) in coefficients.components.iter().enumerate() {
        let Some(source) = coefficients
            .quant_tables
            .get(usize::from(component.quant_table_index))
        else {
            return false;
        };
        let target = if expected_components == 1 || component_index == 0 {
            &target_luma
        } else {
            &target_chroma
        };
        for (&source_value, &target_value) in source.iter().zip(target.iter()) {
            if source_value > target_value {
                return false;
            }
            strictly_finer |= source_value < target_value;
        }
    }
    strictly_finer
}

fn meets_image_optimization_size(
    width: u32,
    height: u32,
    options: ImageOptimizationOptions,
) -> bool {
    let area = u64::from(width) * u64::from(height);
    (options.min_width == 0 || width > options.min_width)
        && (options.min_height == 0 || height > options.min_height)
        && (options.min_area == 0 || area > u64::from(options.min_area))
}

/// A wrapped JPEG must pass exactly the same quantization and color
/// interpretation checks as a JPEG stored without an outer codec.
fn transcode_source_safe(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    source_bytes: std::borrow::Cow<'_, [u8]>,
    device_color: bool,
    components: usize,
    jpeg_quality: u8,
) -> Result<bool> {
    if resolved_bool(document, dictionary.get(b"ImageMask".as_slice()))?.unwrap_or(false) {
        return Ok(false);
    }
    if let Some(mask) = dictionary.get(b"Mask".as_slice())
        && let Some(mask) = document.resolve_current_value(CurrentValue::Owned(mask))?
        && !mask.is_null()
        && !mask.is_stream()
    {
        // Color-key transparency depends on exact samples.
        return Ok(false);
    }
    let Ok(config) = crate::stream_codec::InlineFilterConfiguration::from_dictionary(dictionary)
    else {
        return Ok(false);
    };
    let Ok(Some(pipeline)) = config.pipeline(document) else {
        return Ok(false);
    };
    if pipeline.contains_dct() {
        let Some(jpeg) = pipeline.dct_payload(document, source_bytes) else {
            return Ok(false);
        };
        if !device_color || jpeg.has_parameters() {
            return Ok(false);
        }
        if resolved_non_null(document, dictionary.get(b"Decode".as_slice()))? {
            return Ok(false);
        }
        if !direct_jpeg_is_strictly_finer_than_target(jpeg.bytes.as_ref(), components, jpeg_quality)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn transcode_image(
    document: &EditDocument,
    image: &OwnedObject,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
) -> Result<Option<ImageTransform>> {
    let OwnedObject::Stream { dictionary, data } = image else {
        return Ok(None);
    };
    let Some(width) = dimension(document, dictionary, b"Width")? else {
        return Ok(None);
    };
    let Some(height) = dimension(document, dictionary, b"Height")? else {
        return Ok(None);
    };
    if !bpc_is_8(document, dictionary)? {
        return Ok(None);
    }
    let device_color_info = color_info(document, dictionary)?;
    let indexed_base_color_space = indexed_rgb_base_color_space(document, dictionary)?;
    let components = match device_color_info.as_ref() {
        Some((components, _, _)) => *components,
        None if indexed_base_color_space.is_some() => 3,
        None => return Ok(None),
    };
    if !meets_image_optimization_size(width, height, options) {
        return Ok(None);
    }
    let source_filter = source_filter(document, dictionary)?;
    let source_bytes = data.bytes(document.source())?;
    let original = u64::try_from(source_bytes.len()).unwrap_or(u64::MAX);
    if !transcode_source_safe(
        document,
        dictionary,
        source_bytes,
        device_color_info.is_some(),
        components,
        options.jpeg_quality,
    )? {
        return Ok(None);
    }
    let Some(decoded) = decoded_pixels(document, image, width, height, components)? else {
        return Ok(None);
    };
    if device_color_info.is_some()
        && let Some(candidate) =
            jpeg_transcode_candidate(&decoded, width, height, components, original, options)?
    {
        return Ok(Some(candidate));
    }
    if components != 3 {
        return Ok(None);
    }
    let Some(indexed_base_color_space) = indexed_base_color_space else {
        return Ok(None);
    };
    if paper_indexed_source_safe(document, dictionary, source_filter.as_deref())?
        && let Some(candidate) = paper_indexed_transform(
            &decoded,
            width,
            height,
            original,
            options,
            flate_level,
            indexed_base_color_space.clone(),
        )?
    {
        return Ok(Some(candidate));
    }
    if !paper_indexed_layered_source_safe(document, dictionary)? {
        return Ok(None);
    }
    if let Some(candidate) = paper_indexed_layered_transform(
        &decoded,
        width,
        height,
        original,
        options,
        flate_level,
        indexed_base_color_space.clone(),
    )? {
        return Ok(Some(candidate));
    }
    paper_indexed_foreground_transform(
        &decoded,
        width,
        height,
        original,
        options,
        flate_level,
        indexed_base_color_space,
    )
}

pub fn resize_source_safe(
    document: &EditDocument,
    dictionary: &OwnedDictionary,
    encoding: ImageResizeEncoding,
) -> Result<bool> {
    if !bpc_is_8(document, dictionary)?
        || resolved_bool(document, dictionary.get(b"ImageMask".as_slice()))?.unwrap_or(false)
        || (resolved_non_null(document, dictionary.get(b"SMaskInData".as_slice()))?
            && resolved_integer(document, dictionary.get(b"SMaskInData".as_slice()))? != Some(0))
    {
        return Ok(false);
    }
    for key in [
        b"SMask".as_slice(),
        b"Mask".as_slice(),
        b"Decode".as_slice(),
    ] {
        if resolved_non_null(document, dictionary.get(key))? {
            return Ok(false);
        }
    }
    if encoding == ImageResizeEncoding::Jpeg
        && resolved_non_null(document, dictionary.get(b"DecodeParms".as_slice()))?
    {
        return Ok(false);
    }
    let Some(color) = resolved_name(document, dictionary.get(b"ColorSpace".as_slice()))? else {
        return Ok(false);
    };
    if !matches!(color.as_slice(), b"DeviceGray" | b"DeviceRGB") {
        return Ok(false);
    }
    let Some(filter) = source_filter(document, dictionary)? else {
        return Ok(false);
    };
    Ok(match encoding {
        ImageResizeEncoding::Jpeg => matches!(filter.as_slice(), b"DCTDecode" | b"DCT"),
        ImageResizeEncoding::Flate => matches!(filter.as_slice(), b"FlateDecode" | b"Fl"),
    })
}

fn resize_image(
    document: &EditDocument,
    image: &OwnedObject,
    options: ImageOptimizationOptions,
    target: ImageResizeTarget,
    flate_level: crate::FlateLevel,
) -> Result<Option<ImageTransform>> {
    let OwnedObject::Stream { dictionary, data } = image else {
        return Ok(None);
    };
    if !resize_source_safe(document, dictionary, target.encoding)? {
        return Ok(None);
    }
    let Some(width) = dimension(document, dictionary, b"Width")? else {
        return Ok(None);
    };
    let Some(height) = dimension(document, dictionary, b"Height")? else {
        return Ok(None);
    };
    let Some((components, _, pixel_type)) = color_info(document, dictionary)? else {
        return Ok(None);
    };
    let target_width = target.width.max(1).min(width);
    let target_height = target.height.max(1).min(height);
    if target_width == width && target_height == height {
        return Ok(None);
    }
    let Some(decoded) = decoded_pixels(document, image, width, height, components)? else {
        return Ok(None);
    };
    let source = ResizeImage::from_vec_u8(width, height, decoded, pixel_type)
        .map_err(|error| Error::Invalid(format!("invalid decoded image buffer: {error}")))?;
    let mut destination = ResizeImage::new(target_width, target_height, pixel_type);
    Resizer::new()
        .resize(
            &source,
            &mut destination,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3)),
        )
        .map_err(|error| Error::Invalid(format!("unable to resize image: {error}")))?;
    let (encoded, filter) = match target.encoding {
        ImageResizeEncoding::Jpeg => (
            encode_jpeg_raster(
                target_width,
                target_height,
                components,
                destination.buffer(),
                options.jpeg_quality,
            )?,
            b"DCTDecode".to_vec(),
        ),
        ImageResizeEncoding::Flate => (
            encode_flate(destination.buffer(), flate_level)?,
            b"FlateDecode".to_vec(),
        ),
    };
    let original = u64::try_from(data.bytes(document.source())?.len()).unwrap_or(u64::MAX);
    if !passes_savings(options, original, encoded.len()) {
        return Ok(None);
    }
    let optimized_encoded_bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
    Ok(Some(ImageTransform {
        encoded,
        width: target_width,
        height: target_height,
        filter,
        color_space: None,
        layered_indexed: None,
        original_encoded_bytes: original,
        optimized_encoded_bytes,
        original_pixels: u64::from(width) * u64::from(height),
        optimized_pixels: u64::from(target_width) * u64::from(target_height),
        resized: true,
        paper_indexed: false,
        encoding: target.encoding,
    }))
}

struct ImageTransformSafety<'a> {
    binding_count: usize,
    non_xobject_references: &'a mut Option<HashSet<ObjectHandle>>,
}

fn transform_one(
    document: &mut EditDocument,
    handle: ObjectHandle,
    options: ImageOptimizationOptions,
    target: Option<ImageResizeTarget>,
    flate_level: crate::FlateLevel,
    transform_safety: &mut ImageTransformSafety<'_>,
    stats: &mut ImageOptimizationStats,
) -> Result<bool> {
    let transform = {
        // Read source/overlay data only once and avoid cloning the entire
        // encoded payload, including images that fail eligibility checks.
        // End this borrow before editing or layered-reference installation.
        let Some(image) = document.current_owned_object_cow(handle)? else {
            return Ok(false);
        };
        if !is_image_value(document, &image)? {
            return Ok(false);
        }
        match target {
            Some(target) => resize_image(document, &image, options, target, flate_level)?,
            None => transcode_image(document, &image, options, flate_level)?,
        }
    };
    let Some(transform) = transform else {
        return Ok(false);
    };
    if transform.layered_indexed.is_some() && transform_safety.binding_count == 0 {
        return Ok(false);
    }
    if transform_safety.non_xobject_references.is_none() {
        *transform_safety.non_xobject_references = Some(non_xobject_reference_targets(document)?);
    }
    if transform_safety
        .non_xobject_references
        .as_ref()
        .is_some_and(|targets| targets.contains(&handle))
    {
        return Ok(false);
    }
    stats.images_optimized = stats.images_optimized.saturating_add(1);
    if transform.paper_indexed {
        stats.paper_indexed_images = stats.paper_indexed_images.saturating_add(1);
        match transform.layered_indexed.as_ref() {
            Some(LayeredIndexedTransform::Local { .. }) => {
                stats.paper_indexed_layered_images =
                    stats.paper_indexed_layered_images.saturating_add(1);
            }
            Some(LayeredIndexedTransform::Residual(_)) => {
                stats.paper_indexed_residual_images =
                    stats.paper_indexed_residual_images.saturating_add(1);
            }
            None => {}
        }
    }
    if transform.resized {
        stats.images_resized = stats.images_resized.saturating_add(1);
        match transform.encoding {
            ImageResizeEncoding::Jpeg => {
                stats.jpeg_images_resized = stats.jpeg_images_resized.saturating_add(1);
            }
            ImageResizeEncoding::Flate => {
                stats.flate_images_resized = stats.flate_images_resized.saturating_add(1);
            }
        }
    }
    stats.original_encoded_bytes = stats
        .original_encoded_bytes
        .saturating_add(transform.original_encoded_bytes);
    stats.optimized_encoded_bytes = stats
        .optimized_encoded_bytes
        .saturating_add(transform.optimized_encoded_bytes);
    stats.original_pixels = stats
        .original_pixels
        .saturating_add(transform.original_pixels);
    stats.optimized_pixels = stats
        .optimized_pixels
        .saturating_add(transform.optimized_pixels);
    install_transform(document, handle, transform)?;
    Ok(true)
}

pub fn optimize_images(
    document: &mut EditDocument,
    pages: &[ObjectHandle],
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
) -> Result<ImageOptimizationStats> {
    let binding_counts = image_binding_counts(document, pages)?;
    let mut non_xobject_references = None;
    let mut stats = ImageOptimizationStats::default();
    let images = document
        .reachable_streams_with_subtype(b"Image")?
        .into_iter()
        .collect::<BTreeSet<_>>();
    for image in images {
        let binding_count = binding_counts.get(&image).copied().unwrap_or(0);
        let mut transform_safety = ImageTransformSafety {
            binding_count,
            non_xobject_references: &mut non_xobject_references,
        };
        if transform_one(
            document,
            image,
            options,
            None,
            flate_level,
            &mut transform_safety,
            &mut stats,
        )? {
            stats.references_reused = stats.references_reused.saturating_add(
                binding_counts
                    .get(&image)
                    .copied()
                    .unwrap_or(1)
                    .saturating_sub(1),
            );
        }
    }
    Ok(stats)
}

pub fn optimize_images_with_resize_targets(
    document: &mut EditDocument,
    options: ImageOptimizationOptions,
    flate_level: crate::FlateLevel,
    targets: &HashMap<(ObjectHandle, ObjectHandle), ImageResizeTarget>,
) -> Result<ImageOptimizationStats> {
    let mut by_image = BTreeMap::<ObjectHandle, ImageResizeTarget>::new();
    let mut binding_counts = BTreeMap::<ObjectHandle, usize>::new();
    for (&(_page, image), &target) in targets {
        match by_image.get(&image).copied() {
            None => {
                by_image.insert(image, target);
            }
            Some(existing) if existing == target => {}
            Some(existing) => {
                by_image.insert(
                    image,
                    ImageResizeTarget {
                        width: existing.width.max(target.width),
                        height: existing.height.max(target.height),
                        encoding: existing.encoding,
                    },
                );
            }
        }
        *binding_counts.entry(image).or_default() += 1;
    }
    let mut stats = ImageOptimizationStats::default();
    let mut non_xobject_references = None;
    for (image, target) in by_image {
        let mut transform_safety = ImageTransformSafety {
            binding_count: 0,
            non_xobject_references: &mut non_xobject_references,
        };
        if transform_one(
            document,
            image,
            options,
            Some(target),
            flate_level,
            &mut transform_safety,
            &mut stats,
        )? {
            stats.references_reused = stats.references_reused.saturating_add(
                binding_counts
                    .get(&image)
                    .copied()
                    .unwrap_or(1)
                    .saturating_sub(1),
            );
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb_jpeg(quality: u8) -> Result<Vec<u8>> {
        let width = 64usize;
        let height = 64usize;
        let mut pixels = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                pixels.push(
                    u8::try_from(x * 255 / width)
                        .map_err(|_| Error::Invalid("test x gradient exceeds u8".to_owned()))?,
                );
                pixels.push(
                    u8::try_from(y * 255 / height)
                        .map_err(|_| Error::Invalid("test y gradient exceeds u8".to_owned()))?,
                );
                pixels.push(
                    u8::try_from((x + y) * 255 / (width + height)).map_err(|_| {
                        Error::Invalid("test diagonal gradient exceeds u8".to_owned())
                    })?,
                );
            }
        }
        compress(
            &pixels,
            width,
            height,
            PixelFormat::Rgb,
            quality,
            Subsampling::S420,
        )
        .map_err(|error| Error::Invalid(format!("test JPEG encode failed: {error}")))
    }

    fn assert_image_overlay_borrowed(document: &EditDocument, handle: ObjectHandle) -> Result<()> {
        let Some(crate::source::CurrentValue::Owned(OwnedObject::Stream {
            data: StreamData::Owned(bytes),
            ..
        })) = document.current_value(handle)?
        else {
            return Err(Error::Invalid("expected overlay-owned image stream".into()));
        };
        let Some(image) = document.current_owned_object_cow(handle)? else {
            return Err(Error::Invalid("overlay image missing".into()));
        };
        assert!(matches!(&image, std::borrow::Cow::Borrowed(_)));
        let OwnedObject::Stream { data, .. } = image.as_ref() else {
            return Err(Error::Invalid("overlay image is not a stream".into()));
        };
        let raw = data.bytes(document.source())?;
        assert_eq!(raw.as_ptr(), bytes.as_ptr());
        assert!(is_image_value(document, image.as_ref())?);
        assert_eq!(object_subtype(document, handle)?, Some(b"Image".to_vec()));
        Ok(())
    }

    #[test]
    fn image_optimizers_borrow_overlay_streams_and_preserve_exact_output() -> Result<()> {
        let jpeg = rgb_jpeg(100)?;
        let input = direct_jpeg_pdf(&jpeg, b"")?;
        let options = ImageOptimizationOptions {
            min_width: 0,
            min_height: 0,
            min_area: 0,
            min_savings_bytes: 1,
            min_savings_percent: 0,
            jpeg_quality: 85,
            ..ImageOptimizationOptions::default()
        };
        for entropy_only in [false, true] {
            let mut source = EditDocument::from_bytes(input.clone())?;
            let mut overlay = EditDocument::from_bytes(input.clone())?;
            let Some(&handle) = source.reachable_streams_with_subtype(b"Image")?.first() else {
                return Err(Error::Invalid(
                    "image fixture has no reachable image".into(),
                ));
            };
            let ObjectHandle::Existing(id) = handle else {
                return Err(Error::Invalid("image fixture used new object id".into()));
            };
            let raw = overlay.source().stream_data(id)?.into_owned();
            if let OwnedObject::Stream { data, .. } = overlay.edit_handle(handle)? {
                *data = StreamData::Owned(raw.into());
            }
            assert_image_overlay_borrowed(&overlay, handle)?;
            assert_eq!(
                crate::writer::write_pdf(&source)?,
                crate::writer::write_pdf(&overlay)?
            );
            assert_eq!(source.page_handles()?, overlay.page_handles()?);
            assert_eq!(
                image_binding_counts(&source, &source.page_handles()?)?,
                image_binding_counts(&overlay, &overlay.page_handles()?)?
            );
            assert_eq!(
                non_xobject_reference_targets(&source)?,
                non_xobject_reference_targets(&overlay)?
            );
            if entropy_only {
                let source_stats = crate::jpeg_optimize::optimize_jpeg_entropy(&mut source, 1, 0)?;
                let overlay_stats =
                    crate::jpeg_optimize::optimize_jpeg_entropy(&mut overlay, 1, 0)?;
                assert_eq!(source_stats, overlay_stats);
                assert_eq!(source_stats.streams_considered, 1);
            } else {
                let pages = source.page_handles()?;
                let source_stats =
                    optimize_images(&mut source, &pages, options, crate::FlateLevel::SIZE)?;
                let overlay_stats =
                    optimize_images(&mut overlay, &pages, options, crate::FlateLevel::SIZE)?;
                assert_eq!(source_stats, overlay_stats);
                assert_eq!(source_stats.images_optimized, 1);
            }
            let encoded = crate::writer::write_pdf(&source)?;
            assert_eq!(encoded, crate::writer::write_pdf(&overlay)?);
            let reparsed = EditDocument::from_bytes(encoded)?;
            assert_eq!(reparsed.reachable_streams_with_subtype(b"Image")?.len(), 1);
        }
        Ok(())
    }

    fn direct_jpeg_pdf(jpeg: &[u8], extra_image_dictionary: &[u8]) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q 64 0 0 64 0 0 cm /Im0 Do Q")?;
        let mut dictionary = b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode".to_vec();
        if !extra_image_dictionary.is_empty() {
            dictionary.push(b' ');
            dictionary.extend_from_slice(extra_image_dictionary);
        }
        pdf.stream(5, &dictionary, jpeg)?;
        pdf.finish(1)
    }

    fn unrelated_xobject_key_pdf(jpeg: &[u8]) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(
            1,
            b"<< /Type /Catalog /Pages 2 0 R /Private << /XObject << /Alias 5 0 R >> >> >>",
        )?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q 64 0 0 64 0 0 cm /Im0 Do Q")?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode",
            jpeg,
        )?;
        pdf.finish(1)
    }

    fn indirect_xobject_map_pdf(jpeg: &[u8]) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject 7 0 R >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q 64 0 0 64 0 0 cm /Im0 Do Q")?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode",
            jpeg,
        )?;
        pdf.object(7, b"<< /Im0 5 0 R >>")?;
        pdf.finish(1)
    }

    fn image_with_smask_pdf(jpeg: &[u8], mask_sample: u8) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Im0 5 0 R /Sm0 6 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q 64 0 0 64 0 0 cm /Im0 Do Q")?;
        pdf.stream(
            5,
            b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /SMask 6 0 R",
            jpeg,
        )?;
        let mask = encode_flate(&vec![mask_sample; 64 * 64], crate::FlateLevel::SIZE)?;
        pdf.stream(
            6,
            b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
            &mask,
        )?;
        pdf.finish(1)
    }

    fn icc_profile(data_space: [u8; 4]) -> Vec<u8> {
        let mut profile = vec![0_u8; 128];
        profile[0..4].copy_from_slice(&128_u32.to_be_bytes());
        profile[16..20].copy_from_slice(&data_space);
        profile[20..24].copy_from_slice(b"XYZ ");
        profile[36..40].copy_from_slice(b"acsp");
        profile
    }

    fn iccbased_flate_pdf(data_space: [u8; 4], indirect: bool) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;

        let width = 800_usize;
        let height = 700_usize;
        let rgb = paper_rgb(width, height);
        let encoded = encode_flate(&rgb, crate::FlateLevel::SIZE)?;
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 800 700] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>",
        )?;
        pdf.stream(4, b"", b"q 800 0 0 700 0 0 cm /Im0 Do Q")?;
        let color_space = if indirect {
            b"7 0 R".as_slice()
        } else {
            b"[/ICCBased 6 0 R]".as_slice()
        };
        let mut image_dictionary =
            b"/Type /XObject /Subtype /Image /Width 800 /Height 700 /ColorSpace ".to_vec();
        image_dictionary.extend_from_slice(color_space);
        image_dictionary.extend_from_slice(b" /BitsPerComponent 8 /Filter /FlateDecode");
        pdf.stream(5, &image_dictionary, &encoded)?;
        pdf.stream(6, b"/N 3", &icc_profile(data_space))?;
        if indirect {
            pdf.object(7, b"[/ICCBased 6 0 R]")?;
        }
        pdf.finish(1)
    }

    fn iccbased_flate_transform(
        data_space: [u8; 4],
        indirect: bool,
    ) -> Result<Option<ImageTransform>> {
        let document = EditDocument::from_bytes(iccbased_flate_pdf(data_space, indirect)?)?;
        let Some(handle) = document
            .reachable_streams_with_subtype(b"Image")?
            .into_iter()
            .next()
        else {
            return Err(Error::Invalid("ICC test image is unreachable".to_owned()));
        };
        let Some(image) = document.current_owned_object(handle)? else {
            return Err(Error::Invalid(
                "ICC test image object is missing".to_owned(),
            ));
        };
        transcode_image(
            &document,
            &image,
            ImageOptimizationOptions {
                min_width: 0,
                min_height: 0,
                min_area: 0,
                jpeg_quality: 85,
                min_savings_bytes: 1,
                min_savings_percent: 20,
                ..ImageOptimizationOptions::default()
            },
            crate::FlateLevel::SIZE,
        )
    }

    fn direct_jpeg_transform(
        jpeg: &[u8],
        extra_image_dictionary: &[u8],
    ) -> Result<Option<ImageTransform>> {
        let pdf = direct_jpeg_pdf(jpeg, extra_image_dictionary)?;
        let document = EditDocument::from_bytes(pdf)?;
        let Some(handle) = document
            .reachable_streams_with_subtype(b"Image")?
            .into_iter()
            .next()
        else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let Some(image) = document.current_owned_object(handle)? else {
            return Err(Error::Invalid("test image object is missing".to_owned()));
        };
        transcode_image(
            &document,
            &image,
            ImageOptimizationOptions {
                min_width: 0,
                min_height: 0,
                min_area: 0,
                jpeg_quality: 85,
                min_savings_bytes: 1,
                min_savings_percent: 0,
                ..ImageOptimizationOptions::default()
            },
            crate::FlateLevel::SIZE,
        )
    }

    fn paper_rgb(width: usize, height: usize) -> Vec<u8> {
        let mut rgb = vec![248_u8; width * height * 3];
        for y in 0..height {
            for x in 0..width {
                let offset = (y * width + x) * 3;
                if x % 97 < 4 || y % 113 < 3 {
                    let shade = u8::try_from((x + y) % 80).unwrap_or_default();
                    rgb[offset] = shade;
                    rgb[offset + 1] = shade;
                    rgb[offset + 2] = shade;
                } else if x % 211 < 8 && y % 173 < 12 {
                    rgb[offset] = 30;
                    rgb[offset + 1] = 80;
                    rgb[offset + 2] = 170;
                }
            }
        }
        rgb
    }

    #[test]
    fn entropy_optimization_cannot_admit_lossy_candidate() -> Result<()> {
        let raw = rgb_jpeg(85)?;
        let Some(entropy_optimized) = crate::jpeg_optimize::optimized_jpeg_bytes(&raw)
            .filter(|optimized| optimized.len() < raw.len())
        else {
            return Err(Error::Invalid(
                "test JPEG has no entropy-optimization opportunity".to_owned(),
            ));
        };
        let options = ImageOptimizationOptions {
            min_savings_bytes: 1,
            min_savings_percent: 20,
            ..ImageOptimizationOptions::default()
        };
        let raw_len = u64::try_from(raw.len())
            .map_err(|_| Error::Invalid("test JPEG length exceeds u64".to_owned()))?;
        let entropy_len = u64::try_from(entropy_optimized.len())
            .map_err(|_| Error::Invalid("optimized test JPEG length exceeds u64".to_owned()))?;
        let Some(original) =
            (raw_len.saturating_add(1)..=raw_len.saturating_mul(2)).find(|&size| {
                !passes_savings(options, size, raw.len())
                    && passes_savings(options, size, entropy_optimized.len())
            })
        else {
            return Err(Error::Invalid(format!(
                "unable to construct admission boundary for raw={raw_len}, entropy={entropy_len}"
            )));
        };

        assert!(!passes_savings(options, original, raw.len()));
        assert!(passes_savings(options, original, entropy_optimized.len()));
        assert!(finalize_jpeg_candidate(raw, original, options).is_none());
        Ok(())
    }

    #[test]
    fn singleton_dct_filter_preserves_pdf_specific_decoded_samples() -> Result<()> {
        let jpeg = rgb_jpeg(100)?;
        let mut document = EditDocument::from_bytes(direct_jpeg_pdf(&jpeg, b"")?)?;
        let Some(&handle) = document.reachable_streams_with_subtype(b"Image")?.first() else {
            return Err(Error::Invalid("image fixture is unreachable".into()));
        };
        let OwnedObject::Stream { dictionary, .. } = document.edit_handle(handle)? else {
            return Err(Error::Invalid("image fixture is not a stream".into()));
        };
        dictionary.insert(
            b"Filter".to_vec(),
            OwnedObject::array(vec![OwnedObject::Name(b"DCT".to_vec())]),
        );
        dictionary.insert(
            b"DecodeParms".to_vec(),
            OwnedObject::array(vec![OwnedObject::Dictionary(OwnedDictionary::from([(
                b"ColorTransform".to_vec(),
                OwnedObject::Integer(0),
            )]))]),
        );
        let params = hayro_syntax::object::stream::ImageDecodeParams {
            width: 64,
            height: 64,
            bpc: Some(8),
            num_components: Some(3),
            ..Default::default()
        };
        let decode = |data: &[u8]| {
            hayro_syntax::object::stream::decode_standalone_image_stream(
                b"<< /Filter [/DCT] /DecodeParms [<< /ColorTransform 0 >>] >>",
                data,
                &params,
            )
            .map_err(|error| Error::Invalid(format!("fixture JPEG decode failed: {error:?}")))
        };
        let expected = decode(&jpeg)?;
        let before = crate::writer::write_pdf(&document)?;
        let mut document = EditDocument::from_bytes(before)?;
        let stats = crate::jpeg_optimize::optimize_jpeg_entropy(&mut document, 1, 0)?;
        assert_eq!(stats.streams_considered, 1);
        assert_eq!(stats.streams_optimized, 1);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let Some(&image) = output.reachable_streams_with_subtype(b"Image")?.first() else {
            return Err(Error::Invalid("optimized image is unreachable".into()));
        };
        let Some(OwnedObject::Stream { dictionary, data }) = output.current_owned_object(image)?
        else {
            return Err(Error::Invalid("optimized image is not a stream".into()));
        };
        let raw = data.bytes(output.source())?;
        assert!(raw.len() < jpeg.len());
        assert_eq!(decode(raw.as_ref())?, expected);
        assert_eq!(
            source_filter(&output, &dictionary)?.as_deref(),
            Some(b"DCT".as_slice())
        );
        Ok(())
    }

    fn wrapped_jpeg_pdf(jpeg: &[u8], color_transform: bool) -> Result<Vec<u8>> {
        use crate::test_support::ClassicPdfBuilder;
        use std::io::Write as _;
        let compressed = encode_flate(jpeg, crate::FlateLevel::PROCESSING)?;
        let mut encoded = Vec::new();
        for byte in compressed {
            write!(&mut encoded, "{byte:02x}")?;
        }
        encoded.push(b'>');
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>")?;
        pdf.stream(4, b"", b"q 64 0 0 64 0 0 cm /Im0 Do Q")?;
        pdf.stream(5, b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter 6 0 R /DecodeParms 7 0 R", &encoded)?;
        pdf.object(6, b"[/AHx /Fl 8 0 R]")?;
        pdf.object(7, b"[null << /Predictor 1 >> 9 0 R]")?;
        pdf.object(8, b"/DCT")?;
        pdf.object(
            9,
            if color_transform {
                b"<< /ColorTransform 0 >>"
            } else {
                b"null"
            },
        )?;
        pdf.finish(1)
    }

    fn fixture_image(document: &EditDocument) -> Result<OwnedObject> {
        let handle = document
            .reachable_streams_with_subtype(b"Image")?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("fixture image missing".into()))?;
        document
            .current_owned_object(handle)?
            .ok_or_else(|| Error::Invalid("fixture image object missing".into()))
    }

    fn fixture_samples(document: &EditDocument) -> Result<Vec<u8>> {
        let image = fixture_image(document)?;
        decoded_pixels(document, &image, 64, 64, 3)?
            .ok_or_else(|| Error::Invalid("fixture image samples missing".into()))
    }

    #[test]
    fn wrapped_jpeg_quality_gate_cannot_be_bypassed() -> Result<()> {
        let document = EditDocument::from_bytes(wrapped_jpeg_pdf(&rgb_jpeg(85)?, false)?)?;
        let image = fixture_image(&document)?;
        let options = ImageOptimizationOptions {
            min_width: 0,
            min_height: 0,
            min_area: 0,
            jpeg_quality: 85,
            min_savings_bytes: 1,
            min_savings_percent: 0,
            ..ImageOptimizationOptions::default()
        };
        assert!(transcode_image(&document, &image, options, crate::FlateLevel::SIZE)?.is_none());
        Ok(())
    }

    #[test]
    fn wrapped_jpeg_scrub_and_entropy_preserve_pdf_samples_and_terminal_parameters() -> Result<()> {
        let jpeg = rgb_jpeg(100)?;
        let comment = [0xff, 0xfe, 0, 5, b'x', b'y', b'z'];
        let decorated = [&jpeg[..2], &comment, &jpeg[2..]].concat();
        let input = wrapped_jpeg_pdf(&decorated, true)?;
        let original = EditDocument::from_bytes(input.clone())?;
        let expected = fixture_samples(&original)?;
        let report = crate::analyze_pdf_preflight(&input)?.into_report();
        assert_eq!(
            report
                .risks
                .iter()
                .find(|risk| risk.kind == crate::RiskKind::JpegMetadata)
                .map(|risk| risk.count),
            Some(1)
        );

        for scrub in [false, true] {
            let mut document = EditDocument::from_bytes(input.clone())?;
            if scrub {
                let stats = crate::scrub::scrub_edit_document_cos_privacy(
                    &mut document,
                    &crate::PrivacyConfig {
                        strip_jpeg_metadata: true,
                        ..crate::PrivacyConfig::default()
                    },
                )?;
                assert_eq!(stats.jpeg_metadata_bytes_removed, comment.len());
            } else {
                let stats = crate::jpeg_optimize::optimize_jpeg_entropy(&mut document, 1, 0)?;
                assert_eq!(stats.streams_optimized, 1);
            }
            let output = EditDocument::from_bytes(document.write_compact()?)?;
            let OwnedObject::Stream { dictionary, data } = fixture_image(&output)? else {
                return Err(Error::Invalid("fixture image is not a stream".into()));
            };
            assert_eq!(
                source_filter(&output, &dictionary)?.as_deref(),
                Some(b"DCTDecode".as_slice())
            );
            let parameters = crate::content::resolved_dictionary(
                &output,
                dictionary.get(b"DecodeParms".as_slice()),
            )?
            .ok_or_else(|| Error::Invalid("terminal parameters lost".into()))?;
            assert_eq!(
                parameters.get(b"ColorTransform".as_slice()),
                Some(&OwnedObject::Integer(0))
            );
            assert_eq!(fixture_samples(&output)?, expected);
            let bytes = data.bytes(output.source())?;
            let metadata = crate::jpeg::jpeg_metadata(bytes.as_ref())
                .ok_or_else(|| Error::Invalid("JPEG marker parse failed".into()))?;
            assert_eq!(
                metadata.segments.iter().any(|marker| marker.code == 0xfe),
                !scrub
            );
            if scrub {
                assert_eq!(bytes.as_ref(), jpeg);
            }
        }
        Ok(())
    }

    #[test]
    fn direct_jpeg_quality_gate_is_monotone_and_idempotent() -> Result<()> {
        let q100 = rgb_jpeg(100)?;
        let q90 = rgb_jpeg(90)?;
        let q85 = rgb_jpeg(85)?;
        let q75 = rgb_jpeg(75)?;

        assert!(direct_jpeg_is_strictly_finer_than_target(&q100, 3, 85));
        assert!(direct_jpeg_is_strictly_finer_than_target(&q90, 3, 85));
        assert!(!direct_jpeg_is_strictly_finer_than_target(&q85, 3, 85));
        assert!(!direct_jpeg_is_strictly_finer_than_target(&q75, 3, 85));
        assert!(!direct_jpeg_is_strictly_finer_than_target(&q100, 4, 85));
        assert!(!direct_jpeg_is_strictly_finer_than_target(
            b"not jpeg",
            3,
            85
        ));
        Ok(())
    }

    #[test]
    fn layered_indexed_install_uses_unit_square_form_and_full_grid_children() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let mut document = EditDocument::from_bytes(direct_jpeg_pdf(&jpeg, b"")?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let Some(&image) = images.first() else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let pixels = 64_usize * 64;
        let first = encode_flate(&vec![1_u8; pixels], crate::FlateLevel::SIZE)?;
        let second = encode_flate(&vec![0_u8; pixels], crate::FlateLevel::SIZE)?;
        install_layered_indexed_transform(
            &mut document,
            image,
            64,
            64,
            LayeredIndexedTransform::Local {
                layers: vec![
                    LayeredIndexedLayerTransform {
                        encoded: first,
                        palette: vec![0_u8; 255 * 3],
                    },
                    LayeredIndexedLayerTransform {
                        encoded: second,
                        palette: vec![255_u8; 255 * 3],
                    },
                ],
                base_color_space: OwnedObject::Name(b"DeviceRGB".to_vec()),
            },
        )?;
        let Some(object) = document.current_owned_object(image)? else {
            return Err(Error::Invalid("installed Form is missing".to_owned()));
        };
        let OwnedObject::Stream { dictionary, data } = object else {
            return Err(Error::Invalid(
                "installed object is not a stream".to_owned(),
            ));
        };
        assert_eq!(
            resolved_name(&document, dictionary.get(b"Subtype".as_slice()))?.as_deref(),
            Some(b"Form".as_slice())
        );
        let Some(OwnedObject::Array(bbox)) = dictionary.get(b"BBox".as_slice()) else {
            return Err(Error::Invalid("installed Form has no BBox".to_owned()));
        };
        assert_eq!(
            bbox.as_slice(),
            &[
                OwnedObject::Integer(0),
                OwnedObject::Integer(0),
                OwnedObject::Integer(1),
                OwnedObject::Integer(1),
            ]
        );
        let StreamData::Owned(content) = data else {
            return Err(Error::Invalid(
                "installed Form content is not owned".to_owned(),
            ));
        };
        assert!(content.windows(3).any(|window| window == b" Do"));
        let Some(OwnedObject::Dictionary(resources)) = dictionary.get(b"Resources".as_slice())
        else {
            return Err(Error::Invalid("installed Form has no Resources".to_owned()));
        };
        let Some(OwnedObject::Dictionary(xobjects)) = resources.get(b"XObject".as_slice()) else {
            return Err(Error::Invalid(
                "installed Form has no XObject resources".to_owned(),
            ));
        };
        assert_eq!(xobjects.len(), 2);
        for child in xobjects.values() {
            let Some(OwnedObject::Stream { dictionary, .. }) =
                document.resolve_owned_value(child)?
            else {
                return Err(Error::Invalid(
                    "local palette child is not an image stream".to_owned(),
                ));
            };
            assert_eq!(
                resolved_name(&document, dictionary.get(b"Subtype".as_slice()))?.as_deref(),
                Some(b"Image".as_slice())
            );
            assert_eq!(dimension(&document, &dictionary, b"Width")?, Some(64));
            assert_eq!(dimension(&document, &dictionary, b"Height")?, Some(64));
            let Some(OwnedObject::Array(mask)) = dictionary.get(b"Mask".as_slice()) else {
                return Err(Error::Invalid(
                    "local palette child has no color-key mask".to_owned(),
                ));
            };
            assert_eq!(
                mask.as_slice(),
                &[OwnedObject::Integer(0), OwnedObject::Integer(0)]
            );
        }
        Ok(())
    }

    #[test]
    fn residual_indexed_install_paints_opaque_base_then_transparent_correction() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let mut document = EditDocument::from_bytes(direct_jpeg_pdf(&jpeg, b"")?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let Some(&image) = images.first() else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let pixels = 64_usize * 64;
        let base_encoded = encode_flate(&vec![0_u8; pixels], crate::FlateLevel::SIZE)?;
        let mut residual_indices = vec![0_u8; pixels];
        residual_indices[pixels / 2] = 1;
        let residual_encoded = encode_flate(&residual_indices, crate::FlateLevel::SIZE)?;
        install_layered_indexed_transform(
            &mut document,
            image,
            64,
            64,
            LayeredIndexedTransform::Residual(ResidualIndexedTransform {
                base_encoded,
                base_palette: vec![248_u8; 256 * 3],
                residual_encoded,
                residual_palette: vec![10, 80, 200],
                base_color_space: OwnedObject::Name(b"DeviceRGB".to_vec()),
            }),
        )?;
        let Some(OwnedObject::Stream { dictionary, data }) =
            document.current_owned_object(image)?
        else {
            return Err(Error::Invalid("residual Form is missing".to_owned()));
        };
        let StreamData::Owned(content) = data else {
            return Err(Error::Invalid(
                "residual Form content is not owned".to_owned(),
            ));
        };
        assert_eq!(
            content.as_slice(),
            b"/PdfRedoxResidualBase Do\n/PdfRedoxResidualCorrection Do\n"
        );
        let Some(OwnedObject::Dictionary(resources)) = dictionary.get(b"Resources".as_slice())
        else {
            return Err(Error::Invalid("residual Form has no Resources".to_owned()));
        };
        let Some(OwnedObject::Dictionary(xobjects)) = resources.get(b"XObject".as_slice()) else {
            return Err(Error::Invalid("residual Form has no XObjects".to_owned()));
        };
        let Some(base) = xobjects.get(b"PdfRedoxResidualBase".as_slice()) else {
            return Err(Error::Invalid("residual Form has no base child".to_owned()));
        };
        let Some(OwnedObject::Stream {
            dictionary: base_dictionary,
            ..
        }) = document.resolve_owned_value(base)?
        else {
            return Err(Error::Invalid("residual base is not an image".to_owned()));
        };
        assert!(!base_dictionary.contains_key(b"Mask".as_slice()));
        let Some(correction) = xobjects.get(b"PdfRedoxResidualCorrection".as_slice()) else {
            return Err(Error::Invalid(
                "residual Form has no correction child".to_owned(),
            ));
        };
        let Some(OwnedObject::Stream {
            dictionary: correction_dictionary,
            ..
        }) = document.resolve_owned_value(correction)?
        else {
            return Err(Error::Invalid(
                "residual correction is not an image".to_owned(),
            ));
        };
        let Some(OwnedObject::Array(mask)) = correction_dictionary.get(b"Mask".as_slice()) else {
            return Err(Error::Invalid(
                "residual correction has no color-key mask".to_owned(),
            ));
        };
        assert_eq!(
            mask.as_slice(),
            &[OwnedObject::Integer(0), OwnedObject::Integer(0)]
        );
        Ok(())
    }

    #[test]
    fn layered_indexed_only_discards_proven_opaque_smask() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        for (sample, expected) in [(u8::MAX, true), (u8::MAX - 1, false)] {
            let document = EditDocument::from_bytes(image_with_smask_pdf(&jpeg, sample)?)?;
            let images = document.reachable_streams_with_subtype(b"Image")?;
            let color = images.into_iter().find(|&handle| {
                let Ok(Some(object)) = document.current_owned_object(handle) else {
                    return false;
                };
                let Some(dictionary) = object.as_dictionary() else {
                    return false;
                };
                matches!(
                    resolved_name(&document, dictionary.get(b"ColorSpace".as_slice())),
                    Ok(Some(name)) if name.as_slice() == b"DeviceRGB"
                )
            });
            let Some(color) = color else {
                return Err(Error::Invalid("test color image is unreachable".to_owned()));
            };
            let Some(object) = document.current_owned_object(color)? else {
                return Err(Error::Invalid("test color image is missing".to_owned()));
            };
            let Some(dictionary) = object.as_dictionary() else {
                return Err(Error::Invalid(
                    "test color image has no dictionary".to_owned(),
                ));
            };
            assert_eq!(redundant_opaque_smask(&document, dictionary)?, expected);
        }
        Ok(())
    }

    #[test]
    fn single_indexed_install_preserves_existing_opaque_smask() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let mut document = EditDocument::from_bytes(image_with_smask_pdf(&jpeg, u8::MAX)?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let color = images.into_iter().find(|&handle| {
            let Ok(Some(object)) = document.current_owned_object(handle) else {
                return false;
            };
            let Some(dictionary) = object.as_dictionary() else {
                return false;
            };
            matches!(
                resolved_name(&document, dictionary.get(b"ColorSpace".as_slice())),
                Ok(Some(name)) if name.as_slice() == b"DeviceRGB"
            )
        });
        let Some(color) = color else {
            return Err(Error::Invalid("test color image is unreachable".to_owned()));
        };
        let Some(before) = document.current_owned_object(color)? else {
            return Err(Error::Invalid("test color image is missing".to_owned()));
        };
        let Some(before_dictionary) = before.as_dictionary() else {
            return Err(Error::Invalid(
                "test color image has no dictionary".to_owned(),
            ));
        };
        let Some(smask) = before_dictionary.get(b"SMask".as_slice()).cloned() else {
            return Err(Error::Invalid("test color image has no SMask".to_owned()));
        };
        assert!(redundant_opaque_smask(&document, before_dictionary)?);

        let indices = vec![0_u8; 64 * 64];
        let encoded = encode_flate(&indices, crate::FlateLevel::SIZE)?;
        install_transform(
            &mut document,
            color,
            ImageTransform {
                encoded,
                width: 64,
                height: 64,
                filter: b"FlateDecode".to_vec(),
                color_space: Some(OwnedObject::array(vec![
                    OwnedObject::Name(b"Indexed".to_vec()),
                    OwnedObject::Name(b"DeviceRGB".to_vec()),
                    OwnedObject::Integer(0),
                    OwnedObject::String(vec![0, 0, 0]),
                ])),
                layered_indexed: None,
                original_encoded_bytes: u64::try_from(jpeg.len()).unwrap_or(u64::MAX),
                optimized_encoded_bytes: 0,
                original_pixels: 64 * 64,
                optimized_pixels: 64 * 64,
                resized: false,
                paper_indexed: true,
                encoding: ImageResizeEncoding::Flate,
            },
        )?;
        let Some(after) = document.current_owned_object(color)? else {
            return Err(Error::Invalid(
                "rewritten color image is missing".to_owned(),
            ));
        };
        let Some(after_dictionary) = after.as_dictionary() else {
            return Err(Error::Invalid(
                "rewritten color image has no dictionary".to_owned(),
            ));
        };
        assert_eq!(after_dictionary.get(b"SMask".as_slice()), Some(&smask));
        assert!(redundant_opaque_smask(&document, after_dictionary)?);
        Ok(())
    }

    #[test]
    fn raster_dimensions_and_admission_use_exact_positive_integer_arithmetic() -> Result<()> {
        let mut document = EditDocument::from_bytes(direct_jpeg_pdf(&rgb_jpeg(85)?, b"")?)?;
        let image = document
            .reachable_streams_with_subtype(b"Image")?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("image missing".into()))?;
        for invalid in [
            OwnedObject::Integer(-1),
            OwnedObject::Integer(0),
            OwnedObject::Integer(i64::MAX),
            OwnedObject::Real(64.5),
        ] {
            let object = document.edit_handle(image)?;
            let dictionary = object
                .as_dictionary_mut()
                .ok_or_else(|| Error::Invalid("image dictionary missing".into()))?;
            dictionary.insert(b"Width".to_vec(), invalid);
            let image = fixture_image(&document)?;
            let dictionary = image
                .as_dictionary()
                .ok_or_else(|| Error::Invalid("image dictionary missing".into()))?;
            assert_eq!(dimension(&document, dictionary, b"Width")?, None);
        }
        let options = ImageOptimizationOptions {
            min_width: 0,
            min_height: 0,
            min_area: u32::MAX,
            ..ImageOptimizationOptions::default()
        };
        assert!(meets_image_optimization_size(65_536, 65_536, options));
        assert!(!meets_image_optimization_size(65_535, 65_537, options));
        Ok(())
    }

    #[test]
    fn layered_reference_guard_handles_deep_direct_edges_without_materializing_the_graph()
    -> Result<()> {
        let mut document = EditDocument::from_bytes(direct_jpeg_pdf(&rgb_jpeg(85)?, b"")?)?;
        let image = document
            .reachable_streams_with_subtype(b"Image")?
            .into_iter()
            .next()
            .ok_or_else(|| Error::Invalid("image missing".into()))?;
        assert!(!non_xobject_reference_targets(&document)?.contains(&image));
        let page = document.page_handles()?[0];
        let mut nested = OwnedObject::Reference(image);
        for _ in 0..20_000 {
            nested = OwnedObject::array(vec![nested]);
        }
        document
            .edit_handle(page)?
            .as_dictionary_mut()
            .ok_or_else(|| Error::Invalid("page dictionary missing".into()))?
            .insert(b"Private".to_vec(), nested);
        assert!(non_xobject_reference_targets(&document)?.contains(&image));
        Ok(())
    }

    #[test]
    fn layered_indexed_reference_guard_allows_plain_xobject_binding() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let document = EditDocument::from_bytes(direct_jpeg_pdf(&jpeg, b"")?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let Some(&image) = images.first() else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let pages = document.page_handles()?;
        let bindings = image_binding_counts(&document, &pages)?;
        let unsafe_targets = non_xobject_reference_targets(&document)?;
        assert!(bindings.get(&image).copied().unwrap_or(0) > 0);
        assert!(!unsafe_targets.contains(&image));
        Ok(())
    }

    #[test]
    fn layered_indexed_reference_guard_rejects_unrelated_xobject_key() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let document = EditDocument::from_bytes(unrelated_xobject_key_pdf(&jpeg)?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let Some(&image) = images.first() else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let pages = document.page_handles()?;
        let bindings = image_binding_counts(&document, &pages)?;
        let unsafe_targets = non_xobject_reference_targets(&document)?;
        assert!(bindings.get(&image).copied().unwrap_or(0) > 0);
        assert!(unsafe_targets.contains(&image));
        Ok(())
    }

    #[test]
    fn layered_indexed_reference_guard_follows_indirect_maps_and_rejects_mixed_roles() -> Result<()>
    {
        let jpeg = rgb_jpeg(85)?;
        let mut document = EditDocument::from_bytes(indirect_xobject_map_pdf(&jpeg)?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let Some(&image) = images.first() else {
            return Err(Error::Invalid("test image is unreachable".to_owned()));
        };
        let pages = document.page_handles()?;
        let bindings = image_binding_counts(&document, &pages)?;
        let unsafe_targets = non_xobject_reference_targets(&document)?;
        assert!(bindings.get(&image).copied().unwrap_or(0) > 0);
        assert!(!unsafe_targets.contains(&image));

        // A second incoming edge outside a resource owner changes the proof.
        // The same indirect dictionary must be inspected in its other role.
        let catalog = document.source().catalog_id();
        document
            .edit_object(catalog)?
            .as_dictionary_mut()
            .ok_or_else(|| Error::Invalid("catalog dictionary missing".into()))?
            .insert(
                b"Private".to_vec(),
                OwnedObject::Reference(ObjectHandle::Existing(crate::ObjectId::new(7, 0))),
            );
        assert!(non_xobject_reference_targets(&document)?.contains(&image));
        Ok(())
    }

    #[test]
    fn actual_semantic_resource_owners_admit_images_but_forged_and_shared_owners_do_not()
    -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R /Private << /Type /Page /Resources << /XObject << /Fake 6 0 R >> >> >> >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Ordinary 6 0 R >> /Font << /F 10 0 R >> /Pattern << /P 12 0 R >> >> /Annots [13 0 R] /Contents 4 0 R >>")?;
        pdf.stream(
            4,
            b"",
            b"/Ordinary Do BT /F 12 Tf (A) Tj ET /Pattern cs /P scn 0 0 10 10 re f",
        )?;
        let pixels: Vec<u8> = (0_u8..64).flat_map(|x| [x * 4; 64]).collect();
        let image = b"/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceGray /BitsPerComponent 8";
        for number in [5, 6, 8, 9] {
            pdf.stream(number, image, &pixels)?;
        }
        pdf.object(7, b"<< /XObject << /GlyphImage 5 0 R >> >>")?;
        pdf.object(10, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FontMatrix [1 0 0 1 0 0] /FirstChar 65 /LastChar 65 /Widths [1] /Encoding << /Differences [65 /A] >> /CharProcs << /A 11 0 R >> >>")?;
        pdf.stream(11, b"/Resources 7 0 R", b"1 0 d0 /GlyphImage Do")?;
        pdf.stream(12, b"/PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 1 1] /XStep 1 /YStep 1 /Resources << /XObject << /Tile 8 0 R >> >>", b"/Tile Do")?;
        pdf.object(
            13,
            b"<< /Type /Annot /Subtype /Stamp /Rect [0 0 10 10] /AP << /N 14 0 R >> >>",
        )?;
        pdf.stream(
            14,
            b"/BBox [0 0 1 1] /Resources << /XObject << /Appearance 9 0 R >> >>",
            b"/Appearance Do",
        )?;
        let input = pdf.finish(1)?;
        let existing = |number| ObjectHandle::Existing(crate::ObjectId::new(number, 0));
        for shared in [false, true] {
            let mut document = EditDocument::from_bytes(input.clone())?;
            if shared {
                document
                    .edit_handle(existing(1))?
                    .as_dictionary_mut()
                    .ok_or_else(|| Error::Invalid("catalog missing".into()))?
                    .insert(b"PrivateMap".to_vec(), OwnedObject::Reference(existing(7)));
            }
            let unsafe_targets = non_xobject_reference_targets(&document)?;
            assert_eq!(unsafe_targets.contains(&existing(5)), shared);
            assert!(unsafe_targets.contains(&existing(6)));
            assert!(!unsafe_targets.contains(&existing(8)));
            assert!(!unsafe_targets.contains(&existing(9)));
            let pages = document.page_handles()?;
            let stats = optimize_images(
                &mut document,
                &pages,
                ImageOptimizationOptions {
                    min_width: 0,
                    min_height: 0,
                    min_area: 0,
                    jpeg_quality: 85,
                    ..Default::default()
                },
                crate::FlateLevel::SIZE,
            )?;
            assert_eq!(stats.images_optimized, if shared { 2 } else { 3 });
            let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
            let mut unchanged = 0;
            let mut transcoded = 0;
            for handle in output.reachable_streams_with_subtype(b"Image")? {
                let image = output
                    .current_owned_object(handle)?
                    .ok_or_else(|| Error::Invalid("image missing".into()))?;
                let dictionary = image
                    .as_dictionary()
                    .ok_or_else(|| Error::Invalid("image dictionary missing".into()))?;
                match source_filter(&output, dictionary)?.as_deref() {
                    None => {
                        assert_eq!(output.decoded_stream_data(handle)?, pixels);
                        unchanged += 1;
                    }
                    Some(b"DCTDecode") => transcoded += 1,
                    other => {
                        return Err(Error::Invalid(format!(
                            "unexpected output filter {other:?}"
                        )));
                    }
                }
            }
            assert_eq!(
                (unchanged, transcoded),
                if shared { (2, 2) } else { (1, 3) }
            );
        }
        Ok(())
    }

    #[test]
    fn layered_indexed_reference_guard_rejects_smask_target() -> Result<()> {
        let jpeg = rgb_jpeg(85)?;
        let document = EditDocument::from_bytes(image_with_smask_pdf(&jpeg, u8::MAX)?)?;
        let images = document.reachable_streams_with_subtype(b"Image")?;
        let mask = images.into_iter().find(|&handle| {
            let Ok(Some(object)) = document.current_owned_object(handle) else {
                return false;
            };
            let Some(dictionary) = object.as_dictionary() else {
                return false;
            };
            matches!(
                resolved_name(&document, dictionary.get(b"ColorSpace".as_slice())),
                Ok(Some(name)) if name.as_slice() == b"DeviceGray"
            )
        });
        let Some(mask) = mask else {
            return Err(Error::Invalid("test SMask image is unreachable".to_owned()));
        };
        let pages = document.page_handles()?;
        let bindings = image_binding_counts(&document, &pages)?;
        let unsafe_targets = non_xobject_reference_targets(&document)?;
        assert!(bindings.get(&mask).copied().unwrap_or(0) > 0);
        assert!(unsafe_targets.contains(&mask));
        Ok(())
    }

    #[test]
    fn lossy_transform_protects_shared_masks_and_color_keys() -> Result<()> {
        use crate::test_support::ClassicPdfBuilder;

        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 64 64] /Resources << /XObject << /Ordinary 5 0 R /Shared 6 0 R /Masked 7 0 R /Keyed 8 0 R >> >> /Contents 4 0 R >>")?;
        pdf.stream(4, b"", b"/Ordinary Do /Shared Do /Masked Do /Keyed Do")?;
        let pixels: Vec<u8> = (0_u8..64).flat_map(|x| [x * 4; 64]).collect();
        let base = "/Type /XObject /Subtype /Image /Width 64 /Height 64 /ColorSpace /DeviceGray /BitsPerComponent 8";
        for (number, extra) in [(5, ""), (6, ""), (7, "/SMask 6 0 R"), (8, "/Mask [0 0]")] {
            pdf.stream(number, format!("{base} {extra}").as_bytes(), &pixels)?;
        }
        let mut document = EditDocument::from_bytes(pdf.finish(1)?)?;
        let pages = document.page_handles()?;
        let options = ImageOptimizationOptions {
            min_width: 0,
            min_height: 0,
            min_area: 0,
            jpeg_quality: 85,
            ..Default::default()
        };
        optimize_images(&mut document, &pages, options, crate::FlateLevel::SIZE)?;
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let bindings = page_xobject_bindings(&output, output.page_handles()?[0])?;
        for (name, expected) in [
            (b"Ordinary".as_slice(), Some(b"DCTDecode".as_slice())),
            (b"Shared", None),
            (b"Keyed", None),
        ] {
            let handle = bindings
                .handles
                .get(name)
                .copied()
                .ok_or_else(|| Error::Invalid("image binding missing".into()))?;
            let image = output
                .current_owned_object(handle)?
                .ok_or_else(|| Error::Invalid("image missing".into()))?;
            let dictionary = image
                .as_dictionary()
                .ok_or_else(|| Error::Invalid("image dictionary missing".into()))?;
            assert_eq!(source_filter(&output, dictionary)?.as_deref(), expected);
            if expected.is_none() {
                assert_eq!(output.decoded_stream_data(handle)?, pixels);
            }
        }
        Ok(())
    }

    #[test]
    fn direct_jpeg_transcode_only_requantizes_safe_finer_sources() -> Result<()> {
        let q100 = rgb_jpeg(100)?;
        let q85 = rgb_jpeg(85)?;
        let q75 = rgb_jpeg(75)?;

        let Some(transform) = direct_jpeg_transform(&q100, b"")? else {
            return Err(Error::Invalid("q100 JPEG was not transcoded".to_owned()));
        };
        assert_eq!(transform.width, 64);
        assert_eq!(transform.height, 64);
        assert_eq!(transform.filter, b"DCTDecode");
        assert!(transform.encoded.len() < q100.len());
        assert!(
            crate::jpeg_optimize::optimized_jpeg_bytes(&transform.encoded)
                .is_none_or(|optimized| optimized.len() >= transform.encoded.len())
        );

        assert!(direct_jpeg_transform(&q85, b"")?.is_none());
        assert!(direct_jpeg_transform(&q75, b"")?.is_none());
        assert!(direct_jpeg_transform(&q100, b"/Mask [0 0 0 0 0 0]")?.is_none());
        assert!(direct_jpeg_transform(&q100, b"/Decode [0 1 0 1 0 1]")?.is_none());
        assert!(direct_jpeg_transform(&q100, b"/DecodeParms << /ColorTransform 1 >>")?.is_none());
        Ok(())
    }

    #[test]
    fn paper_indexed_transform_preserves_verified_iccbased_rgb_base() -> Result<()> {
        let Some(transform) = iccbased_flate_transform(*b"RGB ", false)? else {
            return Err(Error::Invalid(
                "verified ICCBased RGB image did not produce an Indexed candidate".to_owned(),
            ));
        };
        let Some(OwnedObject::Array(color_space)) = transform.color_space else {
            return Err(Error::Invalid(
                "ICCBased transform did not emit an Indexed color space".to_owned(),
            ));
        };
        assert!(matches!(
            color_space.first(),
            Some(OwnedObject::Name(name)) if name.as_slice() == b"Indexed"
        ));
        let Some(OwnedObject::Array(base)) = color_space.get(1) else {
            return Err(Error::Invalid(
                "Indexed transform did not preserve the ICCBased base".to_owned(),
            ));
        };
        assert!(matches!(
            base.first(),
            Some(OwnedObject::Name(name)) if name.as_slice() == b"ICCBased"
        ));
        assert!(matches!(base.get(1), Some(OwnedObject::Reference(_))));
        Ok(())
    }

    #[test]
    fn paper_indexed_transform_preserves_indirect_iccbased_rgb_base() -> Result<()> {
        let Some(transform) = iccbased_flate_transform(*b"RGB ", true)? else {
            return Err(Error::Invalid(
                "indirect ICCBased RGB image did not produce an Indexed candidate".to_owned(),
            ));
        };
        let Some(OwnedObject::Array(color_space)) = transform.color_space else {
            return Err(Error::Invalid(
                "indirect ICCBased transform did not emit an Indexed color space".to_owned(),
            ));
        };
        assert!(matches!(
            color_space.get(1),
            Some(OwnedObject::Reference(_))
        ));
        Ok(())
    }

    #[test]
    fn paper_indexed_transform_rejects_non_rgb_icc_header() -> Result<()> {
        assert!(iccbased_flate_transform(*b"LAB ", false)?.is_none());
        Ok(())
    }

    #[test]
    fn paper_indexed_transform_emits_complete_indexed_rgb_image() -> Result<()> {
        let width = 800_u32;
        let height = 700_u32;
        let rgb = paper_rgb(
            usize::try_from(width)
                .map_err(|_| Error::Invalid("test width exceeds usize".to_owned()))?,
            usize::try_from(height)
                .map_err(|_| Error::Invalid("test height exceeds usize".to_owned()))?,
        );
        let original = u64::try_from(rgb.len())
            .map_err(|_| Error::Invalid("test RGB payload exceeds u64".to_owned()))?;
        let Some(transform) = paper_indexed_transform(
            &rgb,
            width,
            height,
            original,
            ImageOptimizationOptions {
                min_width: 0,
                min_height: 0,
                min_area: 0,
                min_savings_bytes: 1,
                min_savings_percent: 0,
                ..ImageOptimizationOptions::default()
            },
            crate::FlateLevel::SIZE,
            OwnedObject::Name(b"DeviceRGB".to_vec()),
        )?
        else {
            return Err(Error::Invalid(
                "paper-like test image did not produce an Indexed candidate".to_owned(),
            ));
        };

        assert!(transform.paper_indexed);
        assert!(!transform.resized);
        assert_eq!(transform.width, width);
        assert_eq!(transform.height, height);
        assert_eq!(transform.filter, b"FlateDecode");
        assert_eq!(
            transform.original_pixels,
            u64::from(width) * u64::from(height)
        );
        assert_eq!(transform.optimized_pixels, transform.original_pixels);
        let Some(OwnedObject::Array(color_space)) = transform.color_space.as_ref() else {
            return Err(Error::Invalid(
                "paper Indexed candidate has no Indexed color space".to_owned(),
            ));
        };
        assert_eq!(color_space.len(), 4);
        assert_eq!(color_space[0], OwnedObject::Name(b"Indexed".to_vec()));
        assert_eq!(color_space[1], OwnedObject::Name(b"DeviceRGB".to_vec()));
        assert_eq!(color_space[2], OwnedObject::Integer(255));
        let OwnedObject::String(palette) = &color_space[3] else {
            return Err(Error::Invalid(
                "paper Indexed candidate palette is not a lookup string".to_owned(),
            ));
        };
        assert_eq!(palette.len(), 256 * 3);
        let expected_accounted = transform
            .encoded
            .len()
            .saturating_add(palette.len().saturating_mul(2).saturating_add(2));
        assert_eq!(
            transform.optimized_encoded_bytes,
            u64::try_from(expected_accounted)
                .map_err(|_| Error::Invalid("test optimized payload exceeds u64".to_owned()))?
        );
        assert!(transform.optimized_encoded_bytes < transform.original_encoded_bytes);
        Ok(())
    }
}

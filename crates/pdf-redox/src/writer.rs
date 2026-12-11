//! Compact fresh writer for the production Hayro/COW document graph.
//!
//! Trailer semantic state is owned by the edit document; unreachable objects and
//! incremental-update history are omitted from the rewritten output.

use crate::{
    EditDocument, Error, ExistingObjectChange, ObjectHandle, OwnedObject, Result,
    source::{CosScalar, CurrentChildKey, CurrentChildren, CurrentValue, NumericValue},
};
use hayro_syntax::{
    PdfVersion,
    object::{FromBytes as _, MaybeRef, Number, Object},
};
use smallvec::SmallVec;
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    io::Write as _,
};

const MAX_CLASSIC_XREF_OFFSET: u64 = 9_999_999_999;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OutputObjectId(u32);

#[derive(Debug)]
struct OutputPlan {
    ids: BTreeMap<ObjectHandle, OutputObjectId>,
    order: Vec<ObjectHandle>,
    catalog: OutputObjectId,
}

const MAX_OUTPUT_OBJECTS: usize = i32::MAX as usize;

fn output_object_count(count: usize) -> Result<u32> {
    if count > MAX_OUTPUT_OBJECTS {
        return Err(Error::TooManyOutputObjects { count });
    }
    u32::try_from(count).map_err(|_| Error::TooManyOutputObjects { count })
}

/// PDF stream objects must be indirect, even when the edit graph contains a
/// direct stream in an array, dictionary or trailer value. Assign their IDs
/// monotonically after the ordinary output objects and drain the queue in
/// encounter order. Borrow overlay/source values until they are serialized.
struct DirectStreams<'a> {
    last_id: u32,
    pending: VecDeque<(OutputObjectId, CurrentValue<'a>)>,
}

impl<'a> DirectStreams<'a> {
    fn new(base_count: usize) -> Result<Self> {
        Ok(Self {
            last_id: output_object_count(base_count)?,
            pending: VecDeque::new(),
        })
    }

    fn promote(&mut self, stream: CurrentValue<'a>) -> Result<OutputObjectId> {
        let next = output_object_count(self.last_id as usize + 1)?;
        let id = OutputObjectId(next);
        self.last_id = next;
        self.pending.push_back((id, stream));
        Ok(id)
    }
}

impl OutputPlan {
    fn new(document: &EditDocument) -> Result<Self> {
        let catalog_handle = ObjectHandle::Existing(document.source().catalog_id());
        if !document
            .current_value(catalog_handle)?
            .is_some_and(|value| value.is_dictionary())
        {
            return Err(Error::Invalid(
                "output document catalog must be a dictionary".to_owned(),
            ));
        }
        let reachable = document.reachable_output_objects()?;
        output_object_count(reachable.len())?;

        let mut order = Vec::with_capacity(reachable.len());
        order.push(catalog_handle);
        order.extend(
            reachable
                .into_iter()
                .filter(|handle| *handle != catalog_handle),
        );

        let mut ids = BTreeMap::new();
        for (index, handle) in order.iter().copied().enumerate() {
            let id = u32::try_from(index + 1)
                .map_err(|_| Error::TooManyOutputObjects { count: order.len() })?;
            ids.insert(handle, OutputObjectId(id));
        }
        let catalog = ids[&catalog_handle];

        Ok(Self {
            ids,
            order,
            catalog,
        })
    }

    fn id(&self, handle: ObjectHandle) -> Result<OutputObjectId> {
        self.ids
            .get(&handle)
            .copied()
            .ok_or_else(|| missing_mapping_error(handle))
    }
}

fn validate_trailer(document: &EditDocument) -> Result<()> {
    for name in document.trailer().keys() {
        if crate::source::is_writer_owned_trailer_key(name, false) {
            return Err(Error::Invalid(format!(
                "writer-owned trailer entry /{}",
                String::from_utf8_lossy(name)
            )));
        }
    }
    Ok(())
}

fn write_trailer_entries<'a>(
    document: &'a EditDocument,
    plan: &OutputPlan,
    streams: &mut DirectStreams<'a>,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    for (name, value) in document.trailer() {
        output.push(b' ');
        write_pdf_name(&mut output, name);
        output.push(b' ');
        write_current_object(
            &mut output,
            CurrentValue::Owned(value),
            document,
            plan,
            streams,
            false,
        )?;
    }
    Ok(output)
}

pub fn write_pdf(document: &EditDocument) -> Result<Vec<u8>> {
    validate_trailer(document)?;
    let plan = OutputPlan::new(document)?;
    let mut streams = DirectStreams::new(plan.order.len())?;
    let mut output = Vec::with_capacity(document.source().bytes().len());
    output.extend_from_slice(b"%PDF-");
    output.extend_from_slice(version_bytes(document.source().version()));
    output.extend_from_slice(b"\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = vec![0usize; plan.order.len() + 1];
    for handle in plan.order.iter().copied() {
        let id = plan.id(handle)?;
        let offset = output.len();
        check_xref_offset(offset)?;
        offsets[id.0 as usize] = offset;
        writeln!(&mut output, "{} 0 obj", id.0)?;
        write_handle_object(&mut output, document, &plan, handle, &mut streams)?;
        output.extend_from_slice(b"\nendobj\n");
    }
    let trailer = write_trailer_entries(document, &plan, &mut streams)?;
    drain_classic_streams(&mut output, document, &plan, &mut streams, &mut offsets)?;
    finish_classic_pdf(&mut output, offsets, plan.catalog, &trailer)?;
    Ok(output)
}

fn drain_classic_streams<'a>(
    output: &mut Vec<u8>,
    document: &'a EditDocument,
    plan: &OutputPlan,
    streams: &mut DirectStreams<'a>,
    offsets: &mut Vec<usize>,
) -> Result<()> {
    while let Some((id, stream)) = streams.pending.pop_front() {
        let offset = output.len();
        check_xref_offset(offset)?;
        debug_assert_eq!(id.0 as usize, offsets.len());
        offsets.push(offset);
        writeln!(&mut *output, "{} 0 obj", id.0)?;
        write_current_object(output, stream, document, plan, streams, true)?;
        output.extend_from_slice(b"\nendobj\n");
    }

    Ok(())
}

fn finish_classic_pdf(
    output: &mut Vec<u8>,
    offsets: Vec<usize>,
    catalog: OutputObjectId,
    trailer: &[u8],
) -> Result<()> {
    let xref_offset = output.len();
    check_xref_offset(xref_offset)?;
    writeln!(&mut *output, "xref")?;
    writeln!(&mut *output, "0 {}", offsets.len())?;
    let size = offsets.len();
    output.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets.into_iter().skip(1) {
        check_xref_offset(offset)?;
        writeln!(&mut *output, "{offset:010} 00000 n ")?;
    }

    output.extend_from_slice(b"trailer\n<< /Size ");
    write!(&mut *output, "{size}")?;
    output.extend_from_slice(b" /Root ");
    write!(&mut *output, "{} 0 R", catalog.0)?;
    output.extend_from_slice(trailer);
    output.extend_from_slice(b" >>\nstartxref\n");
    writeln!(&mut *output, "{xref_offset}")?;
    output.extend_from_slice(b"%%EOF\n");
    Ok(())
}

/// Serialize the current closure of a selected COS value into an isolated PDF.
/// Its catalog /Snapshot entry holds the value. No unrelated trailer roots or
/// page content are copied, and ordinary writer semantics apply to references,
/// stream promotion and edited payloads. Used by consumers of immutable Hayro
/// syntax APIs that need current overlay objects.
pub(crate) fn write_value_snapshot<'a>(
    document: &'a EditDocument,
    root: CurrentValue<'a>,
) -> Result<Vec<u8>> {
    let order = document.reachable_from(root.indirect_references())?;
    let count = order
        .len()
        .checked_add(2)
        .ok_or(Error::TooManyOutputObjects { count: order.len() })?;
    output_object_count(count)?;
    let mut ids = BTreeMap::new();
    for (index, handle) in order.iter().copied().enumerate() {
        ids.insert(handle, OutputObjectId(output_object_count(index + 3)?));
    }
    let plan = OutputPlan {
        ids,
        order,
        catalog: OutputObjectId(1),
    };
    let mut streams = DirectStreams::new(count)?;
    let mut output = b"%PDF-".to_vec();
    output.extend_from_slice(version_bytes(document.source().version()));
    output.extend_from_slice(b"\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = vec![0; count + 1];
    offsets[1] = output.len();
    output.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Snapshot ");
    write_current_object(&mut output, root, document, &plan, &mut streams, false)?;
    output.extend_from_slice(b" >>\nendobj\n");
    offsets[2] = output.len();
    output.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    for handle in plan.order.iter().copied() {
        let id = plan.id(handle)?;
        offsets[id.0 as usize] = output.len();
        writeln!(&mut output, "{} 0 obj", id.0)?;
        write_handle_object(&mut output, document, &plan, handle, &mut streams)?;
        output.extend_from_slice(b"\nendobj\n");
    }
    drain_classic_streams(&mut output, document, &plan, &mut streams, &mut offsets)?;
    finish_classic_pdf(&mut output, offsets, plan.catalog, &[])?;
    Ok(output)
}

fn write_handle_object<'a>(
    output: &mut Vec<u8>,
    document: &'a EditDocument,
    plan: &OutputPlan,
    handle: ObjectHandle,
    streams: &mut DirectStreams<'a>,
) -> Result<()> {
    match handle {
        ObjectHandle::Existing(id) => match document.overlay().change(id) {
            Some(ExistingObjectChange::Replace(object)) => write_current_object(
                output,
                CurrentValue::Owned(object),
                document,
                plan,
                streams,
                true,
            ),
            Some(ExistingObjectChange::Delete) => Err(Error::DeletedReferencedObject {
                number: id.number(),
                generation: id.generation(),
            }),
            None => {
                let object = document.source().object(id)?;
                write_current_object(
                    output,
                    CurrentValue::Source(MaybeRef::NotRef(object), Some(id)),
                    document,
                    plan,
                    streams,
                    true,
                )
            }
        },
        ObjectHandle::New(id) => {
            let object = document
                .overlay()
                .added(id)
                .ok_or_else(|| Error::MissingNewObject { index: id.index() })?;
            write_current_object(
                output,
                CurrentValue::Owned(object),
                document,
                plan,
                streams,
                true,
            )
        }
    }
}

enum ContainerEnd<'a> {
    Array,
    Dictionary,
    Stream(Cow<'a, [u8]>),
}

struct WriteFrame<'a> {
    children: CurrentChildren<'a>,
    end: ContainerEnd<'a>,
}

impl WriteFrame<'_> {
    fn finish(self, output: &mut Vec<u8>) {
        match self.end {
            ContainerEnd::Array => output.push(b']'),
            ContainerEnd::Dictionary => output.extend_from_slice(b" >>"),
            ContainerEnd::Stream(data) => {
                output.extend_from_slice(b" >>\nstream\n");
                output.extend_from_slice(data.as_ref());
                output.extend_from_slice(b"\nendstream");
            }
        }
    }
}

fn write_scalar(
    output: &mut Vec<u8>,
    value: &CurrentValue<'_>,
    document: &EditDocument,
    plan: &OutputPlan,
) -> Result<()> {
    if let Some(reference) = value.reference() {
        return write_reference(output, document, plan, reference);
    }
    write_direct_scalar(output, value)
}

/// Serialize a scalar which contains neither a container nor an unresolved
/// reference. Both the PDF writer and detached filter serializer use this
/// exact representation for source and overlay numbers.
pub fn write_direct_scalar(output: &mut Vec<u8>, value: &CurrentValue<'_>) -> Result<()> {
    // Source numbers retain Hayro's original formatting/canonicalization,
    // including integers that cannot round-trip through binary64.
    if let CurrentValue::Source(MaybeRef::NotRef(Object::Number(number)), _) = value {
        return write_source_number(output, number);
    }
    match value.scalar() {
        Some(CosScalar::Null) => output.extend_from_slice(b"null"),
        Some(CosScalar::Boolean(value)) => {
            output.extend_from_slice(if value { b"true" } else { b"false" });
        }
        Some(CosScalar::Number(NumericValue::Integer(value))) => write!(&mut *output, "{value}")?,
        Some(CosScalar::Number(NumericValue::Real(value))) => write_pdf_real(output, value)?,
        Some(CosScalar::Name(value)) => write_pdf_name(output, value),
        Some(CosScalar::String(value)) => write_pdf_string(output, value),
        Some(CosScalar::Reference(_)) | None => {
            return Err(Error::Invalid(
                "expected a direct scalar COS value".to_owned(),
            ));
        }
    }
    Ok(())
}

/// One cursor per direct container, shared by source and overlay values.
/// Stream payloads stay borrowed where possible and indirect references
/// are serialized, never recursively resolved.
fn write_current_object<'a>(
    output: &mut Vec<u8>,
    root: CurrentValue<'a>,
    document: &'a EditDocument,
    plan: &OutputPlan,
    streams: &mut DirectStreams<'a>,
    indirect_root: bool,
) -> Result<()> {
    let mut frames = SmallVec::<[WriteFrame<'a>; 4]>::new();
    let mut next = root;
    loop {
        if next.is_stream() && (!indirect_root || !frames.is_empty()) {
            let id = streams.promote(next)?;
            write!(&mut *output, "{} 0 R", id.0)?;
        } else if let Some(children) = next.children(true) {
            let end = if next.is_stream() {
                let data = next.stream_bytes(document.source())?;
                output.extend_from_slice(b"<< /Length ");
                write!(&mut *output, "{}", data.len())?;
                ContainerEnd::Stream(data)
            } else if matches!(&children, CurrentChildren::Array(_)) {
                output.push(b'[');
                ContainerEnd::Array
            } else {
                output.extend_from_slice(b"<<");
                ContainerEnd::Dictionary
            };
            frames.push(WriteFrame { children, end });
        } else {
            write_scalar(output, &next, document, plan)?;
        }

        // Finish exhausted containers until the next sibling is found.
        loop {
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
                        write_pdf_name(output, name.as_ref());
                        output.push(b' ');
                    }
                }
                next = child;
                break;
            }
            if let Some(frame) = frames.pop() {
                frame.finish(output);
            }
        }
    }
}

fn write_reference(
    output: &mut Vec<u8>,
    document: &EditDocument,
    plan: &OutputPlan,
    handle: ObjectHandle,
) -> Result<()> {
    match plan.id(handle) {
        Ok(id) => {
            write!(&mut *output, "{} 0 R", id.0)?;
            Ok(())
        }
        Err(Error::MissingOutputSourceMapping { .. }) => {
            let ObjectHandle::Existing(id) = handle else {
                return Err(missing_mapping_error(handle));
            };
            if document.source().contains_object(id) {
                Err(missing_mapping_error(handle))
            } else {
                output.extend_from_slice(b"null");
                Ok(())
            }
        }
        Err(error) => Err(error),
    }
}

fn write_source_number(output: &mut Vec<u8>, value: &hayro_syntax::object::Number) -> Result<()> {
    let representation = value.to_string();
    if representation.contains('e') || representation.contains('E') {
        output.extend_from_slice(expand_scientific(&representation)?.as_bytes());
    } else {
        output.extend_from_slice(representation.as_bytes());
    }
    Ok(())
}

pub fn write_pdf_real(output: &mut Vec<u8>, value: f64) -> Result<()> {
    if !value.is_finite() {
        return Err(Error::InvalidReal);
    }

    // Use the source-number formatter for generated values too, so the first
    // serialization and subsequent source rewrites agree. Hayro parses decimal
    // reals with correct binary64 rounding; do not shorten neighboring values
    // by silently rounding them to a different number.
    // PDF numbers cannot contain scientific notation.
    let representation = value.to_string();
    let decimal = if representation.contains('e') || representation.contains('E') {
        expand_scientific(&representation)?
    } else {
        representation
    };
    let number = Number::from_bytes(decimal.as_bytes()).ok_or(Error::InvalidReal)?;
    write_source_number(output, &number)
}

fn expand_scientific(value: &str) -> Result<String> {
    let (mantissa, exponent) = value
        .split_once('e')
        .or_else(|| value.split_once('E'))
        .ok_or(Error::InvalidReal)?;
    let exponent = exponent.parse::<i32>().map_err(|_| Error::InvalidReal)?;
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let decimal_position = i32::try_from(unsigned.find('.').unwrap_or(unsigned.len()))
        .map_err(|_| Error::InvalidReal)?;
    let digits = unsigned.replace('.', "");
    let new_position = decimal_position
        .checked_add(exponent)
        .ok_or(Error::InvalidReal)?;
    let exponent_padding =
        usize::try_from(exponent.unsigned_abs()).map_err(|_| Error::InvalidReal)?;

    let mut expanded = String::with_capacity(
        digits
            .len()
            .saturating_add(exponent_padding)
            .saturating_add(3),
    );
    if negative {
        expanded.push('-');
    }
    if new_position <= 0 {
        let zero_count =
            usize::try_from(new_position.unsigned_abs()).map_err(|_| Error::InvalidReal)?;
        expanded.push_str("0.");
        expanded.extend(std::iter::repeat_n('0', zero_count));
        expanded.push_str(&digits);
    } else {
        let position = usize::try_from(new_position).map_err(|_| Error::InvalidReal)?;
        if position >= digits.len() {
            expanded.push_str(&digits);
            expanded.extend(std::iter::repeat_n('0', position - digits.len()));
        } else {
            expanded.push_str(&digits[..position]);
            expanded.push('.');
            expanded.push_str(&digits[position..]);
        }
    }
    Ok(expanded)
}

pub fn write_pdf_name(output: &mut Vec<u8>, name: &[u8]) {
    output.push(b'/');
    for &byte in name {
        if is_direct_name_byte(byte) {
            output.push(byte);
        } else {
            output.push(b'#');
            push_hex_byte(output, byte);
        }
    }
}

const fn is_direct_name_byte(byte: u8) -> bool {
    matches!(byte, b'!'..=b'~')
        && !matches!(
            byte,
            b'#' | b'%' | b'(' | b')' | b'/' | b'<' | b'>' | b'[' | b']' | b'{' | b'}'
        )
}

pub fn write_pdf_string(output: &mut Vec<u8>, value: &[u8]) {
    if value.iter().all(|byte| matches!(byte, b' '..=b'~')) {
        output.push(b'(');
        for &byte in value {
            if matches!(byte, b'(' | b')' | b'\\') {
                output.push(b'\\');
            }
            output.push(byte);
        }
        output.push(b')');
    } else {
        output.push(b'<');
        for &byte in value {
            push_hex_byte(output, byte);
        }
        output.push(b'>');
    }
}

fn push_hex_byte(output: &mut Vec<u8>, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    output.push(HEX[(byte >> 4) as usize]);
    output.push(HEX[(byte & 0x0f) as usize]);
}

const fn missing_mapping_error(handle: ObjectHandle) -> Error {
    match handle {
        ObjectHandle::Existing(id) => Error::MissingOutputSourceMapping {
            number: id.number(),
            generation: id.generation(),
        },
        ObjectHandle::New(id) => Error::MissingOutputOverlayMapping { index: id.index() },
    }
}

fn check_xref_offset(offset: usize) -> Result<()> {
    let exceeds_limit =
        u64::try_from(offset).map_or(true, |offset| offset > MAX_CLASSIC_XREF_OFFSET);
    if exceeds_limit {
        Err(Error::OutputOffsetTooLarge { offset })
    } else {
        Ok(())
    }
}

const fn version_bytes(version: PdfVersion) -> &'static [u8] {
    match version {
        PdfVersion::Pdf10 => b"1.0",
        PdfVersion::Pdf11 => b"1.1",
        PdfVersion::Pdf12 => b"1.2",
        PdfVersion::Pdf13 => b"1.3",
        PdfVersion::Pdf14 => b"1.4",
        PdfVersion::Pdf15 => b"1.5",
        PdfVersion::Pdf16 => b"1.6",
        PdfVersion::Pdf17 => b"1.7",
        PdfVersion::Pdf20 => b"2.0",
    }
}

const OBJECTS_PER_STREAM: usize = 100;

fn current_handle_is_stream(document: &EditDocument, handle: ObjectHandle) -> Result<bool> {
    Ok(match handle {
        ObjectHandle::Existing(id) => match document.overlay().change(id) {
            Some(ExistingObjectChange::Replace(object)) => {
                matches!(object, OwnedObject::Stream { .. })
            }
            Some(ExistingObjectChange::Delete) => {
                return Err(Error::DeletedReferencedObject {
                    number: id.number(),
                    generation: id.generation(),
                });
            }
            None => document.source().source_object_is_stream(id)?,
        },
        ObjectHandle::New(id) => matches!(
            document
                .overlay()
                .added(id)
                .ok_or_else(|| Error::MissingNewObject { index: id.index() })?,
            OwnedObject::Stream { .. }
        ),
    })
}

fn write_objstm<'a>(
    output: &mut Vec<u8>,
    document: &'a EditDocument,
    plan: &OutputPlan,
    handles: &[ObjectHandle],
    level: crate::FlateLevel,
    streams: &mut DirectStreams<'a>,
) -> Result<()> {
    let mut body = Vec::new();
    let mut header = Vec::new();
    for handle in handles {
        let id = plan.id(*handle)?;
        write!(&mut header, "{} {} ", id.0, body.len())?;
        write_handle_object(&mut body, document, plan, *handle, streams)?;
        body.push(b'\n');
    }
    let first = header.len();
    header.extend_from_slice(&body);
    let encoded = crate::stream_codec::encode_flate(&header, level)?;
    let handle_count = handles.len();
    let encoded_len = encoded.len();
    write!(
        output,
        "<< /Type /ObjStm /N {handle_count} /First {first} /Filter /FlateDecode /Length {encoded_len} >>\nstream\n"
    )?;
    output.extend_from_slice(&encoded);
    output.extend_from_slice(b"\nendstream");
    Ok(())
}

const fn xref_field_width(value: u64) -> usize {
    if value <= 0xff {
        1
    } else if value <= 0xffff {
        2
    } else if value <= 0xff_ffff {
        3
    } else if value <= 0xffff_ffff {
        4
    } else if value <= 0xff_ffff_ffff {
        5
    } else if value <= 0xffff_ffff_ffff {
        6
    } else if value <= 0xff_ffff_ffff_ffff {
        7
    } else {
        8
    }
}

fn push_be_field(output: &mut Vec<u8>, value: u64, width: usize) {
    let bytes = value.to_be_bytes();
    output.extend_from_slice(&bytes[bytes.len() - width..]);
}

fn push_xref_stream_entry(
    output: &mut Vec<u8>,
    widths: [usize; 3],
    kind: u8,
    field2: u64,
    field3: u16,
) {
    push_be_field(output, u64::from(kind), widths[0]);
    push_be_field(output, field2, widths[1]);
    push_be_field(output, u64::from(field3), widths[2]);
}

fn png_up_predict_rows(data: &[u8], columns: usize) -> Vec<u8> {
    debug_assert_ne!(columns, 0);
    debug_assert_eq!(data.len() % columns, 0);
    let rows = data.len() / columns;
    let mut predicted = Vec::with_capacity(data.len().saturating_add(rows));
    for (row_index, row) in data.chunks_exact(columns).enumerate() {
        predicted.push(2);
        let previous = row_index
            .checked_sub(1)
            .map(|previous| &data[previous * columns..row_index * columns]);
        for (column, &byte) in row.iter().enumerate() {
            let above = previous.map_or(0, |row| row[column]);
            predicted.push(byte.wrapping_sub(above));
        }
    }
    predicted
}

fn encode_xref_stream(
    data: &[u8],
    row_width: usize,
    level: crate::FlateLevel,
) -> Result<(Vec<u8>, Option<String>)> {
    let plain = crate::stream_codec::encode_flate(data, level)?;
    let predicted = png_up_predict_rows(data, row_width);
    let predicted = crate::stream_codec::encode_flate(&predicted, level)?;
    let decode_parms = format!(" /DecodeParms << /Predictor 12 /Columns {row_width} >>");
    let plain_cost = plain.len().saturating_add(plain.len().to_string().len());
    let predicted_cost = predicted
        .len()
        .saturating_add(predicted.len().to_string().len())
        .saturating_add(decode_parms.len());
    if predicted_cost < plain_cost {
        Ok((predicted, Some(decode_parms)))
    } else {
        Ok((plain, None))
    }
}

fn encode_xref_entries(
    entries: &[(u8, u64, u16)],
    widths: [usize; 3],
    level: crate::FlateLevel,
) -> Result<(Vec<u8>, Option<String>)> {
    let row_width = widths.iter().sum::<usize>();
    let mut data = Vec::with_capacity(entries.len().saturating_mul(row_width));
    for &(kind, field2, field3) in entries {
        push_xref_stream_entry(&mut data, widths, kind, field2, field3);
    }
    encode_xref_stream(&data, row_width, level)
}

fn xref_representation_cost(
    widths: [usize; 3],
    encoded_len: usize,
    decode_parms: Option<&str>,
) -> usize {
    format!(" /W [{} {} {}]", widths[0], widths[1], widths[2])
        .len()
        .saturating_add(encoded_len)
        .saturating_add(encoded_len.to_string().len())
        .saturating_add(decode_parms.map_or(0, str::len))
}

#[expect(
    clippy::too_many_lines,
    reason = "object-stream output keeps ID planning, offset capture, and xref construction in one stateful writer"
)]
pub fn write_pdf_with_object_streams(
    document: &EditDocument,
    level: crate::FlateLevel,
) -> Result<Vec<u8>> {
    validate_trailer(document)?;
    if document
        .trailer()
        .keys()
        .any(|name| crate::source::is_writer_owned_trailer_key(name, true))
    {
        // A classic input may use an xref-stream dictionary key as custom
        // trailer metadata. It cannot coexist with xref stream mechanics.
        return write_pdf(document);
    }
    let plan = OutputPlan::new(document)?;
    let mut compressed = BTreeMap::<ObjectHandle, (u32, u16)>::new();
    let mut objstm_groups = Vec::<Vec<ObjectHandle>>::new();
    let mut current = Vec::new();
    let catalog_handle = ObjectHandle::Existing(document.source().catalog_id());
    for handle in plan.order.iter().copied() {
        if handle == catalog_handle || current_handle_is_stream(document, handle)? {
            continue;
        }
        current.push(handle);
        if current.len() == OBJECTS_PER_STREAM {
            objstm_groups.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        objstm_groups.push(current);
    }

    let planned_count = plan
        .order
        .len()
        .saturating_add(objstm_groups.len())
        .saturating_add(1);
    output_object_count(planned_count)?;
    let base_count = output_object_count(plan.order.len())?;
    for (group_index, group) in objstm_groups.iter().enumerate() {
        let group_index = u32::try_from(group_index).map_err(|_| Error::TooManyOutputObjects {
            count: planned_count,
        })?;
        let objstm_id = base_count
            .checked_add(group_index)
            .and_then(|id| id.checked_add(1))
            .ok_or(Error::TooManyOutputObjects {
                count: planned_count,
            })?;
        for (index, handle) in group.iter().copied().enumerate() {
            let index = u16::try_from(index).map_err(|_| Error::TooManyOutputObjects {
                count: planned_count,
            })?;
            compressed.insert(handle, (objstm_id, index));
        }
    }
    let mut streams = DirectStreams::new(plan.order.len() + objstm_groups.len())?;

    let mut output = Vec::with_capacity(document.source().bytes().len());
    output.extend_from_slice(b"%PDF-");
    let version = document.source().version().max(PdfVersion::Pdf15);
    output.extend_from_slice(version_bytes(version));
    output.extend_from_slice(b"\n%\xE2\xE3\xCF\xD3\n");

    let mut normal_offsets = BTreeMap::<u32, usize>::new();
    for handle in plan.order.iter().copied() {
        if compressed.contains_key(&handle) {
            continue;
        }
        let id = plan.id(handle)?;
        normal_offsets.insert(id.0, output.len());
        writeln!(&mut output, "{} 0 obj", id.0)?;
        write_handle_object(&mut output, document, &plan, handle, &mut streams)?;
        output.extend_from_slice(b"\nendobj\n");
    }

    for (group_index, group) in objstm_groups.iter().enumerate() {
        let group_index = u32::try_from(group_index).map_err(|_| Error::TooManyOutputObjects {
            count: planned_count,
        })?;
        let id = base_count
            .checked_add(group_index)
            .and_then(|id| id.checked_add(1))
            .ok_or(Error::TooManyOutputObjects {
                count: planned_count,
            })?;
        normal_offsets.insert(id, output.len());
        writeln!(&mut output, "{id} 0 obj")?;
        write_objstm(&mut output, document, &plan, group, level, &mut streams)?;
        output.extend_from_slice(b"\nendobj\n");
    }

    let trailer = write_trailer_entries(document, &plan, &mut streams)?;
    while let Some((id, stream)) = streams.pending.pop_front() {
        normal_offsets.insert(id.0, output.len());
        writeln!(&mut output, "{} 0 obj", id.0)?;
        write_current_object(&mut output, stream, document, &plan, &mut streams, true)?;
        output.extend_from_slice(b"\nendobj\n");
    }
    let xref_id = output_object_count(streams.last_id as usize + 1)?;
    let size = xref_id + 1;
    let xref_offset = output.len();
    normal_offsets.insert(xref_id, xref_offset);
    let mut compressed_by_id = BTreeMap::<u32, (u32, u16)>::new();
    for (handle, entry) in &compressed {
        compressed_by_id.insert(plan.id(*handle)?.0, *entry);
    }

    let mut entries = Vec::with_capacity(size as usize);
    entries.push((0, 0, u16::MAX));
    for id in 1..size {
        if let Some(&(objstm, index)) = compressed_by_id.get(&id) {
            entries.push((2, u64::from(objstm), index));
        } else {
            let offset = normal_offsets.get(&id).copied().ok_or_else(|| {
                Error::Invalid(format!("missing xref-stream offset for output object {id}"))
            })?;
            let offset = u64::try_from(offset)
                .map_err(|_| Error::Invalid("xref-stream offset exceeds u64".to_owned()))?;
            entries.push((1, offset, 0));
        }
    }

    let max_field2 = entries
        .iter()
        .map(|(_, field2, _)| *field2)
        .max()
        .unwrap_or(0);
    let compact_widths = [
        1,
        xref_field_width(max_field2),
        xref_field_width(u64::from(u16::MAX)),
    ];
    let legacy_widths = [1, 8, 2];
    let (compact_xref, compact_decode_parms) =
        encode_xref_entries(&entries, compact_widths, level)?;
    let compact_cost = xref_representation_cost(
        compact_widths,
        compact_xref.len(),
        compact_decode_parms.as_deref(),
    );
    let (legacy_xref, legacy_decode_parms) = if compact_widths == legacy_widths {
        (compact_xref.clone(), compact_decode_parms.clone())
    } else {
        encode_xref_entries(&entries, legacy_widths, level)?
    };
    let legacy_cost = xref_representation_cost(
        legacy_widths,
        legacy_xref.len(),
        legacy_decode_parms.as_deref(),
    );
    let (widths, encoded_xref, xref_decode_parms) = if compact_cost < legacy_cost {
        (compact_widths, compact_xref, compact_decode_parms)
    } else {
        (legacy_widths, legacy_xref, legacy_decode_parms)
    };
    writeln!(&mut output, "{xref_id} 0 obj")?;
    output.extend_from_slice(b"<< /Type /XRef /Size ");
    write!(&mut output, "{size}")?;
    write!(
        &mut output,
        " /W [{} {} {}] /Root ",
        widths[0], widths[1], widths[2]
    )?;
    write!(&mut output, "{} 0 R", plan.catalog.0)?;
    output.extend_from_slice(&trailer);
    output.extend_from_slice(b" /Filter /FlateDecode");
    if let Some(decode_parms) = xref_decode_parms {
        output.extend_from_slice(decode_parms.as_bytes());
    }
    output.extend_from_slice(b" /Length ");
    write!(&mut output, "{}", encoded_xref.len())?;
    output.extend_from_slice(b" >>\nstream\n");
    output.extend_from_slice(&encoded_xref);
    output.extend_from_slice(b"\nendstream\nendobj\nstartxref\n");
    writeln!(&mut output, "{xref_offset}")?;
    output.extend_from_slice(b"%%EOF\n");
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ObjectId, OwnedDictionary, SourcePdf};

    #[test]
    fn writer_handles_deep_mixed_owned_containers_without_recursive_calls() -> crate::Result<()> {
        let document = EditDocument::from_bytes(sample_pdf(false))?;
        let plan = OutputPlan::new(&document)?;
        let depth = 20_000;
        let mut nested = OwnedObject::Integer(42);
        for index in 0..depth {
            nested = if index % 2 == 0 {
                OwnedObject::array(vec![nested])
            } else {
                OwnedObject::Dictionary(OwnedDictionary::from([(b"K".to_vec(), nested)]))
            };
        }
        let mut output = Vec::new();
        let mut streams = DirectStreams::new(plan.order.len())?;
        let result = write_current_object(
            &mut output,
            CurrentValue::Owned(&nested),
            &document,
            &plan,
            &mut streams,
            true,
        );
        assert!(streams.pending.is_empty());
        let mut expected = b"<< /K [".repeat(depth / 2);
        expected.extend_from_slice(b"42");
        expected.extend_from_slice(&b"] >>".repeat(depth / 2));
        result?;
        assert_eq!(output, expected);
        Ok(())
    }

    fn direct_stream(data: &[u8]) -> OwnedObject {
        OwnedObject::Stream {
            dictionary: OwnedDictionary::new(),
            data: crate::StreamData::Owned(data.to_vec().into()),
        }
    }

    #[test]
    fn selected_graph_snapshot_uses_current_references_and_promotes_direct_streams() -> Result<()> {
        let mut document = EditDocument::from_bytes(sample_pdf(false))?;
        let stream = document.add_object(direct_stream(b"selected-payload"));
        let selected = OwnedObject::Dictionary(OwnedDictionary::from([
            (
                b"Ref".to_vec(),
                OwnedObject::Reference(ObjectHandle::New(stream)),
            ),
            (b"Direct".to_vec(), direct_stream(b"direct-payload")),
        ]));
        let snapshot = SourcePdf::from_bytes(write_value_snapshot(
            &document,
            CurrentValue::Owned(&selected),
        )?)?;
        assert_eq!(snapshot.object_count(), 4);
        let xref = snapshot.syntax().xref();
        let catalog = xref
            .get::<hayro_syntax::object::Dict<'_>>(xref.root_id())
            .ok_or_else(|| Error::Invalid("missing snapshot catalog".into()))?;
        let root = catalog
            .get::<hayro_syntax::object::Dict<'_>>(b"Snapshot")
            .ok_or_else(|| Error::Invalid("missing snapshot value".into()))?;
        for (key, expected) in [
            (b"Ref".as_slice(), b"selected-payload".as_slice()),
            (b"Direct", b"direct-payload"),
        ] {
            let stream = root
                .get::<hayro_syntax::object::Stream<'_>>(key)
                .ok_or_else(|| Error::Invalid("missing snapshot stream".into()))?;
            assert_eq!(stream.raw_data().as_ref(), expected);
        }
        Ok(())
    }

    #[test]
    fn both_writers_promote_direct_streams_in_containers_and_trailer() -> crate::Result<()> {
        let mut document = EditDocument::from_bytes(sample_pdf(false))?;
        let mut outer = direct_stream(b"outer");
        outer
            .as_dictionary_mut()
            .ok_or_else(|| Error::Invalid("missing fixture stream dictionary".into()))?
            .insert(b"Nested".to_vec(), direct_stream(b"inner"));
        let array = OwnedObject::array(vec![outer, direct_stream(b"sibling")]);
        let catalog = document.source().catalog_id();
        document
            .edit_object(catalog)?
            .as_dictionary_mut()
            .ok_or_else(|| Error::Invalid("missing fixture catalog".into()))?
            .insert(b"Custom".to_vec(), array);
        document
            .trailer_mut()
            .insert(b"TrailerStream".to_vec(), direct_stream(b"trailer"));
        for output in [
            write_pdf(&document)?,
            write_pdf_with_object_streams(&document, crate::FlateLevel::PROCESSING)?,
        ] {
            let rewritten = EditDocument::from_bytes(output)?;
            let catalog = rewritten
                .source()
                .materialize(rewritten.source().catalog_id())?;
            let Some(OwnedObject::Array(values)) = catalog
                .as_dictionary()
                .and_then(|d| d.get(b"Custom".as_slice()))
            else {
                return Err(Error::Invalid("missing promoted stream array".into()));
            };
            let [
                OwnedObject::Reference(outer),
                OwnedObject::Reference(sibling),
            ] = values.as_slice()
            else {
                return Err(Error::Invalid("direct stream survived in array".into()));
            };
            assert_eq!(
                rewritten.decoded_content_stream_data(*outer)?.as_slice(),
                b"outer"
            );
            assert_eq!(
                rewritten.decoded_content_stream_data(*sibling)?.as_slice(),
                b"sibling"
            );
            let outer = rewritten
                .current_owned_object(*outer)?
                .ok_or_else(|| Error::Invalid("missing outer stream".into()))?;
            let Some(OwnedObject::Reference(inner)) = outer
                .as_dictionary()
                .and_then(|d| d.get(b"Nested".as_slice()))
            else {
                return Err(Error::Invalid("nested direct stream survived".into()));
            };
            assert_eq!(
                rewritten.decoded_content_stream_data(*inner)?.as_slice(),
                b"inner"
            );
            let Some(OwnedObject::Reference(trailer)) =
                rewritten.trailer().get(b"TrailerStream".as_slice())
            else {
                return Err(Error::Invalid("direct stream survived in trailer".into()));
            };
            assert_eq!(
                rewritten.decoded_content_stream_data(*trailer)?.as_slice(),
                b"trailer"
            );
        }
        Ok(())
    }

    #[test]
    fn xref_stream_writer_preserves_conflicting_classic_trailer_metadata() -> crate::Result<()> {
        let mut document = EditDocument::from_bytes(sample_pdf(false))?;
        document.trailer_mut().insert(
            b"Type".to_vec(),
            OwnedObject::Name(b"CustomTrailer".to_vec()),
        );
        let bytes = write_pdf_with_object_streams(&document, crate::FlateLevel::PROCESSING)?;
        assert!(
            bytes
                .windows(b"trailer\n".len())
                .any(|window| window == b"trailer\n")
        );
        let rewritten = EditDocument::from_bytes(bytes)?;
        assert_eq!(
            rewritten.trailer().get(b"Type".as_slice()),
            Some(&OwnedObject::Name(b"CustomTrailer".to_vec()))
        );
        document
            .trailer_mut()
            .insert(b"Root".to_vec(), OwnedObject::Null);
        assert!(write_pdf(&document).is_err());
        assert!(write_pdf_with_object_streams(&document, crate::FlateLevel::PROCESSING).is_err());
        Ok(())
    }

    #[test]
    fn pdf_name_escapes_all_delimiters_and_roundtrips_decoded_bytes() -> crate::Result<()> {
        let bytes = (1_u8..=u8::MAX).collect::<Vec<_>>();
        let mut encoded = Vec::new();
        write_pdf_name(&mut encoded, &bytes);
        assert!(!encoded.contains(&b'{') && !encoded.contains(&b'}'));
        let name = hayro_syntax::object::Name::from_bytes(&encoded)
            .ok_or_else(|| Error::Invalid("generated name could not be parsed".into()))?;
        assert_eq!(name.as_ref(), bytes);
        Ok(())
    }

    #[test]
    fn generated_output_ids_respect_signed_pdf_object_domain() -> crate::Result<()> {
        assert_eq!(output_object_count(MAX_OUTPUT_OBJECTS)?, i32::MAX as u32);
        assert!(output_object_count(MAX_OUTPUT_OBJECTS + 1).is_err());
        let mut streams = DirectStreams::new(MAX_OUTPUT_OBJECTS - 1)?;
        let stream = direct_stream(b"x");
        assert_eq!(
            streams.promote(CurrentValue::Owned(&stream))?.0,
            i32::MAX as u32
        );
        assert!(streams.promote(CurrentValue::Owned(&stream)).is_err());
        Ok(())
    }

    #[test]
    fn xref_field_width_is_minimal() {
        assert_eq!(xref_field_width(0), 1);
        assert_eq!(xref_field_width(0xff), 1);
        assert_eq!(xref_field_width(0x100), 2);
        assert_eq!(xref_field_width(0xff_ffff), 3);
        assert_eq!(xref_field_width(0x100_0000), 4);
        assert_eq!(xref_field_width(u64::MAX), 8);
    }

    #[test]
    fn png_up_predictor_emits_filter_byte_and_row_deltas() {
        let predicted = png_up_predict_rows(&[0, 1, 2, 0, 2, 4], 3);
        assert_eq!(predicted, [2, 0, 1, 2, 2, 0, 1, 2]);
    }

    #[test]
    fn xref_predictor_is_admitted_only_for_total_encoded_savings() -> crate::Result<()> {
        let mut evolving = Vec::with_capacity(4096 * 6);
        for index in 0_u32..4096 {
            let bytes = index.to_be_bytes();
            evolving.extend_from_slice(&[1, bytes[1], bytes[2], bytes[3], 0, 0]);
        }
        let (_, decode_parms) = encode_xref_stream(&evolving, 6, crate::FlateLevel::PROCESSING)?;
        assert!(decode_parms.is_some());

        let tiny = [0_u8, 0, 0, 0];
        let (_, decode_parms) =
            encode_xref_stream(&tiny, tiny.len(), crate::FlateLevel::PROCESSING)?;
        assert!(decode_parms.is_none());
        Ok(())
    }

    #[test]
    fn compact_xref_widths_fall_back_when_flate_is_larger() -> crate::Result<()> {
        let entries = [
            (0, 0, u16::MAX),
            (1, 15, 0),
            (2, 6, 0),
            (2, 6, 1),
            (2, 6, 2),
            (1, 64, 0),
            (1, 2_674_847, 0),
            (1, 2_675_307, 0),
        ];
        let compact_widths = [1, 3, 2];
        let legacy_widths = [1, 8, 2];
        let (compact, compact_decode_parms) =
            encode_xref_entries(&entries, compact_widths, crate::FlateLevel::PROCESSING)?;
        let (legacy, legacy_decode_parms) =
            encode_xref_entries(&entries, legacy_widths, crate::FlateLevel::PROCESSING)?;
        assert!(
            xref_representation_cost(
                compact_widths,
                compact.len(),
                compact_decode_parms.as_deref(),
            ) >= xref_representation_cost(
                legacy_widths,
                legacy.len(),
                legacy_decode_parms.as_deref(),
            )
        );
        Ok(())
    }

    #[test]
    fn object_stream_writer_round_trips_predicted_xref_stream() -> crate::Result<()> {
        let document = EditDocument::from_bytes(sample_pdf(false))?;
        let output = write_pdf_with_object_streams(&document, crate::FlateLevel::PROCESSING)?;
        assert!(
            !output
                .windows(b"/W [1 8 2]".len())
                .any(|window| window == b"/W [1 8 2]")
        );
        let rewritten = SourcePdf::from_bytes(output)?;
        assert_eq!(rewritten.page_count(), 1);
        assert_eq!(rewritten.object_count(), 6);
        Ok(())
    }

    #[test]
    fn compact_writer_round_trips_and_drops_unreachable_objects() -> crate::Result<()> {
        let document = match EditDocument::from_bytes(sample_pdf(true)) {
            Ok(document) => document,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "sample PDF should parse: {error}"
                )));
            }
        };
        let output = match write_pdf(&document) {
            Ok(output) => output,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewrite should succeed: {error}"
                )));
            }
        };
        let rewritten = match SourcePdf::from_bytes(output) {
            Ok(source) => source,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten PDF should parse: {error}"
                )));
            }
        };

        assert_eq!(rewritten.page_count(), 1);
        assert_eq!(rewritten.object_count(), 4);
        let stream = match rewritten.stream_data(ObjectId::new(4, 0)) {
            Ok(stream) => stream,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten stream should exist: {error}"
                )));
            }
        };
        assert_eq!(stream.as_ref(), b"q Q");
        Ok(())
    }

    #[test]
    fn both_writers_reject_non_dictionary_catalogs() -> crate::Result<()> {
        let mut document = EditDocument::from_bytes(sample_pdf(false))?;
        let catalog = document.source().catalog_id();
        document
            .overlay_mut()
            .replace(catalog, OwnedObject::Integer(42));
        assert!(write_pdf(&document).is_err());
        assert!(write_pdf_with_object_streams(&document, crate::FlateLevel::PROCESSING).is_err());
        Ok(())
    }

    #[test]
    fn compact_writer_serializes_overlay_edits() -> crate::Result<()> {
        let mut document = match EditDocument::from_bytes(sample_pdf(false)) {
            Ok(document) => document,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "sample PDF should parse: {error}"
                )));
            }
        };
        let catalog_id = document.source().catalog_id();
        let catalog = match document.edit_object(catalog_id) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "catalog should materialize: {error}"
                )));
            }
        };
        let Some(dictionary) = catalog.as_dictionary_mut() else {
            return Err(crate::Error::Invalid(
                "catalog should be a dictionary".to_owned(),
            ));
        };
        dictionary.insert(b"Lang".to_vec(), OwnedObject::String(b"en-GB".to_vec()));

        let added = document
            .overlay_mut()
            .add(OwnedObject::Dictionary(OwnedDictionary::new()));
        let catalog = match document.edit_object(catalog_id) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "catalog should remain editable: {error}"
                )));
            }
        };
        let Some(dictionary) = catalog.as_dictionary_mut() else {
            return Err(crate::Error::Invalid(
                "catalog should be a dictionary".to_owned(),
            ));
        };
        dictionary.insert(
            b"PieceInfo".to_vec(),
            OwnedObject::Reference(ObjectHandle::New(added)),
        );

        let output = match write_pdf(&document) {
            Ok(output) => output,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewrite should succeed: {error}"
                )));
            }
        };
        let rewritten = match SourcePdf::from_bytes(output) {
            Ok(source) => source,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten PDF should parse: {error}"
                )));
            }
        };
        assert_eq!(rewritten.object_count(), 5);
        let catalog = match rewritten.materialize(rewritten.catalog_id()) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten catalog should materialize: {error}"
                )));
            }
        };
        let dictionary = match catalog {
            OwnedObject::Dictionary(dictionary) => dictionary,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected catalog dictionary, got {other:?}"
                )));
            }
        };
        assert_eq!(
            dictionary.get(b"Lang".as_slice()),
            Some(&OwnedObject::String(b"en-GB".to_vec()))
        );
        Ok(())
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "the trailer round-trip scenario keeps construction, rewrite, and all preserved-reference assertions together for end-to-end readability"
    )]
    fn compact_writer_preserves_trailer_state_and_its_references() -> crate::Result<()> {
        let document = match EditDocument::from_bytes(sample_pdf_with_trailer_state()) {
            Ok(document) => document,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "sample PDF should parse: {error}"
                )));
            }
        };
        let output = match write_pdf(&document) {
            Ok(output) => output,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewrite should succeed: {error}"
                )));
            }
        };
        let rewritten = match SourcePdf::from_bytes(output) {
            Ok(source) => source,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten PDF should parse: {error}"
                )));
            }
        };

        assert_eq!(rewritten.object_count(), 6);
        let trailer = rewritten.preserved_trailer();
        assert!(!trailer.contains_key(b"Size".as_slice()));
        assert!(!trailer.contains_key(b"Root".as_slice()));

        let id = match trailer.get(b"ID".as_slice()) {
            Some(OwnedObject::Array(id)) => id,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected trailer ID array, got {other:?}"
                )));
            }
        };
        assert_eq!(
            id.as_slice(),
            &[
                OwnedObject::String(vec![0x01, 0x02]),
                OwnedObject::String(b"abc".to_vec()),
            ]
        );

        let info_id = match trailer.get(b"Info".as_slice()) {
            Some(OwnedObject::Reference(ObjectHandle::Existing(id))) => *id,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected indirect Info dictionary, got {other:?}"
                )));
            }
        };
        let info = match rewritten.materialize(info_id) {
            Ok(OwnedObject::Dictionary(info)) => info,
            Ok(other) => {
                return Err(crate::Error::Invalid(format!(
                    "expected Info dictionary, got {other:?}"
                )));
            }
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "Info dictionary should survive: {error}"
                )));
            }
        };
        assert_eq!(
            info.get(b"Producer".as_slice()),
            Some(&OwnedObject::String(b"pdf-redox-test".to_vec()))
        );

        let custom = match trailer.get(b"Custom".as_slice()) {
            Some(OwnedObject::Dictionary(custom)) => custom,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected custom trailer dictionary, got {other:?}"
                )));
            }
        };
        assert_eq!(
            custom.get(b"Flag".as_slice()),
            Some(&OwnedObject::Boolean(true))
        );
        let custom_ref = match custom.get(b"Ref".as_slice()) {
            Some(OwnedObject::Reference(ObjectHandle::Existing(id))) => *id,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected custom trailer reference, got {other:?}"
                )));
            }
        };
        match rewritten.materialize(custom_ref) {
            Ok(OwnedObject::Dictionary(dictionary)) => assert_eq!(
                dictionary.get(b"Kept".as_slice()),
                Some(&OwnedObject::Boolean(true))
            ),
            Ok(other) => {
                return Err(crate::Error::Invalid(format!(
                    "expected retained custom object, got {other:?}"
                )));
            }
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "custom trailer reference should survive: {error}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn compact_writer_preserves_xref_stream_trailer_state_without_xref_mechanics()
    -> crate::Result<()> {
        let document = match EditDocument::from_bytes(sample_xref_stream_pdf_with_trailer_state()?)
        {
            Ok(document) => document,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "xref-stream sample should parse: {error}"
                )));
            }
        };
        let output = match write_pdf(&document) {
            Ok(output) => output,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewrite should succeed: {error}"
                )));
            }
        };
        assert!(
            output
                .windows(b"xref\n".len())
                .any(|window| window == b"xref\n")
        );
        assert!(!output.windows(b"/W ".len()).any(|window| window == b"/W "));
        assert!(
            !output
                .windows(b"/Index ".len())
                .any(|window| window == b"/Index ")
        );

        let rewritten = match SourcePdf::from_bytes(output) {
            Ok(source) => source,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten PDF should parse: {error}"
                )));
            }
        };
        assert_eq!(rewritten.object_count(), 4);
        let trailer = rewritten.preserved_trailer();
        assert!(trailer.contains_key(b"Info".as_slice()));
        assert!(trailer.contains_key(b"ID".as_slice()));
        let custom = match trailer.get(b"Custom".as_slice()) {
            Some(OwnedObject::Dictionary(custom)) => custom,
            other => {
                return Err(crate::Error::Invalid(format!(
                    "expected custom trailer dictionary, got {other:?}"
                )));
            }
        };
        assert_eq!(
            custom.get(b"Flag".as_slice()),
            Some(&OwnedObject::Boolean(true))
        );
        assert!(!trailer.contains_key(b"Type".as_slice()));
        assert!(!trailer.contains_key(b"W".as_slice()));
        assert!(!trailer.contains_key(b"Index".as_slice()));
        assert!(!trailer.contains_key(b"Length".as_slice()));
        assert!(!trailer.contains_key(b"DL".as_slice()));
        Ok(())
    }

    #[test]
    fn undefined_source_reference_rewrites_as_null() -> crate::Result<()> {
        let mut document = match EditDocument::from_bytes(sample_pdf(false)) {
            Ok(document) => document,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "sample PDF should parse: {error}"
                )));
            }
        };
        let catalog_id = document.source().catalog_id();
        let catalog = match document.edit_object(catalog_id) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "catalog should materialize: {error}"
                )));
            }
        };
        let Some(dictionary) = catalog.as_dictionary_mut() else {
            return Err(crate::Error::Invalid(
                "catalog should be a dictionary".to_owned(),
            ));
        };
        dictionary.insert(
            b"Missing".to_vec(),
            OwnedObject::Reference(ObjectHandle::Existing(ObjectId::new(99, 0))),
        );

        let output = match write_pdf(&document) {
            Ok(output) => output,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewrite should succeed: {error}"
                )));
            }
        };
        let rewritten = match SourcePdf::from_bytes(output) {
            Ok(source) => source,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten PDF should parse: {error}"
                )));
            }
        };
        let catalog = match rewritten.materialize(rewritten.catalog_id()) {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "rewritten catalog should materialize: {error}"
                )));
            }
        };
        let OwnedObject::Dictionary(dictionary) = catalog else {
            return Err(crate::Error::Invalid(
                "expected catalog dictionary".to_owned(),
            ));
        };
        assert_eq!(
            dictionary.get(b"Missing".as_slice()),
            Some(&OwnedObject::Null)
        );
        Ok(())
    }

    #[test]
    fn owned_reals_use_source_number_canonicalization() -> crate::Result<()> {
        for (value, expected) in [
            (-2.360_999_999_999_999_8, b"-2.3609999999999998".as_slice()),
            (-1.511_000_000_000_000_1, b"-1.5110000000000001".as_slice()),
            (-1.710_999_999_999_999_9, b"-1.7109999999999999".as_slice()),
            (1.684_000_000_000_000_2, b"1.6840000000000002".as_slice()),
            (-0.0, b"0".as_slice()),
        ] {
            let mut output = Vec::new();
            write_pdf_real(&mut output, value)?;
            assert_eq!(output, expected);

            let number = Number::from_bytes(&output)
                .ok_or_else(|| crate::Error::Invalid("written real should parse".to_owned()))?;
            assert_eq!(
                number.as_f64().to_bits(),
                if value == 0.0 {
                    0.0_f64.to_bits()
                } else {
                    value.to_bits()
                }
            );
            let mut rewritten = Vec::new();
            write_source_number(&mut rewritten, &number)?;
            assert_eq!(rewritten, output);
        }
        Ok(())
    }

    #[test]
    fn scientific_reals_expand_to_pdf_decimal_syntax() -> crate::Result<()> {
        let small = match expand_scientific("1.25e-7") {
            Ok(value) => value,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "scientific real should expand: {error}"
                )));
            }
        };
        let large = match expand_scientific("-2e3") {
            Ok(value) => value,
            Err(error) => {
                return Err(crate::Error::Invalid(format!(
                    "scientific real should expand: {error}"
                )));
            }
        };
        assert_eq!(small, "0.000000125");
        assert_eq!(large, "-2000");
        Ok(())
    }

    #[test]
    fn large_source_integer_does_not_round_through_f64() -> crate::Result<()> {
        use hayro_syntax::object::FromBytes;

        let Some(number) = hayro_syntax::object::Number::from_bytes(b"9007199254740993") else {
            return Err(crate::Error::Invalid("integer should parse".to_owned()));
        };
        let mut output = Vec::new();
        if let Err(error) = write_source_number(&mut output, &number) {
            return Err(crate::Error::Invalid(format!(
                "integer should serialize: {error}"
            )));
        }
        assert_eq!(output, b"9007199254740993");
        Ok(())
    }

    fn sample_xref_stream_pdf_with_trailer_state() -> crate::Result<Vec<u8>> {
        let mut pdf = b"%PDF-1.5\n".to_vec();
        let mut offsets = Vec::new();
        append_object(
            &mut pdf,
            &mut offsets,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"3 0 obj\n<< /Producer (pdf-redox-test) >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"4 0 obj\n<< /Kept true >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"5 0 obj\n<< /Orphan true >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        let mut entries = Vec::new();
        push_xref_entry(&mut entries, 0, 0, 65535);
        for &offset in &offsets {
            push_xref_entry(
                &mut entries,
                1,
                u32::try_from(offset).map_err(|_| {
                    crate::Error::Invalid("test xref offset exceeds u32".to_owned())
                })?,
                0,
            );
        }
        push_xref_entry(
            &mut entries,
            1,
            u32::try_from(xref_offset)
                .map_err(|_| crate::Error::Invalid("test xref offset exceeds u32".to_owned()))?,
            0,
        );

        pdf.extend_from_slice(
            format!(
                "6 0 obj\n<< /Type /XRef /Size 7 /W [1 4 2] /Root 1 0 R /Info 3 0 R /ID [<0102> (abc)] /Custom << /Flag true /Ref 4 0 R >> /Length {} /DL {} >>\nstream\n",
                entries.len(),
                entries.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&entries);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        Ok(pdf)
    }

    fn push_xref_entry(entries: &mut Vec<u8>, kind: u8, field2: u32, field3: u16) {
        entries.push(kind);
        entries.extend_from_slice(&field2.to_be_bytes());
        entries.extend_from_slice(&field3.to_be_bytes());
    }

    fn sample_pdf_with_trailer_state() -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        append_object(
            &mut pdf,
            &mut offsets,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Resources << >> /Contents 4 0 R >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"4 0 obj\n<< /Length 3 >>\nstream\nq Q\nendstream\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"5 0 obj\n<< /Producer (pdf-redox-test) >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"6 0 obj\n<< /Kept true >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"7 0 obj\n<< /Orphan true >>\nendobj\n",
        );

        let xref_offset = pdf.len();
        pdf.extend_from_slice(b"xref\n0 8\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size 8 /Root 1 0 R /Info 5 0 R /ID [<0102> (abc)] /Custom << /Flag true /Ref 6 0 R >> >>\nstartxref\n{xref_offset}\n%%EOF\n"
            )
            .as_bytes(),
        );
        pdf
    }

    fn sample_pdf(include_orphan: bool) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        append_object(
            &mut pdf,
            &mut offsets,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Resources << >> /Contents 4 0 R >>\nendobj\n",
        );
        append_object(
            &mut pdf,
            &mut offsets,
            b"4 0 obj\n<< /Length 3 >>\nstream\nq Q\nendstream\nendobj\n",
        );
        if include_orphan {
            append_object(
                &mut pdf,
                &mut offsets,
                b"5 0 obj\n<< /Unused true >>\nendobj\n",
            );
        }

        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                if include_orphan { 6 } else { 5 }
            )
            .as_bytes(),
        );
        pdf
    }

    fn append_object(pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, object: &[u8]) {
        offsets.push(pdf.len());
        pdf.extend_from_slice(object);
    }
}

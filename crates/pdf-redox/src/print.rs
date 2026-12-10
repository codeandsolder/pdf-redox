use crate::geometry::Matrix;
use crate::images::{ImageResizeEncoding, ImageResizeTarget, dimension, resize_source_safe};
use crate::{
    Result,
    content::{
        object_subtype, page_user_unit, page_xobject_bindings, resolved_finite_number_array,
        resource_xobject_bindings, verified_form_content, verified_page_content,
    },
};
use num_traits::ToPrimitive;
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_FORM_DEPTH: usize = 64;
const MIN_DOWNSAMPLE_PIXEL_REDUCTION_PERCENT: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImagePlacement {
    pub width_px: u32,
    pub height_px: u32,
    pub max_width_points: f64,
    pub max_height_points: f64,
    pub uses: usize,
}

impl ImagePlacement {
    pub fn target_dimensions(self, target_ppi: u32) -> (u32, u32) {
        fn target_axis(points: f64, pixels: u32, target_ppi: u32) -> u32 {
            let desired = (points * f64::from(target_ppi) / 72.0).ceil();
            if !desired.is_finite() {
                return pixels;
            }
            if desired <= 1.0 {
                return 1.min(pixels);
            }
            if desired >= f64::from(pixels) {
                return pixels;
            }
            desired.to_u32().unwrap_or(pixels)
        }

        (
            target_axis(self.max_width_points, self.width_px, target_ppi),
            target_axis(self.max_height_points, self.height_px, target_ppi),
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrintPlacementStats {
    pub images_placed: usize,
    pub image_uses: usize,
    pub downsample_candidates: usize,
    pub existing_jpeg_resize_candidates: usize,
    pub flate_resize_candidates: usize,
    pub source_pixels: u64,
    pub target_pixels: u64,
    pub geometry_complete: bool,
    pub explicit_geometry_complete: bool,
    pub unproven_placement_images: usize,
}

#[derive(Debug, Clone, Copy)]
struct CowDrawEvent {
    target: crate::ObjectHandle,
    ctm: Matrix,
}

#[derive(Debug)]
struct CowPlacementScanner {
    xobjects: BTreeMap<Vec<u8>, crate::ObjectHandle>,
    ctm: Matrix,
    stack: Vec<Matrix>,
    draws: Vec<CowDrawEvent>,
    complete: bool,
}

impl CowPlacementScanner {
    const fn new(
        xobjects: BTreeMap<Vec<u8>, crate::ObjectHandle>,
        base_ctm: Matrix,
        complete: bool,
    ) -> Self {
        Self {
            xobjects,
            ctm: base_ctm,
            stack: Vec::new(),
            draws: Vec::new(),
            complete,
        }
    }

    fn instruction(&mut self, instruction: &hayro_syntax::content::Instruction<'_, '_>) {
        let operand_count = instruction.operand_spans().len();
        match &instruction.operator[..] {
            b"q" => {
                if operand_count != 0 {
                    self.complete = false;
                }
                self.stack.push(self.ctm);
            }
            b"Q" => {
                if operand_count != 0 {
                    self.complete = false;
                }
                if let Some(ctm) = self.stack.pop() {
                    self.ctm = ctm;
                } else {
                    self.complete = false;
                }
            }
            b"cm" => {
                if let Some(values) =
                    crate::content_stream::instruction_number_array::<6>(instruction)
                {
                    self.ctm.concat(Matrix::from(values));
                    self.complete &= self.ctm.is_finite();
                } else {
                    self.complete = false;
                }
            }
            b"Do" => {
                if operand_count != 1 {
                    self.complete = false;
                    return;
                }
                let Some(name) = instruction
                    .operands()
                    .next()
                    .and_then(crate::content_stream::operand_name)
                else {
                    self.complete = false;
                    return;
                };
                if let Some(target) = self.xobjects.get(name).copied() {
                    self.draws.push(CowDrawEvent {
                        target,
                        ctm: self.ctm,
                    });
                } else {
                    self.complete = false;
                }
            }
            _ => {}
        }
    }

    fn scan(&mut self, content: &[u8]) -> crate::Result<()> {
        let incomplete = crate::content_stream::visit_instructions(content, |instruction| {
            self.instruction(instruction);
            Ok(())
        })?;
        if incomplete || !self.stack.is_empty() {
            self.complete = false;
        }
        Ok(())
    }
}

fn cow_form_matrix(
    document: &crate::EditDocument,
    value: Option<crate::source::CurrentValue<'_>>,
) -> Result<Option<Matrix>> {
    let Some(value) = value else {
        return Ok(Some(Matrix::default()));
    };
    if value.is_null() {
        return Ok(Some(Matrix::default()));
    }
    Ok(resolved_finite_number_array::<6>(document, value)?.map(Matrix::from))
}

fn cow_record_image(
    document: &crate::EditDocument,
    placements: &mut HashMap<crate::ObjectHandle, ImagePlacement>,
    handle: crate::ObjectHandle,
    ctm: Matrix,
) -> Result<bool> {
    let Some(object) = document.current_owned_object(handle)? else {
        return Ok(false);
    };
    let Some(dictionary) = object.as_dictionary() else {
        return Ok(false);
    };
    let (Some(width_px), Some(height_px)) = (
        dimension(document, dictionary, b"Width")?,
        dimension(document, dictionary, b"Height")?,
    ) else {
        return Ok(false);
    };
    let width_points = ctm.a.hypot(ctm.b);
    let height_points = ctm.c.hypot(ctm.d);
    if !ctm.is_finite() || !width_points.is_finite() || !height_points.is_finite() {
        return Ok(false);
    }
    if width_points <= 0.0 || height_points <= 0.0 {
        return Ok(true);
    }
    placements
        .entry(handle)
        .and_modify(|placement| {
            placement.max_width_points = placement.max_width_points.max(width_points);
            placement.max_height_points = placement.max_height_points.max(height_points);
            placement.uses = placement.uses.saturating_add(1);
        })
        .or_insert(ImagePlacement {
            width_px,
            height_px,
            max_width_points: width_points,
            max_height_points: height_points,
            uses: 1,
        });
    Ok(true)
}

struct CowPlacementWalkState<'a> {
    placements: &'a mut HashMap<crate::ObjectHandle, ImagePlacement>,
    form_stack: &'a mut HashSet<crate::ObjectHandle>,
    complete: &'a mut bool,
}

fn cow_scan_form(
    document: &crate::EditDocument,
    form: crate::ObjectHandle,
    outer_ctm: Matrix,
    inherited_xobjects: &BTreeMap<Vec<u8>, crate::ObjectHandle>,
    state: &mut CowPlacementWalkState<'_>,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_FORM_DEPTH || !state.form_stack.insert(form) {
        *state.complete = false;
        return Ok(());
    }
    let result = (|| {
        let Some(object) = document.current_value(form)? else {
            *state.complete = false;
            return Ok(());
        };
        if !object.has_dictionary() {
            *state.complete = false;
            return Ok(());
        }
        let mut base_ctm = outer_ctm;
        let Some(matrix) = cow_form_matrix(document, object.dictionary_entry(b"Matrix"))? else {
            *state.complete = false;
            return Ok(());
        };
        base_ctm.concat(matrix);
        if !base_ctm.is_finite() {
            *state.complete = false;
            return Ok(());
        }
        let (xobjects, scope_complete) =
            if let Some(resources) = object.dictionary_entry(b"Resources") {
                let bindings = resource_xobject_bindings(document, Some(resources))?;
                (bindings.handles, bindings.complete)
            } else {
                (inherited_xobjects.clone(), true)
            };
        if !scope_complete {
            *state.complete = false;
        }
        let Some(content) = verified_form_content(document, form)? else {
            *state.complete = false;
            return Ok(());
        };
        let mut scanner = CowPlacementScanner::new(xobjects, base_ctm, scope_complete);
        if scanner.scan(&content).is_err() || !scanner.complete {
            *state.complete = false;
        }
        let current = scanner.xobjects.clone();
        for draw in scanner.draws {
            match object_subtype(document, draw.target)?.as_deref() {
                Some(b"Image") => {
                    *state.complete &=
                        cow_record_image(document, state.placements, draw.target, draw.ctm)?;
                }
                Some(b"Form") => {
                    cow_scan_form(document, draw.target, draw.ctm, &current, state, depth + 1)?;
                }
                _ => *state.complete = false,
            }
        }
        Ok(())
    })();
    state.form_stack.remove(&form);
    result
}

#[derive(Debug, Default)]
pub struct PrintPlanHayro {
    pub stats: PrintPlacementStats,
    pub resize_targets: BTreeMap<crate::ObjectHandle, ImageResizeTarget>,
}

struct ExplicitPlacements {
    placements: HashMap<crate::ObjectHandle, ImagePlacement>,
    complete: bool,
}

fn explicit_placements(
    document: &crate::EditDocument,
    pages: &[crate::ObjectHandle],
) -> Result<ExplicitPlacements> {
    let mut placements = HashMap::new();
    let mut complete = true;
    for &page in pages {
        let bindings = page_xobject_bindings(document, page)?;
        let (xobjects, scope_complete) = (bindings.handles, bindings.complete);
        if !scope_complete {
            complete = false;
        }
        let mut base_ctm = Matrix::default();
        let Some(user_unit) = page_user_unit(document, page)? else {
            complete = false;
            continue;
        };
        base_ctm.scale(user_unit, user_unit);
        let Some(content) = verified_page_content(document, page)? else {
            complete = false;
            continue;
        };
        let mut scanner = CowPlacementScanner::new(xobjects, base_ctm, scope_complete);
        if scanner.scan(&content).is_err() || !scanner.complete {
            complete = false;
        }
        let current = scanner.xobjects.clone();
        let mut form_stack = HashSet::new();
        for draw in scanner.draws {
            match object_subtype(document, draw.target)?.as_deref() {
                Some(b"Image") => {
                    complete &= cow_record_image(document, &mut placements, draw.target, draw.ctm)?;
                }
                Some(b"Form") => {
                    let mut state = CowPlacementWalkState {
                        placements: &mut placements,
                        form_stack: &mut form_stack,
                        complete: &mut complete,
                    };
                    cow_scan_form(document, draw.target, draw.ctm, &current, &mut state, 0)?;
                }
                _ => complete = false,
            }
        }
    }

    Ok(ExplicitPlacements {
        placements,
        complete,
    })
}

pub fn plan_print_downsampling(
    document: &crate::EditDocument,
    pages: &[crate::ObjectHandle],
    target_ppi: u32,
) -> Result<PrintPlanHayro> {
    let ExplicitPlacements {
        placements,
        mut complete,
    } = explicit_placements(document, pages)?;
    let (all_pages, nodes) = crate::preservation::preservation_page_tree_targets(document)?;
    let scanned_pages: HashSet<_> = pages.iter().copied().collect();
    complete &= all_pages
        .iter()
        .all(|page| page.path.is_empty() && scanned_pages.contains(&page.root));
    let unproven = crate::content_scopes::ContentScopes::collect(document, &all_pages, &nodes)?
        .implicit_image_placements(document)?;
    let mut plan = PrintPlanHayro {
        stats: PrintPlacementStats {
            images_placed: placements.len(),
            geometry_complete: complete && unproven.is_empty(),
            explicit_geometry_complete: complete,
            unproven_placement_images: unproven.len(),
            ..Default::default()
        },
        resize_targets: BTreeMap::new(),
    };
    for (image, placement) in placements {
        plan.stats.image_uses = plan.stats.image_uses.saturating_add(placement.uses);
        let (target_width, target_height) = placement.target_dimensions(target_ppi);
        let source_pixels = u64::from(placement.width_px) * u64::from(placement.height_px);
        let target_pixels = u64::from(target_width) * u64::from(target_height);
        let downsample = target_width < placement.width_px || target_height < placement.height_px;
        if downsample {
            plan.stats.downsample_candidates = plan.stats.downsample_candidates.saturating_add(1);
        }
        plan.stats.source_pixels = plan.stats.source_pixels.saturating_add(source_pixels);
        plan.stats.target_pixels = plan.stats.target_pixels.saturating_add(target_pixels);
        let clears_gate = u128::from(target_pixels) * 100
            <= u128::from(source_pixels) * u128::from(100 - MIN_DOWNSAMPLE_PIXEL_REDUCTION_PERCENT);
        if !downsample || !clears_gate || !complete || unproven.contains(&image) {
            continue;
        }
        let Some(object) = document.current_owned_object(image)? else {
            continue;
        };
        let Some(dictionary) = object.as_dictionary() else {
            continue;
        };
        let target = if resize_source_safe(document, dictionary, ImageResizeEncoding::Jpeg)? {
            plan.stats.existing_jpeg_resize_candidates =
                plan.stats.existing_jpeg_resize_candidates.saturating_add(1);
            Some(ImageResizeTarget::jpeg(target_width, target_height))
        } else if resize_source_safe(document, dictionary, ImageResizeEncoding::Flate)? {
            plan.stats.flate_resize_candidates =
                plan.stats.flate_resize_candidates.saturating_add(1);
            Some(ImageResizeTarget::flate(target_width, target_height))
        } else {
            None
        };
        let Some(target) = target else {
            continue;
        };
        plan.resize_targets.insert(image, target);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EditDocument, ObjectHandle, ObjectId, test_support::ClassicPdfBuilder};

    fn image_fixture(kind: &[u8], invalid_matrix: bool) -> Result<Vec<u8>> {
        let mut pdf = ClassicPdfBuilder::new();
        pdf.object(1, b"<< /Type /Catalog /Pages 2 0 R >>")?;
        pdf.object(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 /Resources << /XObject << /Shared 5 0 R /Safe 6 0 R /Nested 15 0 R >> /Font << /F 8 0 R >> /Pattern << /P 10 0 R >> /ExtGState << /G 12 0 R >> >> >>")?;
        pdf.object(3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Annots [7 0 R] >>")?;
        pdf.stream(4, b"", b"q /Shared Do /Safe Do /Nested Do Q BT /F 12 Tf (A) Tj ET /Pattern cs /P scn 0 0 5 5 re f /G gs 0 0 5 5 re f")?;
        let image = b"/Type /XObject /Subtype /Image /Width 100 /Height 100 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode";
        let bytes = crate::stream_codec::encode_flate(&[127; 10_000], crate::FlateLevel::SIZE)?;
        pdf.stream(5, image, &bytes)?;
        pdf.stream(6, image, &bytes)?;
        pdf.object(
            7,
            b"<< /Type /Annot /Subtype /Stamp /Rect [0 0 100 100] /AP << /N 9 0 R >> >>",
        )?;
        pdf.object(8, b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FontMatrix [1 0 0 1 0 0] /FirstChar 65 /LastChar 65 /Widths [1] /Encoding << /Differences [65 /A] >> /CharProcs << /A 11 0 R >> >>")?;
        let paint = b"q 100 0 0 100 0 0 cm /Shared Do Q";
        let empty = b"0 0 1 1 re f";
        pdf.stream(
            9,
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1]",
            if kind == b"appearance" {
                paint.as_slice()
            } else {
                empty.as_slice()
            },
        )?;
        if kind == b"shading" {
            pdf.object(10, b"<< /Type /Pattern /PatternType 2 /ExtGState << /SMask << /S /Alpha /G 13 0 R >> >> /Shading << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 1 1] /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>")?;
        } else {
            pdf.stream(10, b"/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 1 1] /XStep 1 /YStep 1 /Resources << /XObject << /Shared 5 0 R /Other 6 0 R >> >>", if kind == b"pattern" { paint.as_slice() } else { empty.as_slice() })?;
        }
        pdf.stream(
            11,
            b"",
            if kind == b"glyph" {
                b"1 0 d0 /Shared Do".as_slice()
            } else {
                b"1 0 d0".as_slice()
            },
        )?;
        pdf.object(
            12,
            if kind == b"shading" {
                b"<< /Type /ExtGState /ca 1 >>".as_slice()
            } else {
                b"<< /Type /ExtGState /SMask << /S /Alpha /G 13 0 R >> >>".as_slice()
            },
        )?;
        pdf.stream(13, b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Group << /S /Transparency >> /Resources << /XObject << /Inner 14 0 R >> >>", if matches!(kind, b"mask" | b"shading") { b"/Inner Do".as_slice() } else { empty.as_slice() })?;
        pdf.stream(14, b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /XObject << /Shared 5 0 R >> >>", paint)?;
        let nested_dictionary = if invalid_matrix {
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Matrix [1 0] /Resources << /XObject << /Shared 5 0 R >> >>".as_slice()
        } else if kind == b"nested" {
            pdf.stream(16, image, &bytes)?;
            b"/Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /Only 16 0 R >> >>".as_slice()
        } else {
            b"/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /XObject << /Shared 5 0 R >> >>".as_slice()
        };
        let nested_content = if kind == b"nested" {
            b"q 10 0 0 10 0 0 cm /Only Do Q".as_slice()
        } else {
            empty.as_slice()
        };
        pdf.stream(15, nested_dictionary, nested_content)?;
        pdf.finish(1)
    }

    #[test]
    fn print_preserves_only_images_with_unbounded_implicit_placements() -> Result<()> {
        for kind in [
            b"appearance".as_slice(),
            b"glyph",
            b"pattern",
            b"mask",
            b"shading",
            b"none",
        ] {
            let mut document = EditDocument::from_bytes(image_fixture(kind, false)?)?;
            let pages = document.page_handles()?;
            let plan = plan_print_downsampling(&document, &pages, 72)?;
            assert!(plan.stats.explicit_geometry_complete, "{kind:?}");
            let implicit = kind != b"none";
            assert_eq!(plan.stats.geometry_complete, !implicit, "{kind:?}");
            assert_eq!(
                plan.stats.unproven_placement_images,
                usize::from(implicit),
                "{kind:?}"
            );
            let shared = ObjectHandle::Existing(ObjectId::new(5, 0));
            let safe = ObjectHandle::Existing(ObjectId::new(6, 0));
            assert_eq!(
                plan.resize_targets.contains_key(&shared),
                !implicit,
                "{kind:?}"
            );
            assert!(plan.resize_targets.contains_key(&safe), "{kind:?}");

            let stats = crate::images::optimize_images_with_resize_targets(
                &mut document,
                crate::images::ImageOptimizationOptions::default(),
                crate::FlateLevel::SIZE,
                &plan.resize_targets,
            )?;
            assert_eq!(
                stats.images_resized,
                if implicit { 1 } else { 2 },
                "{kind:?}"
            );
            let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
            let bindings = page_xobject_bindings(&output, output.page_handles()?[0])?.handles;
            for (name, width) in [
                (b"Shared".as_slice(), if implicit { 100 } else { 1 }),
                (b"Safe".as_slice(), 1),
            ] {
                let handle = bindings[name];
                let image = output
                    .current_owned_object(handle)?
                    .ok_or_else(|| crate::Error::Invalid("fixture image missing".into()))?;
                let dictionary = image.as_dictionary().ok_or_else(|| {
                    crate::Error::Invalid("fixture image dictionary missing".into())
                })?;
                assert_eq!(
                    dimension(&output, dictionary, b"Width")?,
                    Some(width),
                    "{kind:?}"
                );
                assert_eq!(
                    dimension(&output, dictionary, b"Height")?,
                    Some(width),
                    "{kind:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn print_resizes_images_bound_only_inside_verified_forms() -> Result<()> {
        let mut document = EditDocument::from_bytes(image_fixture(b"nested", false)?)?;
        let plan = plan_print_downsampling(&document, &document.page_handles()?, 72)?;
        let only = ObjectHandle::Existing(ObjectId::new(16, 0));
        assert_eq!(
            plan.resize_targets.get(&only),
            Some(&ImageResizeTarget::flate(10, 10))
        );
        let stats = crate::images::optimize_images_with_resize_targets(
            &mut document,
            crate::images::ImageOptimizationOptions::default(),
            crate::FlateLevel::SIZE,
            &plan.resize_targets,
        )?;
        assert_eq!(stats.images_resized, 3);
        let output = EditDocument::from_bytes(crate::writer::write_pdf(&document)?)?;
        let page = output.page_handles()?[0];
        let bindings = page_xobject_bindings(&output, page)?.handles;
        let form = bindings[b"Nested".as_slice()];
        let resources = crate::content::form_resources(&output, form)?
            .ok_or_else(|| crate::Error::Invalid("nested resources missing".into()))?;
        let only = crate::content::xobject_handles(&output, &resources)?[b"Only".as_slice()];
        let object = output
            .current_owned_object(only)?
            .ok_or_else(|| crate::Error::Invalid("nested image missing".into()))?;
        let dictionary = object
            .as_dictionary()
            .ok_or_else(|| crate::Error::Invalid("nested image dictionary missing".into()))?;
        assert_eq!(dimension(&output, dictionary, b"Width")?, Some(10));
        assert_eq!(dimension(&output, dictionary, b"Height")?, Some(10));
        Ok(())
    }

    #[test]
    fn malformed_form_matrix_cannot_establish_a_print_bound() -> Result<()> {
        let document = EditDocument::from_bytes(image_fixture(b"none", true)?)?;
        let plan = plan_print_downsampling(&document, &document.page_handles()?, 72)?;
        assert!(!plan.stats.explicit_geometry_complete);
        assert!(plan.resize_targets.is_empty());
        Ok(())
    }

    #[test]
    fn overflow_cannot_reduce_print_target_to_one_pixel() {
        let placement = ImagePlacement {
            width_px: 2000,
            height_px: 3000,
            max_width_points: f64::MAX,
            max_height_points: 72.0,
            uses: 1,
        };
        assert_eq!(placement.target_dimensions(600), (2000, 600));
    }
}

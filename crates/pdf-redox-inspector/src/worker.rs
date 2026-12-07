use crate::tiles::{EDGE, GUTTER, TileKey};
use hayro::hayro_interpret::PaintAddress;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use pdf_redox::{
    Config, HiddenTextFinding, ObjectId, OptimizationReport, SourcePdf, analyze_pdf_hidden_text,
    cos_inspection::CosInspection, inspection::PageInspection, optimize_pdf,
};
use std::{collections::HashMap, fs, io::Write as _, path::PathBuf, sync::Arc};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use yarugc_app::kurbo::Point;
use yarugc_app::peniko::{ImageAlphaType, ImageBrush, ImageData, ImageFormat};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Side {
    #[default]
    Before,
    After,
}

impl Side {
    pub const fn index(self) -> usize {
        match self {
            Self::Before => 0,
            Self::After => 1,
        }
    }
}

#[derive(Debug)]
pub struct DocumentInfo {
    pub bytes: usize,
    pub pages: Vec<yarugc_app::kurbo::Size>,
    pub catalog: ObjectId,
    pub objects: Vec<ObjectId>,
}

impl DocumentInfo {
    fn new(source: &SourcePdf) -> Self {
        let mut objects = source.object_ids();
        objects.sort_unstable();
        Self {
            bytes: source.bytes().len(),
            pages: source
                .syntax()
                .pages()
                .iter()
                .map(|p| {
                    let (w, h) = p.render_dimensions();
                    yarugc_app::kurbo::Size::new(f64::from(w), f64::from(h))
                })
                .collect(),
            catalog: source.catalog_id(),
            objects,
        }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub inspection: Arc<PageInspection>,
    pub tiles: Vec<(TileKey, ImageBrush)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderKey {
    pub page: usize,
    pub tiles: [Vec<TileKey>; 2],
}

#[derive(Debug)]
pub struct PickRequest {
    pub ticket: u64,
    pub side: Side,
    pub tile: TileKey,
    pub point: Point,
    pub previous: Option<usize>,
}

#[derive(Debug)]
pub enum Request {
    Open(Side, PathBuf),
    Optimize(Box<Config>),
    Render(RenderKey),
    Object(Side, ObjectId),
    Pick(PickRequest),
    Hidden,
    Save(PathBuf),
}

#[derive(Debug)]
pub enum Reply {
    Opened(Side, DocumentInfo),
    Optimized(DocumentInfo, Box<OptimizationReport>),
    Rendered(RenderKey, Box<[Option<RenderedPage>; 2]>, Vec<String>),
    Object(Side, ObjectId, Result<CosInspection, String>),
    Picked(u64, Side, usize, Result<Option<usize>, String>),
    Hidden(Result<Vec<HiddenTextFinding>, String>),
    Saved(PathBuf),
    Failed(String),
}

struct Document {
    source: SourcePdf,
    path: Option<PathBuf>,
    inspection: Option<(usize, Arc<PageInspection>)>,
    tiles: HashMap<TileKey, CachedTile>,
    clock: u64,
}

// Fixed grid-aligned groups are independent of viewport history: the same
// tile key always comes from the same scene extent, including during panning.
const GROUP_EDGE: u16 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct RasterRegion {
    first: TileKey,
    cols: u16,
    rows: u16,
}

impl RasterRegion {
    fn containing(key: TileKey, extent: yarugc_app::kurbo::Rect) -> Self {
        let group = i64::from(GROUP_EDGE);
        let first = TileKey {
            x: key.x.div_euclid(group) * group,
            y: key.y.div_euclid(group) * group,
            ..key
        };
        let mut cols = GROUP_EDGE;
        let mut rows = GROUP_EDGE;
        while cols > 1
            && (TileKey {
                x: first.x + i64::from(cols - 1),
                ..first
            })
            .rect()
            .x0 >= extent.x1
        {
            cols -= 1;
        }
        while rows > 1
            && (TileKey {
                y: first.y + i64::from(rows - 1),
                ..first
            })
            .rect()
            .y0 >= extent.y1
        {
            rows -= 1;
        }
        Self { first, cols, rows }
    }

    const fn width(self) -> u16 {
        self.cols * EDGE + 2 * GUTTER
    }
    const fn height(self) -> u16 {
        self.rows * EDGE + 2 * GUTTER
    }

    fn tiles(self) -> impl Iterator<Item = (TileKey, usize, usize)> {
        (0..self.rows).flat_map(move |y| {
            (0..self.cols).map(move |x| {
                (
                    TileKey {
                        x: self.first.x + i64::from(x),
                        y: self.first.y + i64::from(y),
                        ..self.first
                    },
                    usize::from(x) * usize::from(EDGE),
                    usize::from(y) * usize::from(EDGE),
                )
            })
        })
    }
}

struct CachedTile {
    used: u64,
    image: ImageBrush,
    region: RasterRegion,
}

fn render(
    document: &mut Document,
    page_index: usize,
    keys: &[TileKey],
) -> Result<Option<RenderedPage>, String> {
    let Some(page) = document.source.syntax().pages().get(page_index) else {
        return Ok(None);
    };
    if document
        .inspection
        .as_ref()
        .is_none_or(|(index, _)| *index != page_index)
    {
        let inspection = document
            .source
            .inspect_page(page_index)
            .map_err(|e| e.to_string())?;
        document.inspection = Some((page_index, Arc::new(inspection)));
    }
    let inspection = document
        .inspection
        .as_ref()
        .ok_or("Missing inspection")?
        .1
        .clone();
    let mut missing = keys
        .iter()
        .copied()
        .filter(|key| !document.tiles.contains_key(key))
        .map(|key| RasterRegion::containing(key, inspection.extent))
        .collect::<Vec<_>>();
    missing.sort_unstable_by_key(|region| (region.first.level, region.first.y, region.first.x));
    missing.dedup();
    if !missing.is_empty() {
        let cache = hayro::RenderCache::new();
        for region in missing {
            let width = region.width();
            let pixmap = render_region(
                page,
                &cache,
                region.first.page_to_tile(),
                width,
                region.height(),
                None,
            );
            for (key, x, y) in region.tiles() {
                if document.tiles.contains_key(&key) {
                    continue;
                }
                let dimension = EDGE + 2 * GUTTER;
                let stride = usize::from(width) * 4;
                let row_bytes = usize::from(dimension) * 4;
                let start = x * 4;
                let mut bytes = Vec::with_capacity(row_bytes * usize::from(dimension));
                for row in pixmap
                    .data_as_u8_slice()
                    .chunks_exact(stride)
                    .skip(y)
                    .take(usize::from(dimension))
                {
                    bytes.extend_from_slice(&row[start..start + row_bytes]);
                }
                let image = ImageBrush::new(ImageData {
                    data: bytes.into(),
                    format: ImageFormat::Rgba8,
                    alpha_type: ImageAlphaType::AlphaPremultiplied,
                    width: u32::from(dimension),
                    height: u32::from(dimension),
                });
                document.tiles.insert(
                    key,
                    CachedTile {
                        used: document.clock,
                        image,
                        region,
                    },
                );
            }
        }
    }
    let mut tiles = Vec::with_capacity(keys.len());
    for key in keys {
        document.clock = document.clock.wrapping_add(1);
        let cached = document.tiles.get_mut(key).ok_or("Missing rendered tile")?;
        cached.used = document.clock;
        tiles.push((*key, cached.image.clone()));
    }
    // Retain a bounded working set independent of document size and zoom.
    // The returned visible tiles remain alive even if the cache evicts them.
    while document.tiles.len() > 96 {
        let Some(oldest) = document
            .tiles
            .iter()
            .min_by_key(|(_, tile)| tile.used)
            .map(|(key, _)| *key)
        else {
            break;
        };
        document.tiles.remove(&oldest);
    }
    Ok(Some(RenderedPage { inspection, tiles }))
}

fn render_tile<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    cache: &hayro::RenderCache<'a>,
    key: TileKey,
    omit: Option<&PaintAddress>,
) -> Pixmap {
    let dimension = EDGE + 2 * GUTTER;
    render_region(page, cache, key.page_to_tile(), dimension, dimension, omit)
}

fn render_region<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    cache: &hayro::RenderCache<'a>,
    transform: yarugc_app::kurbo::Affine,
    width: u16,
    height: u16,
    omit: Option<&PaintAddress>,
) -> Pixmap {
    let context = prepare_region(page, cache, transform, width, height, omit);
    rasterize_region(&context, width, height, (0, 0))
}

fn prepare_region<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    cache: &hayro::RenderCache<'a>,
    transform: yarugc_app::kurbo::Affine,
    width: u16,
    height: u16,
    omit: Option<&PaintAddress>,
) -> RenderContext {
    let mut context = RenderContext::new(width, height);
    hayro::render_into_filtered(
        page,
        cache,
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &mut context,
        transform * hayro::hayro_interpret::TransformExt::to_kurbo(&page.initial_transform(true)),
        omit,
    );
    context.flush();
    context
}

fn rasterize_region(
    context: &RenderContext,
    width: u16,
    height: u16,
    offset: (i32, i32),
) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height);
    context.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(hayro::vello_cpu::color::palette::css::WHITE),
            offset,
            ..RasterizerSettings::default()
        },
    );
    pixmap
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "finite pixel coordinates are checked against the u16 tile extent before flooring"
)]
fn sample_offset(point: Point, dimension: u16) -> Option<usize> {
    let range = 0.0..f64::from(dimension);
    if !range.contains(&point.x) || !range.contains(&point.y) {
        return None;
    }
    let x = usize::from(point.x.floor() as u16);
    let y = usize::from(point.y.floor() as u16);
    Some(4 * (y * usize::from(dimension) + x))
}

fn pick(document: &Document, request: &PickRequest) -> Result<Option<usize>, String> {
    pick_with(document, request, true)
}

fn pick_with(
    document: &Document,
    request: &PickRequest,
    cutout: bool,
) -> Result<Option<usize>, String> {
    let page = document
        .source
        .syntax()
        .pages()
        .get(request.tile.page)
        .ok_or("Page no longer exists")?;
    let inspection = document
        .inspection
        .as_ref()
        .filter(|(index, _)| *index == request.tile.page)
        .map(|(_, inspection)| inspection)
        .ok_or("Page inspection not available")?;
    if !inspection.extent.contains(request.point) {
        return Ok(None);
    }
    let tile_point = request.tile.page_to_tile() * request.point;
    let Some(offset) = sample_offset(tile_point, EDGE + 2 * GUTTER) else {
        return Ok(None);
    };
    let cache = hayro::RenderCache::new();
    let region = document.tiles.get(&request.tile).map_or_else(
        || RasterRegion::containing(request.tile, inspection.extent),
        |tile| tile.region,
    );
    let stride = usize::from(EDGE + 2 * GUTTER);
    let x = offset / 4 % stride
        + usize::try_from(request.tile.x - region.first.x).map_err(|error| error.to_string())?
            * usize::from(EDGE);
    let y = offset / 4 / stride
        + usize::try_from(request.tile.y - region.first.y).map_err(|error| error.to_string())?
            * usize::from(EDGE);
    let sample = |omit: Option<&PaintAddress>| -> Result<[u8; 4], String> {
        let context = prepare_region(
            page,
            &cache,
            region.first.page_to_tile(),
            region.width(),
            region.height(),
            omit,
        );
        let (width, height, shift, position) = if cutout {
            (
                1,
                1,
                (
                    -i32::try_from(x).map_err(|error| error.to_string())?,
                    -i32::try_from(y).map_err(|error| error.to_string())?,
                ),
                0,
            )
        } else {
            (
                region.width(),
                region.height(),
                (0, 0),
                4 * (y * usize::from(region.width()) + x),
            )
        };
        let raster = rasterize_region(&context, width, height, shift);
        raster.data_as_u8_slice()[position..position + 4]
            .try_into()
            .map_err(|error: std::array::TryFromSliceError| error.to_string())
    };
    let base_pixel = if let Some(tile) = document.tiles.get(&request.tile) {
        <[u8; 4]>::try_from(&tile.image.image.data.data()[offset..offset + 4])
            .map_err(|error| error.to_string())?
    } else {
        sample(None)?
    };
    // Broadphase only: do not discard antialiased edge pixels or transparent
    // image pixels based on outline winding. The renderer is the final arbiter.
    let radius = 2.0 / request.tile.density();
    let candidates: Vec<_> = inspection
        .nodes
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, node)| {
            node.address.is_some()
                && node.kind != pdf_redox::inspection::PaintKind::InvisibleText
                && node
                    .bounds
                    .is_none_or(|bounds| bounds.inflate(radius, radius).contains(request.point))
        })
        .collect();
    let start = request
        .previous
        .and_then(|id| candidates.iter().position(|(index, _)| *index == id))
        .map_or(0, |i| i + 1);
    for &(id, node) in candidates
        .iter()
        .skip(start)
        .chain(candidates.iter().take(start))
    {
        let Some(address) = &node.address else {
            continue;
        };
        if sample(Some(address))? != base_pixel {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn open(path: PathBuf) -> Result<Document, String> {
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let source = SourcePdf::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok(Document {
        source,
        path: Some(path),
        inspection: None,
        tiles: HashMap::new(),
        clock: 0,
    })
}

fn optimize(
    before: Option<&Document>,
    config: &Config,
) -> Result<(Document, OptimizationReport), String> {
    let before = before.ok_or_else(|| "Open an input PDF first".to_owned())?;
    let (bytes, report) = optimize_pdf(before.source.bytes(), config).map_err(|e| e.to_string())?;
    let source = SourcePdf::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok((
        Document {
            source,
            path: None,
            inspection: None,
            tiles: HashMap::new(),
            clock: 0,
        },
        report,
    ))
}

fn save(documents: &[Option<Document>; 2], path: &PathBuf) -> Result<(), String> {
    let after = documents[Side::After.index()]
        .as_ref()
        .ok_or_else(|| "No output PDF".to_owned())?;
    // The source is always immutable. Do not truncate it even via a symlink.
    if let Some(input) = documents[0].as_ref().and_then(|d| d.path.as_ref())
        && (input == path
            || fs::canonicalize(input)
                .ok()
                .zip(fs::canonicalize(path).ok())
                .is_some_and(|(a, b)| a == b))
    {
        return Err("Choose an output path distinct from the original PDF".to_owned());
    }
    // Exclusive create also avoids overwriting an unrelated existing file or
    // an alias of the input (e.g. a hard link).
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.write_all(after.source.bytes())
        .map_err(|e| e.to_string())
}

pub fn run(mut requests: UnboundedReceiver<Request>, replies: &UnboundedSender<Reply>) {
    // All parsed PDFs and interpreter state stay on one worker thread. UI
    // messages contain only owned, thread-safe inspection/rendering results.
    let mut documents: [Option<Document>; 2] = [None, None];
    while let Some(request) = requests.blocking_recv() {
        let reply = match request {
            Request::Open(side, path) => match open(path) {
                Ok(document) => {
                    let info = DocumentInfo::new(&document.source);
                    if side == Side::Before {
                        documents[1] = None;
                    }
                    documents[side.index()] = Some(document);
                    Reply::Opened(side, info)
                }
                Err(error) => Reply::Failed(error),
            },
            Request::Optimize(config) => match optimize(documents[0].as_ref(), &config) {
                Ok((document, report)) => {
                    let info = DocumentInfo::new(&document.source);
                    documents[1] = Some(document);
                    Reply::Optimized(info, Box::new(report))
                }
                Err(error) => Reply::Failed(error),
            },
            Request::Render(key) => {
                let mut pages = [None, None];
                let mut errors = Vec::new();
                for (i, document) in documents.iter_mut().enumerate() {
                    if let Some(document) = document {
                        match render(document, key.page, &key.tiles[i]) {
                            Ok(page) => pages[i] = page,
                            Err(error) => errors.push(format!(
                                "{}: {error}",
                                if i == 0 { "Before" } else { "After" }
                            )),
                        }
                    }
                }
                Reply::Rendered(key, Box::new(pages), errors)
            }
            Request::Object(side, id) => {
                let result = documents[side.index()]
                    .as_ref()
                    .ok_or_else(|| "Document not loaded".to_owned())
                    .and_then(|doc| doc.source.inspect_object(id).map_err(|e| e.to_string()));
                Reply::Object(side, id, result)
            }
            Request::Pick(request) => {
                let result = documents[request.side.index()]
                    .as_ref()
                    .ok_or_else(|| "Document not loaded".to_owned())
                    .and_then(|document| pick(document, &request));
                Reply::Picked(request.ticket, request.side, request.tile.page, result)
            }
            Request::Hidden => {
                let result = documents[0]
                    .as_ref()
                    .ok_or_else(|| "Open the original PDF first".to_owned())
                    .and_then(|doc| {
                        analyze_pdf_hidden_text(doc.source.bytes())
                            .map_err(|error| error.to_string())
                    });
                Reply::Hidden(result)
            }
            Request::Save(path) => match save(&documents, &path) {
                Ok(()) => Reply::Saved(path),
                Err(error) => Reply::Failed(error),
            },
        };
        if replies.send(reply).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_redox::inspection::PaintKind;
    use std::io::Write;

    fn fixture() -> std::io::Result<Vec<u8>> {
        fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
            let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream");
            out
        }
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /XObject << /Im 5 0 R >> >> >>".to_vec(),
            stream("", b"0 0 1 rg 0 0 100 100 re f q 100 0 0 100 0 0 cm /Im Do Q 0 1 0 rg 0 0 40 40 re f"),
            stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 6 0 R", &[255,0,0,255,0,0]),
            stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", &[0,255]),
        ];
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj", i + 1)?;
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        write!(pdf, "xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1)?;
        for offset in &offsets {
            writeln!(pdf, "{offset:010} 00000 n ")?;
        }
        write!(
            pdf,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )?;
        Ok(pdf)
    }

    #[test]
    fn visible_pick_respects_image_alpha_and_occlusion() -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(fixture()?)?;
        let mut document = Document {
            source,
            path: None,
            inspection: None,
            tiles: HashMap::new(),
            clock: 0,
        };
        let tile = TileKey::at(0, 1.0, Point::new(25.0, 25.0));
        let rendered = render(&mut document, 0, &[tile])?.ok_or("missing rendered page")?;
        let nodes = &rendered.inspection.nodes;
        let pick_at = |point| {
            pick(
                &document,
                &PickRequest {
                    ticket: 1,
                    side: Side::Before,
                    tile,
                    point,
                    previous: None,
                },
            )?
            .ok_or_else(|| "no contributing paint".to_owned())
        };
        let transparent = pick_at(Point::new(25.0, 25.0))?;
        let opaque = pick_at(Point::new(75.0, 25.0))?;
        let covered = pick_at(Point::new(25.0, 75.0))?;
        assert_eq!(nodes[transparent].kind, PaintKind::Vector);
        assert_eq!(nodes[opaque].kind, PaintKind::Image);
        assert_eq!(nodes[covered].kind, PaintKind::Vector);
        assert!(covered > opaque && opaque > transparent);
        Ok(())
    }
}

/// Reproducible, renderer-only interactive workload. Arguments are PDF paths,
/// optionally followed by a colon and one-based page number.
pub fn benchmark(arguments: impl Iterator<Item = std::ffi::OsString>) -> Result<(), String> {
    use std::time::Instant;
    use yarugc_app::kurbo::Rect;
    for argument in arguments {
        let argument = argument.to_string_lossy();
        let (path, number) = argument
            .rsplit_once(':')
            .and_then(|(path, index)| index.parse::<usize>().ok().map(|n| (path, n)))
            .unwrap_or((&argument, 1));
        let index = number.checked_sub(1).ok_or("Pages are one-based")?;
        let start = Instant::now();
        let mut document = open(PathBuf::from(path))?;
        let info = DocumentInfo::new(&document.source);
        let open_ms = start.elapsed().as_secs_f64() * 1000.0;
        let extent =
            Rect::from_origin_size((0.0, 0.0), *info.pages.get(index).ok_or("Invalid page")?);
        let start = Instant::now();
        let inspection = Arc::new(
            document
                .source
                .inspect_page(index)
                .map_err(|error| error.to_string())?,
        );
        let inspect_ms = start.elapsed().as_secs_f64() * 1000.0;
        document.inspection = Some((index, inspection.clone()));
        let density = 1.0;
        let viewport = Rect::from_center_size(extent.center(), (1536.0, 1024.0));
        let mut samples = Vec::new();
        for scale in [density, 4.0, 16.0] {
            let viewport = Rect::from_center_size(extent.center(), viewport.size() / scale);
            let keys = crate::tiles::visible(index, scale, viewport, extent);
            if keys.is_empty() {
                continue;
            }
            let mut reference_ms = Vec::new();
            let mut batch_ms = Vec::new();
            let mut warm_ms = Vec::new();
            let mut differences = 0usize;
            let mut compared = 0usize;
            for _ in 0..3 {
                let start = Instant::now();
                let reference = {
                    let page = &document.source.syntax().pages()[index];
                    let cache = hayro::RenderCache::new();
                    keys.iter()
                        .map(|&key| render_tile(page, &cache, key, None))
                        .collect::<Vec<_>>()
                };
                reference_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                document.tiles.clear();
                let start = Instant::now();
                let actual = render(&mut document, index, &keys)?.ok_or("No page")?;
                batch_ms.push(start.elapsed().as_secs_f64() * 1000.0);
                // Compare tile interiors byte for byte, excluding unused gutters.
                let side = usize::from(EDGE + 2 * GUTTER);
                let gutter = usize::from(GUTTER);
                let edge = usize::from(EDGE);
                for (expected, (_, actual)) in reference.iter().zip(&actual.tiles) {
                    let expected = expected.data_as_u8_slice();
                    let actual = actual.image.data.data();
                    for y in gutter..gutter + edge {
                        let start = (y * side + gutter) * 4;
                        let end = start + edge * 4;
                        for (a, b) in expected[start..end]
                            .chunks_exact(4)
                            .zip(actual[start..end].chunks_exact(4))
                        {
                            differences += usize::from(a != b);
                            compared += 1;
                        }
                    }
                }
                let start = Instant::now();
                std::hint::black_box(render(&mut document, index, &keys)?);
                warm_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            let pan = viewport + yarugc_app::kurbo::Vec2::new(512.0 / scale, 0.0);
            let pan_keys = crate::tiles::visible(index, scale, pan, extent);
            let start = Instant::now();
            std::hint::black_box(render(&mut document, index, &pan_keys)?);
            let pan_ms = start.elapsed().as_secs_f64() * 1000.0;
            let mut pick_ms = Vec::new();
            let mut full_pick_ms = Vec::new();
            for point in [
                extent.center(),
                extent.center() + yarugc_app::kurbo::Vec2::new(15.0, 10.0),
                extent.center() + yarugc_app::kurbo::Vec2::new(-15.0, -10.0),
            ] {
                let tile = TileKey::at(index, scale, point);
                let start = Instant::now();
                let request = PickRequest {
                    ticket: 0,
                    side: Side::Before,
                    tile,
                    point,
                    previous: None,
                };
                let result = pick(&document, &request)?;
                pick_ms.push((start.elapsed().as_secs_f64() * 1000.0, result));
                let start = Instant::now();
                let full = pick_with(&document, &request, false)?;
                full_pick_ms.push((start.elapsed().as_secs_f64() * 1000.0, full));
                if result != full {
                    return Err(format!(
                        "Pick cutout mismatch at {point:?}: {result:?} != {full:?}"
                    ));
                }
            }
            samples.push(serde_json::json!({"density":scale,"tiles":keys.len(),"standalone_ms":reference_ms,"group_ms":batch_ms,"cached_ms":warm_ms,"pan_ms":pan_ms,"pick_ms":pick_ms,"full_pick_ms":full_pick_ms,"different_pixels":differences,"compared_pixels":compared}));
        }
        println!(
            "{}",
            serde_json::json!({"path":path,"page":number,"bytes":info.bytes,"objects":info.objects.len(),"paints":inspection.nodes.len(),"open_ms":open_ms,"inspection_ms":inspect_ms,"samples":samples})
        );
    }
    Ok(())
}

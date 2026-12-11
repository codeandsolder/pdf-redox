use crate::{
    backlinks::{Backlinks, ReferenceIndex},
    content_view::ByteSearch,
    report_view::ReportView,
    session_io,
    source_paints::IndexedPage,
    tiles::{EDGE, GUTTER, TileKey},
};
use hayro::hayro_interpret::PaintAddress;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use pdf_redox::{
    Config, HiddenTextFinding, ObjectId, OptimizationReport, SourcePdf, analyze_pdf_hidden_text,
    cos_inspection::CosInspection,
    inspection::{InspectionContent, InstructionIndex},
    optimize_pdf,
};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use yarugc_app::kurbo::{Point, Rect};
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
    pub path: Option<PathBuf>,
    pub bytes: usize,
    pub pages: Vec<yarugc_app::kurbo::Size>,
    pub catalog: ObjectId,
    pub objects: Vec<ObjectId>,
}

impl DocumentInfo {
    fn new(document: &Document) -> Self {
        let source = &document.source;
        let mut objects = source.object_ids();
        objects.sort_unstable();
        Self {
            path: document.path.clone(),
            bytes: source.bytes().len(),
            pages: source
                .syntax()
                .pages()
                .iter()
                .map(|p| page_extent(p).size())
                .collect(),
            catalog: source.catalog_id(),
            objects,
        }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub inspection: Arc<IndexedPage>,
    pub sampling_extent: Rect,
    pub tiles: Vec<(TileKey, ImageBrush)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderKey {
    pub page: usize,
    pub difference: bool,
    pub tiles: [Vec<TileKey>; 2],
}

/// A supersedable interaction shared by the UI and worker. Cancellation
/// only invalidates this operation; it never interrupts document mutation.
#[derive(Debug, Clone, Default)]
pub struct InteractionTicket(Arc<AtomicBool>);

impl InteractionTicket {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn supersede(&mut self) {
        self.cancel();
        *self = Self::default();
    }

    pub fn is_current(&self) -> bool {
        !self.0.load(Ordering::Relaxed)
    }

    /// Skip obsolete work, and suppress its result if it was superseded
    /// while executing. A cooperative scan can return None to stop early.
    fn run<T>(&self, work: impl FnOnce() -> Option<T>) -> Option<T> {
        if !self.is_current() {
            return None;
        }
        let result = work()?;
        self.is_current().then_some(result)
    }
}

#[derive(Debug)]
pub struct PickRequest {
    pub ticket: InteractionTicket,
    pub side: Side,
    pub tile: TileKey,
    pub sampling_extent: Rect,
    pub point: Point,
    pub previous: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchTarget {
    Source,
    Payload,
}

#[derive(Debug)]
pub enum Request {
    Open(Side, PathBuf),
    Optimize(Box<Config>),
    Render(RenderKey, InteractionTicket),
    Object(InteractionTicket, Side, ObjectId),
    Backlinks(InteractionTicket, Side, ObjectId),
    Payload(InteractionTicket, Side, ObjectId, StreamEncoding),
    IndexContent(InteractionTicket, InspectionContent),
    Search(InteractionTicket, SearchTarget, ByteSearch),
    Pick(PickRequest),
    Hidden,
    Save(PathBuf),
    LoadSettings(PathBuf, u64),
    SaveSettings(PathBuf, Box<Config>),
    SaveReport(PathBuf, Arc<[String]>),
    SavePayload(PathBuf, Arc<[u8]>),
}

#[derive(Debug)]
pub enum Reply {
    Opened(Side, DocumentInfo),
    Optimized(DocumentInfo, Box<Config>, Result<Box<ReportView>, String>),
    Rendered(RenderKey, Box<RenderResult>),
    RenderCancelled(RenderKey),
    Object(
        InteractionTicket,
        Side,
        ObjectId,
        Result<CosInspection, String>,
    ),
    Backlinks(InteractionTicket, Side, ObjectId, Result<Backlinks, String>),
    Payload(
        InteractionTicket,
        Side,
        ObjectId,
        StreamEncoding,
        Result<Arc<[u8]>, String>,
    ),
    ContentIndexed(InteractionTicket, Arc<[u8]>, Arc<InstructionIndex>),
    SearchCompleted(
        InteractionTicket,
        SearchTarget,
        ByteSearch,
        Result<Option<std::ops::Range<usize>>, &'static str>,
    ),
    Picked(
        InteractionTicket,
        Side,
        usize,
        Result<Option<usize>, String>,
    ),
    Hidden(Result<Vec<HiddenTextFinding>, String>),
    Saved(PathBuf),
    SettingsLoaded(PathBuf, u64, Box<Config>),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct RenderErrors {
    pub pages: [Option<String>; 2],
    pub comparison: Option<String>,
}

impl RenderErrors {
    pub fn is_empty(&self) -> bool {
        self.pages.iter().all(Option::is_none) && self.comparison.is_none()
    }
}

#[derive(Debug)]
pub struct RenderResult {
    pub pages: [Option<RenderedPage>; 2],
    pub difference: Option<difference::RenderedDifference>,
    pub errors: RenderErrors,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEncoding {
    Encoded,
    Decoded,
}

impl StreamEncoding {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Encoded => "Encoded (decrypted)",
            Self::Decoded => "Decoded",
        }
    }
}

struct Document {
    source: SourcePdf,
    path: Option<PathBuf>,
    inspections: VecDeque<(usize, Arc<IndexedPage>)>,
    references: Option<ReferenceIndex>,
    tiles: HashMap<TileKey, CachedTile>,
    clock: u64,
}

/// Keep the current and recently visited page trees, independently of tiles.
const INSPECTION_CACHE_PAGES: usize = 4;

impl Document {
    fn new(source: SourcePdf, path: Option<PathBuf>) -> Self {
        Self {
            source,
            path,
            inspections: VecDeque::new(),
            references: None,
            tiles: HashMap::new(),
            clock: 0,
        }
    }

    fn backlinks(&mut self, target: ObjectId, ticket: &InteractionTicket) -> Option<Backlinks> {
        self.references
            .get_or_insert_with(|| ReferenceIndex::new(&self.source))
            .find(&self.source, target, || ticket.is_current())
    }

    fn trim_tiles(&mut self) {
        const CACHE_TILES: usize = 96;
        let excess = self.tiles.len().saturating_sub(CACHE_TILES);
        if excess != 0 {
            let mut ages = self
                .tiles
                .iter()
                .map(|(&key, tile)| (key, tile.used))
                .collect::<Vec<_>>();
            ages.select_nth_unstable_by_key(excess - 1, |(key, age)| {
                (*age, key.page, key.level, key.y, key.x)
            });
            for (key, _) in &ages[..excess] {
                self.tiles.remove(key);
            }
        }
    }

    fn payload(&self, id: ObjectId, encoding: StreamEncoding) -> Result<Arc<[u8]>, String> {
        let bytes = match encoding {
            StreamEncoding::Encoded => self.source.stream_data(id),
            StreamEncoding::Decoded => self.source.decoded_stream_data(id),
        }
        .map_err(|error| error.to_string())?;
        Ok(Arc::from(bytes.as_ref()))
    }

    fn inspect(&mut self, index: usize) -> Result<Arc<IndexedPage>, String> {
        let cached = self
            .inspections
            .iter()
            .position(|(page, _)| *page == index)
            .and_then(|position| self.inspections.remove(position));
        let inspection = if let Some((_, inspection)) = cached {
            inspection
        } else {
            Arc::new(IndexedPage::new(
                self.source
                    .inspect_page(index)
                    .map_err(|error| error.to_string())?,
            ))
        };
        self.inspections.push_back((index, inspection.clone()));
        if self.inspections.len() > INSPECTION_CACHE_PAGES {
            self.inspections.pop_front();
        }
        Ok(inspection)
    }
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

fn page_extent(page: &hayro::hayro_syntax::page::Page<'_>) -> Rect {
    let (width, height) = page.render_dimensions();
    Rect::new(0.0, 0.0, f64::from(width), f64::from(height))
}

fn render(
    document: &mut Document,
    page_index: usize,
    keys: &[TileKey],
    sampling_extent: Option<Rect>,
    mut current: impl FnMut() -> bool,
) -> Result<Option<RenderedPage>, String> {
    if !current() || page_index >= document.source.syntax().pages().len() {
        return Ok(None);
    }
    let inspection = document.inspect(page_index)?;
    let page = &document.source.syntax().pages()[page_index];
    let sampling_extent = sampling_extent.unwrap_or(inspection.extent);
    if !fill_tiles(
        page,
        sampling_extent,
        keys,
        &mut document.tiles,
        document.clock,
        &mut current,
    ) || !current()
    {
        document.trim_tiles();
        return Ok(None);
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
    document.trim_tiles();
    Ok(Some(RenderedPage {
        inspection,
        sampling_extent,
        tiles,
    }))
}

fn tile_image(bytes: Vec<u8>) -> ImageBrush {
    let dimension = u32::from(EDGE + 2 * GUTTER);
    ImageBrush::new(ImageData {
        data: bytes.into(),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: dimension,
        height: dimension,
    })
}

fn fill_tiles<'a>(
    page: &'a hayro::hayro_syntax::page::Page<'a>,
    extent: yarugc_app::kurbo::Rect,
    keys: &[TileKey],
    tiles: &mut HashMap<TileKey, CachedTile>,
    clock: u64,
    mut current: impl FnMut() -> bool,
) -> bool {
    let mut missing = keys
        .iter()
        .copied()
        .filter_map(|key| {
            let region = RasterRegion::containing(key, extent);
            (!tiles
                .get(&key)
                .is_some_and(|cached| cached.region == region))
            .then_some(region)
        })
        .collect::<Vec<_>>();
    missing.sort_unstable_by_key(|region| (region.first.level, region.first.y, region.first.x));
    missing.dedup();
    if !missing.is_empty() {
        let cache = hayro::RenderCache::new();
        for region in missing {
            if !current() {
                return false;
            }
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
                if tiles
                    .get(&key)
                    .is_some_and(|cached| cached.region == region)
                {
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
                let image = tile_image(bytes);
                tiles.insert(
                    key,
                    CachedTile {
                        used: clock,
                        image,
                        region,
                    },
                );
            }
        }
    }
    true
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
    reason = "finite pixel coordinates are checked against the u16 tile extent before flooring"
)]
#[expect(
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

struct PixelProbe {
    region: RasterRegion,
    x: i32,
    y: i32,
    offset: usize,
}

impl PixelProbe {
    fn new(region: RasterRegion, tile: TileKey, offset: usize) -> Result<Self, String> {
        let stride = usize::from(EDGE + 2 * GUTTER);
        let x = offset / 4 % stride
            + usize::try_from(tile.x - region.first.x).map_err(|error| error.to_string())?
                * usize::from(EDGE);
        let y = offset / 4 / stride
            + usize::try_from(tile.y - region.first.y).map_err(|error| error.to_string())?
                * usize::from(EDGE);
        Ok(Self {
            region,
            x: i32::try_from(x).map_err(|error| error.to_string())?,
            y: i32::try_from(y).map_err(|error| error.to_string())?,
            offset: 4 * (y * usize::from(region.width()) + x),
        })
    }

    fn sample<'a>(
        &self,
        page: &'a hayro::hayro_syntax::page::Page<'a>,
        cache: &hayro::RenderCache<'a>,
        omit: Option<&PaintAddress>,
        cutout: bool,
    ) -> Result<[u8; 4], String> {
        let region = self.region;
        let context = prepare_region(
            page,
            cache,
            region.first.page_to_tile(),
            region.width(),
            region.height(),
            omit,
        );
        let (width, height, shift, position) = if cutout {
            (1, 1, (-self.x, -self.y), 0)
        } else {
            (region.width(), region.height(), (0, 0), self.offset)
        };
        let raster = rasterize_region(&context, width, height, shift);
        raster.data_as_u8_slice()[position..position + 4]
            .try_into()
            .map_err(|error: std::array::TryFromSliceError| error.to_string())
    }
}

fn pick(document: &mut Document, request: &PickRequest) -> Result<Option<usize>, String> {
    pick_with(document, request, true)
}

fn pick_with(
    document: &mut Document,
    request: &PickRequest,
    cutout: bool,
) -> Result<Option<usize>, String> {
    if !request.ticket.is_current() {
        return Ok(None);
    }
    let inspection = document.inspect(request.tile.page)?;
    let page = &document.source.syntax().pages()[request.tile.page];
    if !inspection.extent.contains(request.point) {
        return Ok(None);
    }
    let tile_point = request.tile.page_to_tile() * request.point;
    let Some(offset) = sample_offset(tile_point, EDGE + 2 * GUTTER) else {
        return Ok(None);
    };
    if !request.ticket.is_current() {
        return Ok(None);
    }
    let cache = hayro::RenderCache::new();
    // A render queued after the displayed frame can replace the cache entry
    // with an edge group of a different extent. Pick the sampling layout
    // attached to the frame, never whichever layout happens to be cached.
    let region = RasterRegion::containing(request.tile, request.sampling_extent);
    let cached = document
        .tiles
        .get(&request.tile)
        .filter(|tile| tile.region == region);
    let probe = PixelProbe::new(region, request.tile, offset)?;
    let sample = |omit: Option<&PaintAddress>| probe.sample(page, &cache, omit, cutout);
    let base_pixel = if let Some(tile) = cached {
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
        if !request.ticket.is_current() {
            return Ok(None);
        }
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
    Ok(Document::new(source, Some(path)))
}

fn optimize(
    before: Option<&Document>,
    config: &Config,
) -> Result<(Document, OptimizationReport), String> {
    let before = before.ok_or_else(|| "Open an input PDF first".to_owned())?;
    let (bytes, report) = optimize_pdf(before.source.bytes(), config).map_err(|e| e.to_string())?;
    let source = SourcePdf::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok((Document::new(source, None), report))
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
    session_io::write_new(path, |writer| writer.write_all(after.source.bytes()))
        .map_err(|error| error.to_string())
}

fn common_sampling_extent(documents: &[Option<Document>; 2], page: usize) -> Option<Rect> {
    let extents = documents.each_ref().map(|document| {
        document
            .as_ref()?
            .source
            .syntax()
            .pages()
            .get(page)
            .map(page_extent)
    });
    let [Some(before), Some(after)] = extents else {
        return None;
    };
    (before.is_finite()
        && after.is_finite()
        && before.width() > 0.0
        && before.height() > 0.0
        && after.width() > 0.0
        && after.height() > 0.0)
        .then(|| before.union(after))
}

fn render_documents(
    documents: &mut [Option<Document>; 2],
    comparison_cache: &mut difference::DifferenceCache,
    key: &RenderKey,
    ticket: &InteractionTicket,
) -> Option<RenderResult> {
    // Use identical group dimensions for both pages, including partial edge
    // groups on unequal page sizes. The cached region must match that layout.
    let extent = if key.difference {
        common_sampling_extent(documents, key.page)
    } else {
        None
    };
    let mut pages = [None, None];
    let mut errors = RenderErrors::default();
    for (i, document) in documents.iter_mut().enumerate() {
        if !ticket.is_current() {
            return None;
        }
        if let Some(document) = document {
            match render(document, key.page, &key.tiles[i], extent, || {
                ticket.is_current()
            }) {
                Ok(page) => pages[i] = page,
                Err(error) => errors.pages[i] = Some(error),
            }
        }
    }
    if !ticket.is_current() {
        return None;
    }
    let difference = if key.difference
        && let [Some(before), Some(after)] = &pages
    {
        match comparison_cache.build(before, after, || ticket.is_current()) {
            Ok(difference) => difference,
            Err(error) => {
                errors.comparison = Some(error);
                None
            }
        }
    } else {
        None
    };
    ticket.is_current().then_some(RenderResult {
        pages,
        difference,
        errors,
    })
}

#[derive(Default)]
struct Worker {
    documents: [Option<Document>; 2],
    comparison_cache: difference::DifferenceCache,
}

impl Worker {
    fn open_document(&mut self, side: Side, path: PathBuf) -> Reply {
        match open(path) {
            Ok(document) => {
                let info = DocumentInfo::new(&document);
                if side == Side::Before {
                    self.documents[1] = None;
                }
                self.documents[side.index()] = Some(document);
                self.comparison_cache.clear();
                Reply::Opened(side, info)
            }
            Err(error) => Reply::Failed(error),
        }
    }

    fn optimize_document(&mut self, config: Box<Config>) -> Reply {
        match optimize(self.documents[0].as_ref(), &config) {
            Ok((document, report)) => {
                let info = DocumentInfo::new(&document);
                self.documents[1] = Some(document);
                self.comparison_cache.clear();
                Reply::Optimized(
                    info,
                    config,
                    ReportView::new(&report)
                        .map(Box::new)
                        .map_err(|error| error.to_string()),
                )
            }
            Err(error) => Reply::Failed(error),
        }
    }

    fn original_source(&self) -> Option<&SourcePdf> {
        self.documents[Side::Before.index()]
            .as_ref()
            .map(|doc| &doc.source)
    }

    fn dispatch(&mut self, request: Request) -> Option<Reply> {
        Some(match request {
            Request::Open(side, path) => self.open_document(side, path),
            Request::Optimize(config) => self.optimize_document(config),
            Request::Render(key, ticket) => {
                let result = render_documents(
                    &mut self.documents,
                    &mut self.comparison_cache,
                    &key,
                    &ticket,
                );
                match result {
                    Some(result) => Reply::Rendered(key, Box::new(result)),
                    None => Reply::RenderCancelled(key),
                }
            }
            Request::Object(ticket, side, id) => {
                let result = ticket.run(|| {
                    Some(
                        self.documents[side.index()]
                            .as_ref()
                            .ok_or_else(|| "Document not loaded".to_owned())
                            .and_then(|doc| {
                                doc.source.inspect_object(id).map_err(|e| e.to_string())
                            }),
                    )
                })?;
                Reply::Object(ticket, side, id, result)
            }
            Request::Backlinks(ticket, side, id) => {
                let result = ticket.run(|| {
                    self.documents[side.index()].as_mut().map_or_else(
                        || Some(Err("Document not loaded".to_owned())),
                        |document| document.backlinks(id, &ticket).map(Ok),
                    )
                })?;
                Reply::Backlinks(ticket, side, id, result)
            }
            Request::Payload(ticket, side, id, encoding) => {
                let result = ticket.run(|| {
                    Some(
                        self.documents[side.index()]
                            .as_ref()
                            .ok_or_else(|| "Document not loaded".to_owned())
                            .and_then(|document| document.payload(id, encoding)),
                    )
                })?;
                Reply::Payload(ticket, side, id, encoding, result)
            }
            Request::IndexContent(ticket, content) => {
                let index = ticket.run(|| content.instruction_index(|| ticket.is_current()))?;
                Reply::ContentIndexed(ticket, content.bytes().clone(), index)
            }
            Request::Search(ticket, target, search) => {
                let result = ticket.run(|| search.execute(|| ticket.is_current()))?;
                Reply::SearchCompleted(ticket, target, search, result)
            }
            Request::Pick(request) => {
                let result = request.ticket.run(|| {
                    Some(
                        self.documents[request.side.index()]
                            .as_mut()
                            .ok_or_else(|| "Document not loaded".to_owned())
                            .and_then(|document| pick(document, &request)),
                    )
                })?;
                Reply::Picked(request.ticket, request.side, request.tile.page, result)
            }
            Request::Hidden => {
                let result = self
                    .original_source()
                    .ok_or_else(|| "Open the original PDF first".to_owned())
                    .and_then(|source| {
                        analyze_pdf_hidden_text(source.bytes()).map_err(|error| error.to_string())
                    });
                Reply::Hidden(result)
            }
            Request::Save(path) => match save(&self.documents, &path) {
                Ok(()) => Reply::Saved(path),
                Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
            },
            Request::LoadSettings(path, revision) => {
                match session_io::load_settings(&path, self.original_source()) {
                    Ok(config) => Reply::SettingsLoaded(path, revision, Box::new(config)),
                    Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
                }
            }
            Request::SaveSettings(path, config) => {
                match session_io::save_settings(&path, *config, self.original_source()) {
                    Ok(()) => Reply::Saved(path),
                    Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
                }
            }
            Request::SaveReport(path, lines) => match session_io::save_report(&path, &lines) {
                Ok(()) => Reply::Saved(path),
                Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
            },
            Request::SavePayload(path, bytes) => {
                match session_io::write_new(&path, |writer| writer.write_all(&bytes)) {
                    Ok(()) => Reply::Saved(path),
                    Err(error) => Reply::Failed(format!("{}: {error}", path.display())),
                }
            }
        })
    }
}

pub fn run(mut requests: UnboundedReceiver<Request>, replies: &UnboundedSender<Reply>) {
    // All parsed PDFs and interpreter state stay on one worker thread. UI
    // messages contain only owned, thread-safe inspection/rendering results.
    let mut worker = Worker::default();
    while let Some(request) = requests.blocking_recv() {
        if let Some(reply) = worker.dispatch(request)
            && replies.send(reply).is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use pdf_redox::inspection::PaintKind;
    use std::io::Write;

    fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
        let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\nendstream");
        out
    }

    fn pdf(objects: &[Vec<u8>]) -> std::io::Result<Vec<u8>> {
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

    pub fn fixture() -> std::io::Result<Vec<u8>> {
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /XObject << /Im 5 0 R >> >> >>".to_vec(),
            stream("", b"0 0 1 rg 0 0 100 100 re f q 100 0 0 100 0 0 cm /Im Do Q 0 1 0 rg 0 0 40 40 re f"),
            stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 6 0 R", &[255,0,0,255,0,0]),
            stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8", &[0,255]),
        ];
        pdf(&objects)
    }

    pub fn repeated_form_fixture() -> std::io::Result<Vec<u8>> {
        pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /XObject << /Outer 5 0 R >> >> >>".to_vec(),
            stream("", b"q 1 0 0 1 10 10 cm /Outer Do Q q 1 0 0 1 60 60 cm /Outer Do Q"),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 30 30] /Resources << /XObject << /Inner 6 0 R >> >>", b"q /Inner Do Q q 1 0 0 1 15 15 cm /Inner Do Q"),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 10 10]", b"1 0 0 rg 0 0 10 10 re f"),
        ])
    }

    pub fn hidden_inline_fixture() -> std::io::Result<Vec<u8>> {
        pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /Font << /F 5 0 R >> >> >>".to_vec(),
            stream("", b"q BI /W 1 /H 1 /CS /G /BPC 8 ID x EI Q BT /F 10 Tf 10 50 Td 3 Tr (hidden) Tj ET"),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ])
    }

    #[test]
    fn cancelled_raster_keeps_completed_groups_for_the_next_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut document = comparison_document(2048, 100, b"0 0 0 rg 10 10 20 20 re f")?;
        let first = TileKey::at(0, 1.0, Point::new(10.0, 10.0));
        let second = TileKey::at(0, 1.0, Point::new(1030.0, 10.0));
        let mut checks = 0;
        let cancelled = render(&mut document, 0, &[first, second], None, || {
            checks += 1;
            checks <= 2
        })?;
        assert!(cancelled.is_none());
        let first_image = document
            .tiles
            .get(&first)
            .ok_or("completed group lost")?
            .image
            .image
            .data
            .id();
        assert!(!document.tiles.contains_key(&second));
        let resumed = render(&mut document, 0, &[first, second], None, || true)?
            .ok_or("resumed render missing")?;
        assert_eq!(resumed.tiles.len(), 2);
        assert_eq!(resumed.tiles[0].1.image.data.id(), first_image);
        let mut fresh = comparison_document(2048, 100, b"0 0 0 rg 10 10 20 20 re f")?;
        let reference = render(&mut fresh, 0, &[first, second], None, || true)?
            .ok_or("reference render missing")?;
        for ((key, image), (expected_key, expected_image)) in
            resumed.tiles.iter().zip(&reference.tiles)
        {
            assert_eq!(key, expected_key);
            assert_eq!(image.image.data.data(), expected_image.image.data.data());
        }
        let ticket = InteractionTicket::default();
        ticket.cancel();
        let key = RenderKey {
            page: 0,
            difference: false,
            tiles: [vec![first], Vec::new()],
        };
        let mut worker = Worker::default();
        assert!(
            matches!(worker.dispatch(Request::Render(key.clone(), ticket)), Some(Reply::RenderCancelled(actual)) if actual == key)
        );
        Ok(())
    }

    #[test]
    fn object_payload_exposes_encoded_and_decoded_bytes_and_reports_non_streams()
    -> Result<(), Box<dyn std::error::Error>> {
        let document = Document::new(
            SourcePdf::from_bytes(pdf(&[
                b"<< /Type /Catalog /Pages 2 0 R /Custom 4 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_vec(),
                stream("/Filter /ASCIIHexDecode", b"410042ff>"),
            ])?)?,
            None,
        );
        let id = ObjectId::new(4, 0);
        assert_eq!(
            document.payload(id, StreamEncoding::Encoded)?.as_ref(),
            b"410042ff>"
        );
        assert_eq!(
            document.payload(id, StreamEncoding::Decoded)?.as_ref(),
            b"A\x00B\xff"
        );
        assert!(
            document
                .payload(ObjectId::new(1, 0), StreamEncoding::Encoded)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reverse_references_follow_cos_edges_not_stream_bytes_and_resume_after_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R /Custom [<< /A 1 0 R /B 4 0 R >> 4 0 R] >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>".to_vec(),
            stream("/Custom 5 0 R", b"6 0 R"),
            b"<< /Link 4 0 R >>".to_vec(),
            b"null".to_vec(),
        ])?)?;
        let mut index = ReferenceIndex::new(&source);
        let mut calls = 0;
        assert!(
            index
                .find(&source, ObjectId::new(4, 0), || {
                    calls += 1;
                    calls <= 2
                })
                .is_none()
        );
        let target = index
            .find(&source, ObjectId::new(4, 0), || true)
            .ok_or("cancelled unexpectedly")?;
        assert_eq!(
            target.owners,
            [
                ObjectId::new(1, 0),
                ObjectId::new(3, 0),
                ObjectId::new(5, 0)
            ]
        );
        assert_eq!(target.scanned, 6);
        assert_eq!(target.unreadable, 0);
        let self_reference = index
            .find(&source, ObjectId::new(1, 0), || true)
            .ok_or("cancelled unexpectedly")?;
        assert_eq!(self_reference.owners, [ObjectId::new(1, 0)]);
        let stream_dictionary = index
            .find(&source, ObjectId::new(5, 0), || true)
            .ok_or("cancelled unexpectedly")?;
        assert_eq!(stream_dictionary.owners, [ObjectId::new(4, 0)]);
        let decoy = index
            .find(&source, ObjectId::new(6, 0), || true)
            .ok_or("cancelled unexpectedly")?;
        assert_eq!(decoy.owners, [] as [ObjectId; 0]);
        Ok(())
    }

    fn comparison_document(
        width: u16,
        height: u16,
        content: &[u8],
    ) -> Result<Document, Box<dyn std::error::Error>> {
        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents 4 0 R >>"
            )
            .into_bytes(),
            stream("", content),
        ];
        Ok(Document::new(SourcePdf::from_bytes(pdf(&objects)?)?, None))
    }

    fn multi_page_document(count: usize) -> Result<Document, Box<dyn std::error::Error>> {
        let kids = (0..count)
            .map(|index| format!("{} 0 R", 3 + index * 2))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>").into_bytes(),
        ];
        for index in 0..count {
            let contents = 4 + index * 2;
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents {contents} 0 R >>").into_bytes());
            let commands = format!("0 0 0 rg {} 10 5 5 re f", 10 + index * 10);
            objects.push(stream("", commands.as_bytes()));
        }
        Ok(Document::new(SourcePdf::from_bytes(pdf(&objects)?)?, None))
    }

    pub fn rendered_fixture() -> Result<RenderedPage, Box<dyn std::error::Error>> {
        let mut document = Document::new(SourcePdf::from_bytes(fixture()?)?, None);
        let key = TileKey::at(0, 1.0, Point::new(25.0, 25.0));
        render(&mut document, 0, &[key], None, || true)?
            .ok_or_else(|| "fixture page missing".into())
    }

    #[test]
    fn superseded_interactions_emit_no_replies_and_keep_new_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let mut object_ticket = InteractionTicket::default();
        let mut pick_ticket = InteractionTicket::default();
        let id = ObjectId::new(1, 0);
        let point = Point::new(10.0, 10.0);
        requests.send(Request::Object(object_ticket.clone(), Side::Before, id))?;
        requests.send(Request::Pick(PickRequest {
            ticket: pick_ticket.clone(),
            side: Side::Before,
            tile: TileKey::at(0, 1.0, point),
            sampling_extent: Rect::new(0.0, 0.0, 100.0, 100.0),
            point,
            previous: None,
        }))?;
        object_ticket.supersede();
        pick_ticket.supersede();
        requests.send(Request::Object(object_ticket, Side::After, id))?;
        requests.send(Request::Pick(PickRequest {
            ticket: pick_ticket,
            side: Side::After,
            tile: TileKey::at(1, 1.0, point),
            sampling_extent: Rect::new(0.0, 0.0, 100.0, 100.0),
            point,
            previous: None,
        }))?;
        drop(requests);
        run(rx, &tx);
        assert!(
            matches!(replies.try_recv()?, Reply::Object(ticket, Side::After, actual, Err(_)) if ticket.is_current() && actual == id)
        );
        assert!(
            matches!(replies.try_recv()?, Reply::Picked(ticket, Side::After, 1, Err(_)) if ticket.is_current())
        );
        assert!(replies.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn revisiting_pages_reuses_inspections_and_preserves_page_specific_picking()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut document = multi_page_document(INSPECTION_CACHE_PAGES + 1)?;
        let point = Point::new(12.0, 87.0);
        let tile = TileKey::at(0, 1.0, point);
        let first =
            render(&mut document, 0, &[tile], None, || true)?.ok_or("first page missing")?;
        let second = render(&mut document, 1, &[], None, || true)?.ok_or("second page missing")?;
        assert_ne!(first.inspection.page_object, second.inspection.page_object);
        let request = PickRequest {
            ticket: InteractionTicket::default(),
            side: Side::Before,
            tile,
            sampling_extent: first.sampling_extent,
            point,
            previous: None,
        };
        let selected = pick(&mut document, &request)?
            .ok_or("first page paint missing after visiting second")?;
        assert_eq!(first.inspection.nodes[selected].kind, PaintKind::Vector);
        let revisited =
            render(&mut document, 0, &[tile], None, || true)?.ok_or("revisited page missing")?;
        assert!(Arc::ptr_eq(&first.inspection, &revisited.inspection));
        for index in 2..=INSPECTION_CACHE_PAGES {
            render(&mut document, index, &[], None, || true)?;
        }
        // The least recently visited second page is evicted, but the
        // refreshed first page is still reusable.
        let retained = render(&mut document, 0, &[], None, || true)?.ok_or("first page missing")?;
        assert!(Arc::ptr_eq(&first.inspection, &retained.inspection));
        let reloaded =
            render(&mut document, 1, &[], None, || true)?.ok_or("second page missing")?;
        assert!(!Arc::ptr_eq(&second.inspection, &reloaded.inspection));
        assert_eq!(
            second.inspection.page_object,
            reloaded.inspection.page_object
        );
        Ok(())
    }

    #[test]
    fn comparison_distinguishes_a_localized_paint_change_from_an_expanded_page()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = b"0 0 0 rg 10 10 20 20 re f";
        let modified = b"0 0 0 rg 10 10 20 20 re f 1 0 0 rg 40 10 10 10 re f";
        let mut before = comparison_document(300, 100, original)?;
        let after = comparison_document(700, 100, modified)?;
        let viewport = Rect::new(0.0, 0.0, 700.0, 100.0);
        let before_extent = Rect::new(0.0, 0.0, 300.0, 100.0);
        let before_keys = crate::tiles::visible(0, 1.0, viewport, before_extent);
        let after_keys = crate::tiles::visible(0, 1.0, viewport, viewport);
        // Warm the cache at the original page's narrower edge group.
        render(&mut before, 0, &before_keys, None, || true)?;
        let mut documents = [Some(before), Some(after)];
        let mut comparison_cache = difference::DifferenceCache::default();
        let key = RenderKey {
            page: 0,
            difference: true,
            tiles: [before_keys, after_keys],
        };
        let result = render_documents(
            &mut documents,
            &mut comparison_cache,
            &key,
            &InteractionTicket::default(),
        )
        .ok_or("render cancelled")?;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let result = result.difference.ok_or("missing comparison")?;
        assert_eq!(result.stats.compared, 30_000);
        assert_eq!(result.stats.changed, 100);
        assert_eq!(result.stats.max_delta, 255);
        assert_eq!(result.stats.before_only, 0);
        assert_eq!(result.stats.after_only, 40_000);
        // Reopening the exact same PDF must yield no changed or exclusive pixels.
        documents[1] = Some(comparison_document(300, 100, original)?);
        let key = RenderKey {
            page: 0,
            difference: true,
            tiles: [key.tiles[0].clone(), key.tiles[0].clone()],
        };
        let result = render_documents(
            &mut documents,
            &mut comparison_cache,
            &key,
            &InteractionTicket::default(),
        )
        .ok_or("render cancelled")?;
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let result = result.difference.ok_or("missing identical comparison")?;
        assert_eq!(result.stats.compared, 30_000);
        assert_eq!(result.stats.changed, 0);
        assert_eq!(result.stats.max_delta, 0);
        assert_eq!(result.stats.before_only + result.stats.after_only, 0);
        Ok(())
    }

    #[test]
    fn picking_a_displayed_frame_survives_replacement_of_its_edge_group()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut document = comparison_document(300, 100, b"0 0 0 rg 10 10 20 20 re f")?;
        let point = Point::new(20.0, 80.0);
        let tile = TileKey::at(0, 1.0, point);
        let displayed = render(&mut document, 0, &[tile], None, || true)?.ok_or("missing page")?;
        let request = PickRequest {
            ticket: InteractionTicket::default(),
            side: Side::Before,
            tile,
            sampling_extent: displayed.sampling_extent,
            point,
            previous: None,
        };
        let expected = pick(&mut document, &request)?.ok_or("paint not selected")?;
        // Simulate a registered comparison rendered by the worker before
        // the UI has consumed its reply and replaced its displayed frame.
        let registered = Rect::new(0.0, 0.0, 700.0, 100.0);
        render(&mut document, 0, &[tile], Some(registered), || true)?;
        assert_eq!(pick(&mut document, &request)?, Some(expected));
        document.tiles.clear();
        assert_eq!(pick(&mut document, &request)?, Some(expected));
        Ok(())
    }

    #[test]
    fn grouped_raster_and_pixel_probes_agree_across_tile_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(fixture()?)?;
        let mut document = Document::new(source, None);
        let points = [
            Point::new(25.0, 25.0),
            Point::new(75.0, 25.0),
            Point::new(25.0, 75.0),
            Point::new(64.0, 64.0),
        ];
        let scale = 16.0;
        for point in points {
            let tile = TileKey::at(0, scale, point);
            let request = PickRequest {
                ticket: InteractionTicket::default(),
                side: Side::Before,
                tile,
                sampling_extent: document.inspect(0)?.extent,
                point,
                previous: None,
            };
            render(&mut document, 0, &[tile], None, || true)?;
            let cached = document.tiles.get(&tile).ok_or("missing tile")?;
            let offset = sample_offset(tile.page_to_tile() * point, EDGE + 2 * GUTTER)
                .ok_or("invalid sample")?;
            let probe = PixelProbe::new(cached.region, tile, offset)?;
            let cache = hayro::RenderCache::new();
            let page = &document.source.syntax().pages()[0];
            assert_eq!(
                probe.sample(page, &cache, None, true)?,
                probe.sample(page, &cache, None, false)?
            );
            assert_eq!(
                probe.sample(page, &cache, None, true)?.as_slice(),
                &cached.image.image.data.data()[offset..offset + 4]
            );
            assert_eq!(
                pick(&mut document, &request)?,
                pick_with(&mut document, &request, false)?
            );
        }
        Ok(())
    }

    #[test]
    fn visible_pick_respects_image_alpha_and_occlusion() -> Result<(), Box<dyn std::error::Error>> {
        let source = SourcePdf::from_bytes(fixture()?)?;
        let mut document = Document::new(source, None);
        let tile = TileKey::at(0, 1.0, Point::new(25.0, 25.0));
        let rendered =
            render(&mut document, 0, &[tile], None, || true)?.ok_or("missing rendered page")?;
        let nodes = &rendered.inspection.nodes;
        let mut pick_at = |point| {
            pick(
                &mut document,
                &PickRequest {
                    ticket: InteractionTicket::default(),
                    side: Side::Before,
                    tile,
                    sampling_extent: rendered.sampling_extent,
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

#[path = "difference.rs"]
pub mod difference;

#[path = "benchmark.rs"]
mod benchmark;
pub use benchmark::{run as benchmark, run_pair as benchmark_pair, run_source as benchmark_source};

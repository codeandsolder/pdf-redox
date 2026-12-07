use pdf_redox::{
    Config, ObjectId, OptimizationReport, SourcePdf, cos_inspection::CosInspection,
    inspection::PageInspection, optimize_pdf,
};
use std::{fs, io::Write as _, path::PathBuf};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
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
    pub pages: usize,
    pub catalog: ObjectId,
    pub objects: Vec<ObjectId>,
}

impl DocumentInfo {
    fn new(source: &SourcePdf) -> Self {
        let mut objects = source.object_ids();
        objects.sort_unstable();
        Self {
            bytes: source.bytes().len(),
            pages: source.page_count(),
            catalog: source.catalog_id(),
            objects,
        }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub inspection: PageInspection,
    pub image: ImageBrush,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderKey {
    pub page: usize,
    // Nominal pixels per PDF point, rounded into power-of-two buckets.
    pub density: u8,
}

#[derive(Debug)]
pub enum Request {
    Open(Side, PathBuf),
    Optimize(Box<Config>),
    Render(RenderKey),
    Object(Side, ObjectId),
    Save(PathBuf),
}

#[derive(Debug)]
pub enum Reply {
    Opened(Side, DocumentInfo),
    Optimized(DocumentInfo, Box<OptimizationReport>),
    Rendered(RenderKey, Box<[Option<RenderedPage>; 2]>, Vec<String>),
    Object(Side, ObjectId, Result<CosInspection, String>),
    Saved(PathBuf),
    Failed(String),
}

struct Document {
    source: SourcePdf,
    path: Option<PathBuf>,
}

fn render(source: &SourcePdf, key: RenderKey) -> Result<Option<RenderedPage>, String> {
    let Some(page) = source.syntax().pages().get(key.page) else {
        return Ok(None);
    };
    let inspection = source.inspect_page(key.page).map_err(|e| e.to_string())?;
    let (width, height) = page.render_dimensions();
    // Bound both dimensions, including extreme page aspect ratios.
    let scale = f32::from(key.density).min(4096.0 / width.max(height));
    if scale * width < 1.0 || scale * height < 1.0 {
        return Err("Page too narrow for bounded raster rendering".to_owned());
    }
    let pixmap = hayro::render(
        page,
        &hayro::RenderCache::new(),
        &hayro::hayro_interpret::InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        },
    );
    let image = ImageBrush::new(ImageData {
        data: pixmap.data_as_u8_slice().to_vec().into(),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width: u32::from(pixmap.width()),
        height: u32::from(pixmap.height()),
    });
    Ok(Some(RenderedPage { inspection, image }))
}

fn open(path: PathBuf) -> Result<Document, String> {
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let source = SourcePdf::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok(Document {
        source,
        path: Some(path),
    })
}

fn optimize(
    before: Option<&Document>,
    config: &Config,
) -> Result<(Document, OptimizationReport), String> {
    let before = before.ok_or_else(|| "Open an input PDF first".to_owned())?;
    let (bytes, report) = optimize_pdf(before.source.bytes(), config).map_err(|e| e.to_string())?;
    let source = SourcePdf::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok((Document { source, path: None }, report))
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
                for (i, document) in documents.iter().enumerate() {
                    if let Some(document) = document {
                        match render(&document.source, key) {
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

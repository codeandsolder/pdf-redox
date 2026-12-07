use crate::{
    camera::{Camera, Pane},
    config_editor::ConfigEditor,
    worker::{DocumentInfo, RenderKey, RenderedPage, Reply, Request, Side},
};
use pdf_redox::{ObjectId, cos_inspection::CosInspection};
use std::{collections::BTreeSet, path::PathBuf};
use tokio::{
    runtime::Handle,
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
};
use yarugc_app::{kurbo::Size, view::CanvasInput};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Paint,
    Objects,
    Report,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent user-controlled display switches are orthogonal."
)]
pub struct State {
    pub runtime: Handle,
    pub replies: Option<UnboundedReceiver<Reply>>,
    requests: UnboundedSender<Request>,
    pub docs: [Option<DocumentInfo>; 2],
    pub pages: [Option<RenderedPage>; 2],
    pub page: usize,
    pub active: Side,
    pub split: bool,
    pub camera: Camera,
    pub canvas_size: Size,
    pub colors: bool,
    pub geometry_only: bool,
    pub bounds: bool,
    pub invisible: bool,
    pub config: ConfigEditor,
    pub path: String,
    pub status: String,
    pub busy: bool,
    rendering: Option<RenderKey>,
    rendered: Option<RenderKey>,
    pub tab: Tab,
    pub selection: Option<usize>,
    pub object: Option<ObjectId>,
    pub details: Option<CosInspection>,
    pub collapsed: BTreeSet<usize>,
    pub rows: Vec<(usize, usize)>,
    pub object_rows: Vec<ObjectId>,
    pub query: String,
    pub jump: Option<usize>,
    pub jump_revision: u64,
    pub revision: u64,
    pub report: Vec<String>,
    pub initial_after: Option<PathBuf>,
}

impl State {
    pub fn new(
        runtime: Handle,
        requests: UnboundedSender<Request>,
        replies: UnboundedReceiver<Reply>,
    ) -> serde_json::Result<Self> {
        Ok(Self {
            runtime,
            requests,
            replies: Some(replies),
            docs: [None, None],
            pages: [None, None],
            page: 0,
            active: Side::Before,
            split: true,
            camera: Camera::default(),
            canvas_size: Size::ZERO,
            colors: false,
            geometry_only: false,
            bounds: false,
            invisible: false,
            config: ConfigEditor::new()?,
            path: String::new(),
            status: "Open a PDF to inspect it".to_owned(),
            busy: false,
            rendering: None,
            rendered: None,
            tab: Tab::Paint,
            selection: None,
            object: None,
            details: None,
            collapsed: BTreeSet::new(),
            rows: Vec::new(),
            object_rows: Vec::new(),
            query: String::new(),
            jump: None,
            jump_revision: 0,
            revision: 0,
            report: Vec::new(),
            initial_after: None,
        })
    }

    fn send(&mut self, request: Request) -> bool {
        if self.requests.send(request).is_ok() {
            true
        } else {
            "PDF worker disconnected".clone_into(&mut self.status);
            self.busy = false;
            false
        }
    }

    pub fn open(&mut self, side: Side, path: PathBuf) {
        if self.busy {
            return;
        }
        self.status = format!("Opening {}…", path.display());
        self.busy = self.send(Request::Open(side, path));
    }

    pub fn optimize(&mut self) {
        if self.busy {
            return;
        }
        match self.config.config() {
            Ok(config) => {
                "Optimizing…".clone_into(&mut self.status);
                self.busy = self.send(Request::Optimize(Box::new(config)));
            }
            Err(error) => self.status = error,
        }
    }

    pub fn save(&mut self) {
        if !self.busy {
            self.busy = self.send(Request::Save(PathBuf::from(&self.path)));
        }
    }

    pub fn count(&self) -> usize {
        self.docs
            .iter()
            .flatten()
            .map(|d| d.pages)
            .max()
            .unwrap_or(0)
    }

    pub fn extent(&self) -> Size {
        self.pages
            .iter()
            .flatten()
            .map(|p| p.inspection.extent.size())
            .reduce(|a, b| Size::new(a.width.max(b.width), a.height.max(b.height)))
            .unwrap_or(Size::new(612.0, 792.0))
    }

    pub fn pane(&self, side: Side) -> Option<Pane> {
        self.camera
            .pane(self.canvas_size, self.split, side, self.extent())
    }

    pub fn schedule(&mut self) {
        if self.busy || self.rendering.is_some() || self.count() == 0 {
            return;
        }
        let scale = self.pane(self.active).map_or(1.0, |p| p.scale);
        let density = if scale > 4.0 {
            8
        } else if scale > 2.0 {
            4
        } else if scale > 1.0 {
            2
        } else {
            1
        };
        let key = RenderKey {
            page: self.page,
            density,
        };
        if self.rendered != Some(key) && self.send(Request::Render(key)) {
            self.rendering = Some(key);
        }
    }

    pub fn go(&mut self, page: usize) {
        if page < self.count() && page != self.page {
            self.page = page;
            self.pages = [None, None];
            self.clear_selection();
            self.refresh();
            self.schedule();
        }
    }

    pub fn set_side(&mut self, side: Side) {
        if self.active != side {
            self.active = side;
            self.clear_selection();
            self.refresh();
        }
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.object = None;
        self.details = None;
        self.collapsed.clear();
        self.jump = None;
    }

    pub fn refresh(&mut self) {
        self.rows.clear();
        self.object_rows.clear();
        let query = self.query.to_lowercase();
        if let Some(page) = &self.pages[self.active.index()] {
            let mut depths = Vec::with_capacity(page.inspection.nodes.len());
            let mut hidden = Vec::with_capacity(page.inspection.nodes.len());
            for (id, node) in page.inspection.nodes.iter().enumerate() {
                let depth = node.parent.map_or(0, |p| depths[p] + 1);
                let hide = node
                    .parent
                    .is_some_and(|p| hidden[p] || self.collapsed.contains(&p));
                depths.push(depth);
                hidden.push(hide);
                if (query.is_empty() && !hide)
                    || (!query.is_empty()
                        && format!("{id} {:?} {}", node.kind, node.label)
                            .to_lowercase()
                            .contains(&query))
                {
                    self.rows.push((id, depth));
                }
            }
        }
        if let Some(doc) = &self.docs[self.active.index()] {
            self.object_rows.extend(
                doc.objects
                    .iter()
                    .copied()
                    .filter(|id| query.is_empty() || object_name(*id).contains(&query)),
            );
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn filter(&mut self, query: String) {
        self.query = query;
        self.jump = None;
        self.refresh();
    }

    pub fn toggle(&mut self, id: usize) {
        if !self.collapsed.remove(&id) {
            self.collapsed.insert(id);
        }
        self.jump = None;
        self.refresh();
    }

    pub fn select_paint(&mut self, id: usize, reveal: bool) {
        let Some(page) = &self.pages[self.active.index()] else {
            return;
        };
        let Some(node) = page.inspection.nodes.get(id) else {
            return;
        };
        self.selection = Some(id);
        self.tab = Tab::Paint;
        self.object = None;
        self.details = None;
        if reveal {
            let mut parent = node.parent;
            while let Some(p) = parent {
                self.collapsed.remove(&p);
                parent = page.inspection.nodes[p].parent;
            }
            self.query.clear();
            self.refresh();
            self.jump = self.rows.iter().position(|(row, _)| *row == id);
            self.jump_revision = self.jump_revision.wrapping_add(1);
        }
    }

    pub fn select_object(&mut self, id: ObjectId) {
        self.tab = Tab::Objects;
        self.object = Some(id);
        self.details = None;
        self.query.clear();
        self.refresh();
        self.jump = self.object_rows.iter().position(|row| *row == id);
        self.jump_revision = self.jump_revision.wrapping_add(1);
        self.send(Request::Object(self.active, id));
    }

    pub fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.query.clear();
        self.jump = None;
        self.refresh();
    }

    pub fn input(&mut self, event: CanvasInput) {
        match event {
            CanvasInput::Click(point) => {
                let side = if self.split {
                    if point.x < self.canvas_size.width / 2.0 {
                        Side::Before
                    } else {
                        Side::After
                    }
                } else {
                    self.active
                };
                self.set_side(side);
                let Some(viewport) = self.pane(side) else {
                    return;
                };
                let Some(page) = &self.pages[side.index()] else {
                    return;
                };
                let hits = page
                    .inspection
                    .hit_test(viewport.transform.inverse() * point, self.invisible);
                let next = self
                    .selection
                    .and_then(|id| hits.iter().position(|hit| *hit == id))
                    .map_or(0, |i| i + 1);
                if let Some(id) = hits.get(next).or_else(|| hits.first()) {
                    self.select_paint(*id, true);
                } else {
                    self.selection = None;
                }
            }
            CanvasInput::Drag(delta) => {
                if let Some(pane) = self.pane(self.active) {
                    self.camera.pan += delta / pane.scale;
                }
            }
            CanvasInput::Scroll { position, delta } => {
                let side = if self.split && position.x >= self.canvas_size.width / 2.0 {
                    Side::After
                } else if self.split {
                    Side::Before
                } else {
                    self.active
                };
                if let Some(pane) = self.pane(side) {
                    self.camera.zoom_at(
                        1.2_f64.powf((delta.y / 240.0).clamp(-8.0, 8.0)),
                        position,
                        pane,
                    );
                    self.schedule();
                }
            }
        }
    }

    pub fn zoom(&mut self, factor: f64) {
        if let Some(pane) = self.pane(self.active) {
            self.camera.zoom_at(factor, pane.rect.center(), pane);
            self.schedule();
        }
    }

    fn invalidate(&mut self) {
        self.pages = [None, None];
        self.rendered = None;
        self.clear_selection();
        self.refresh();
    }

    pub fn receive(&mut self, reply: Reply) {
        match reply {
            Reply::Opened(side, info) => {
                self.busy = false;
                if side == Side::Before {
                    self.docs[1] = None;
                    self.page = 0;
                    self.camera = Camera::default();
                }
                self.docs[side.index()] = Some(info);
                self.active = side;
                self.report.clear();
                self.status = format!("Opened {side:?}");
                self.invalidate();
                if side == Side::Before
                    && let Some(path) = self.initial_after.take()
                {
                    self.open(Side::After, path);
                }
            }
            Reply::Optimized(info, report) => {
                self.busy = false;
                self.docs[1] = Some(info);
                self.status = format!(
                    "Saved {} bytes ({:.2}%)",
                    report.saved_bytes, report.saved_percent
                );
                self.report = serde_json::to_string_pretty(&report).map_or_else(
                    |e| vec![e.to_string()],
                    |s| s.lines().map(str::to_owned).collect(),
                );
                self.invalidate();
            }
            Reply::Rendered(key, pages, errors) => {
                self.rendering = None;
                if key.page == self.page {
                    self.pages = *pages;
                    self.rendered = Some(key);
                    if !errors.is_empty() {
                        self.status = errors.join(" · ");
                    }
                    self.refresh();
                }
            }
            Reply::Object(side, id, result) => {
                if side == self.active && Some(id) == self.object {
                    match result {
                        Ok(details) => self.details = Some(details),
                        Err(error) => self.status = error,
                    }
                }
            }
            Reply::Saved(path) => {
                self.busy = false;
                self.status = format!("Wrote {}", path.display());
            }
            Reply::Failed(error) => {
                self.busy = false;
                self.status = error;
            }
        }
        self.schedule();
    }
}

pub fn object_name(id: ObjectId) -> String {
    format!("{} {} R", id.number(), id.generation())
}

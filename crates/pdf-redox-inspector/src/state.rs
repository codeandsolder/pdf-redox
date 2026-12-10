use crate::tiles;
use crate::{
    camera::{Camera, Pane},
    config_editor::ConfigEditor,
    content_view::{ContentView, SearchDirection},
    report_view::{ReportMode, ReportView},
    worker::{
        DocumentInfo, PickRequest, RenderKey, RenderedPage, Reply, Request, Side,
        difference::RenderedDifference,
    },
};
use pdf_redox::{HiddenTextFinding, ObjectId, cos_inspection::CosInspection};
use std::{collections::BTreeSet, path::PathBuf};
use tokio::{
    runtime::Handle,
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
};
use yarugc_app::{
    kurbo::{Rect, Size},
    view::CanvasInput,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Paint,
    Objects,
    Report,
    Hidden,
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonMode {
    Split,
    Single,
    Difference,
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
    pub mode: ComparisonMode,
    pub difference: Option<RenderedDifference>,
    pub camera: Camera,
    pub canvas_size: Size,
    pub device_scale: f64,
    pub colors: bool,
    pub geometry_only: bool,
    pub bounds: bool,
    pub invisible: bool,
    pub visible_pick: bool,
    pick_ticket: u64,
    pub hidden: Vec<HiddenTextFinding>,
    pub hidden_scanned: bool,
    pending_hidden: Option<usize>,
    pub config: ConfigEditor,
    pub config_query: String,
    pub open_path: String,
    pub save_path: String,
    pub page_input: String,
    pub show_config: bool,
    pub show_inspector: bool,
    pub status: String,
    pub busy: bool,
    rendering: Option<RenderKey>,
    rendered: Option<RenderKey>,
    pub tab: Tab,
    pub selection: Option<usize>,
    pub object: Option<ObjectId>,
    pub details: Option<CosInspection>,
    pub content: Option<ContentView>,
    pub collapsed: BTreeSet<usize>,
    pub rows: Vec<(usize, usize)>,
    pub object_rows: Vec<ObjectId>,
    pub hidden_rows: Vec<usize>,
    pub report_rows: Vec<usize>,
    pub query: String,
    pub jump: Option<usize>,
    pub jump_revision: u64,
    pub revision: u64,
    pub report: Option<ReportView>,
    pub report_mode: ReportMode,
    pub report_include_inactive: bool,
    pub initial_after: Option<PathBuf>,
}

impl State {
    pub fn new(
        runtime: Handle,
        requests: UnboundedSender<Request>,
        replies: UnboundedReceiver<Reply>,
    ) -> Self {
        Self {
            runtime,
            requests,
            replies: Some(replies),
            docs: [None, None],
            pages: [None, None],
            page: 0,
            active: Side::Before,
            mode: ComparisonMode::Split,
            difference: None,
            camera: Camera::default(),
            canvas_size: Size::ZERO,
            device_scale: 1.0,
            colors: false,
            geometry_only: false,
            bounds: false,
            invisible: false,
            visible_pick: true,
            pick_ticket: 0,
            hidden: Vec::new(),
            hidden_scanned: false,
            pending_hidden: None,
            config: ConfigEditor::new(),
            config_query: String::new(),
            open_path: String::new(),
            save_path: String::new(),
            page_input: String::new(),
            show_config: true,
            show_inspector: true,
            status: "Open a PDF to inspect it".to_owned(),
            busy: false,
            rendering: None,
            rendered: None,
            tab: Tab::Paint,
            selection: None,
            object: None,
            details: None,
            content: None,
            collapsed: BTreeSet::new(),
            rows: Vec::new(),
            object_rows: Vec::new(),
            hidden_rows: Vec::new(),
            report_rows: Vec::new(),
            query: String::new(),
            jump: None,
            jump_revision: 0,
            revision: 0,
            report: None,
            report_mode: ReportMode::Metrics,
            report_include_inactive: false,
            initial_after: None,
        }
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
        if !self.busy && !self.save_path.trim().is_empty() {
            "Saving optimized document…".clone_into(&mut self.status);
            self.busy = self.send(Request::Save(PathBuf::from(&self.save_path)));
        }
    }

    pub fn count(&self) -> usize {
        self.docs
            .iter()
            .flatten()
            .map(|d| d.pages.len())
            .max()
            .unwrap_or(0)
    }

    pub fn extent(&self) -> Size {
        self.docs
            .iter()
            .flatten()
            .filter_map(|d| d.pages.get(self.page).copied())
            .reduce(|a, b| Size::new(a.width.max(b.width), a.height.max(b.height)))
            .unwrap_or(Size::new(612.0, 792.0))
    }

    pub fn pane(&self, side: Side) -> Option<Pane> {
        self.camera.pane(
            self.canvas_size,
            self.mode == ComparisonMode::Split,
            side,
            self.extent(),
        )
    }

    pub fn set_mode(&mut self, mode: ComparisonMode) {
        if self.mode != mode {
            self.mode = mode;
            self.difference = None;
            self.rendered = None;
            self.schedule();
        }
    }

    pub const fn render_pending(&self) -> bool {
        self.rendering.is_some()
    }

    pub fn display_status(&self) -> String {
        if self.busy || !self.render_pending() {
            return self.status.clone();
        }
        let page = self.page + 1;
        if self.pages.iter().all(Option::is_none) {
            format!("Rendering page {page}…")
        } else {
            format!("Updating page {page} tiles…")
        }
    }

    pub fn has_page(&self, side: Side) -> bool {
        self.docs[side.index()]
            .as_ref()
            .is_some_and(|doc| self.page < doc.pages.len())
    }

    fn page_extent(&self, side: Side) -> Option<Rect> {
        let dimensions = self.docs[side.index()].as_ref()?.pages.get(self.page)?;
        Some(Rect::from_origin_size((0.0, 0.0), *dimensions))
    }

    fn tile_requests(&self) -> [Vec<tiles::TileKey>; 2] {
        let sides = [Side::Before, Side::After];
        if self.mode == ComparisonMode::Difference {
            let Some(pane) = self.pane(self.active) else {
                return [Vec::new(), Vec::new()];
            };
            return tiles::registered_visible(
                self.page,
                pane.scale * self.device_scale,
                pane.transform.inverse().transform_rect_bbox(pane.rect),
                sides.map(|side| self.page_extent(side)),
            );
        }
        sides.map(|side| {
            if self.mode == ComparisonMode::Single && side != self.active {
                return Vec::new();
            }
            let (Some(extent), Some(pane)) = (self.page_extent(side), self.pane(side)) else {
                return Vec::new();
            };
            tiles::visible(
                self.page,
                pane.scale * self.device_scale,
                pane.transform.inverse().transform_rect_bbox(pane.rect),
                extent,
            )
        })
    }

    pub fn schedule(&mut self) {
        if self.busy || self.rendering.is_some() || self.count() == 0 {
            return;
        }
        let key = RenderKey {
            page: self.page,
            difference: self.mode == ComparisonMode::Difference,
            tiles: self.tile_requests(),
        };
        if self.rendered.as_ref() != Some(&key) && self.send(Request::Render(key.clone())) {
            self.rendering = Some(key);
        }
    }

    pub fn jump_to_page(&mut self) {
        let page = self.page_input.trim().parse::<usize>().ok();
        if let Some(page) = page.filter(|page| (1..=self.count()).contains(page)) {
            self.go(page - 1);
            self.page_input = page.to_string();
        } else {
            self.status = format!("Enter a page number from 1 to {}", self.count());
        }
    }

    pub fn go(&mut self, page: usize) {
        if page < self.count() && page != self.page {
            self.page = page;
            self.page_input = (page + 1).to_string();
            self.invalidate();
            self.schedule();
        }
    }

    pub fn set_side(&mut self, side: Side) {
        if self.active != side {
            self.active = side;
            self.clear_selection();
            self.refresh();
            if self.tab == Tab::Content {
                self.browse_content(0);
            }
            self.schedule();
        }
    }

    /// Any newer explicit selection supersedes asynchronous paint and
    /// hidden-source reveals, regardless of which inspector tab is active.
    const fn supersede_selection(&mut self) {
        self.pick_ticket = self.pick_ticket.wrapping_add(1);
        self.pending_hidden = None;
    }

    fn clear_selection(&mut self) {
        self.supersede_selection();
        self.selection = None;
        self.object = None;
        self.details = None;
        self.content = None;
        self.collapsed.clear();
        self.jump = None;
    }

    pub fn refresh(&mut self) {
        self.rows.clear();
        self.object_rows.clear();
        self.hidden_rows.clear();
        self.report_rows.clear();
        let query = self.query.to_lowercase();
        let query = query.trim();
        if self.tab == Tab::Paint
            && let Some(page) = &self.pages[self.active.index()]
        {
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
                            .contains(query))
                {
                    self.rows.push((id, depth));
                }
            }
        }
        if self.tab == Tab::Objects
            && let Some(doc) = &self.docs[self.active.index()]
        {
            self.object_rows.extend(
                doc.objects
                    .iter()
                    .copied()
                    .filter(|id| query.is_empty() || object_name(*id).contains(query)),
            );
        }
        if self.tab == Tab::Hidden {
            self.hidden_rows
                .extend(self.hidden.iter().enumerate().filter_map(|(i, finding)| {
                    (query.is_empty()
                        || format!(
                            "page {} {:?} {:?} {:?} {} {} {}",
                            finding.page_number,
                            finding.category,
                            finding.mechanism,
                            finding.suggested_action,
                            finding.text,
                            finding.raw_hex,
                            finding.id
                        )
                        .to_lowercase()
                        .contains(query))
                    .then_some(i)
                }));
        }
        if self.tab == Tab::Report
            && let Some(report) = &self.report
        {
            self.report_rows =
                report.filter(self.report_mode, &self.query, self.report_include_inactive);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn set_report_mode(&mut self, mode: ReportMode) {
        self.report_mode = mode;
        self.refresh();
    }

    pub fn set_report_include_inactive(&mut self, include: bool) {
        self.report_include_inactive = include;
        self.refresh();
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
        self.supersede_selection();
        let Some(page) = &self.pages[self.active.index()] else {
            return;
        };
        let Some(node) = page.inspection.nodes.get(id) else {
            return;
        };
        let mut parent = node.parent;
        self.selection = Some(id);
        let changed_tab = self.tab != Tab::Paint;
        self.tab = Tab::Paint;
        self.object = None;
        self.details = None;
        if reveal {
            while let Some(p) = parent {
                self.collapsed.remove(&p);
                parent = page.inspection.nodes[p].parent;
            }
            self.query.clear();
            self.refresh();
            self.jump = self.rows.iter().position(|(row, _)| *row == id);
            self.jump_revision = self.jump_revision.wrapping_add(1);
        } else if changed_tab {
            self.query.clear();
            self.refresh();
        }
    }

    pub fn select_object(&mut self, id: ObjectId) {
        self.supersede_selection();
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
        self.supersede_selection();
        self.tab = tab;
        self.query.clear();
        self.jump = None;
        self.refresh();
    }

    pub fn show_content(&mut self, stream: usize, span: Option<std::ops::Range<usize>>) {
        let Some(content) = self.pages[self.active.index()]
            .as_ref()
            .and_then(|page| page.inspection.contents.get(stream))
        else {
            return;
        };
        self.content = Some(ContentView::new(stream, content.bytes.clone(), span));
        self.set_tab(Tab::Content);
        self.jump = self.content.as_ref().and_then(ContentView::jump);
        self.jump_revision = self.jump_revision.wrapping_add(1);
    }

    pub fn browse_content(&mut self, stream: usize) {
        if self.pages[self.active.index()]
            .as_ref()
            .is_none_or(|page| stream >= page.inspection.contents.len())
        {
            return;
        }
        let hex = self.content.as_ref().is_some_and(|content| content.hex);
        let query = if self.tab == Tab::Content {
            self.query.clone()
        } else {
            String::new()
        };
        self.selection = None;
        self.show_content(stream, None);
        self.query = query;
        if hex {
            self.content_hex(true);
        }
    }

    pub fn content_hex(&mut self, hex: bool) {
        if let Some(content) = &mut self.content {
            content.hex = hex;
            self.jump = content.jump();
            self.jump_revision = self.jump_revision.wrapping_add(1);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn select_content_row(&mut self, row: usize) {
        let Some(span) = self.content.as_ref().and_then(|content| content.range(row)) else {
            return;
        };
        self.select_content_span(span, false);
    }

    pub fn find_content(&mut self, direction: SearchDirection) {
        let Some(content) = &self.content else {
            return;
        };
        match content.search(&self.query, direction) {
            Ok(Some(span)) => {
                self.status = format!(
                    "Source match at 0x{:08x} · {} bytes",
                    span.start,
                    span.len()
                );
                self.select_content_span(span, true);
                self.jump = self.content.as_ref().and_then(ContentView::jump);
                self.jump_revision = self.jump_revision.wrapping_add(1);
            }
            Ok(None) => "No matching bytes in this decoded stream".clone_into(&mut self.status),
            Err(error) => error.clone_into(&mut self.status),
        }
    }

    fn select_content_span(&mut self, span: std::ops::Range<usize>, reveal_exact: bool) {
        self.supersede_selection();
        let Some(content) = &mut self.content else {
            return;
        };
        if reveal_exact {
            content.select_match(&self.query, span.clone());
        } else {
            content.selected = Some(span.clone());
        }
        let Some(page) = &self.pages[self.active.index()] else {
            return;
        };
        self.selection = page
            .inspection
            .nodes
            .iter()
            .enumerate()
            .find(|(_, node)| {
                !node.kind.is_scope()
                    && node.positions.iter().any(|position| {
                        position.stream == content.stream
                            && position.operator.as_ref().is_some_and(|op| {
                                op.span.start.max(span.start) < op.span.end.min(span.end)
                            })
                    })
            })
            .map(|(id, _)| id);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn review_hidden(&mut self) {
        self.set_tab(Tab::Hidden);
        if !self.hidden_scanned && !self.busy && self.docs[0].is_some() {
            "Analyzing hidden text…".clone_into(&mut self.status);
            self.busy = self.send(Request::Hidden);
        }
    }

    pub fn reveal_hidden(&mut self, index: usize) {
        let Some(finding) = self.hidden.get(index) else {
            return;
        };
        let page = finding.page_number.saturating_sub(1);
        self.set_side(Side::Before);
        self.go(page);
        self.pending_hidden = Some(index);
        self.apply_hidden_reveal();
    }

    fn apply_hidden_reveal(&mut self) {
        let Some(index) = self.pending_hidden else {
            return;
        };
        let Some(finding) = self.hidden.get(index) else {
            self.pending_hidden = None;
            return;
        };
        let Some(page) = &self.pages[0] else {
            return;
        };
        // The optimizer counts untyped operators, excluding inline images.
        // Match the source span rather than the interpreter's typed ordinal.
        let location = page
            .inspection
            .contents
            .iter()
            .enumerate()
            .find_map(|(stream, content)| {
                if content.source.kind != hayro::hayro_interpret::ContentKind::Page {
                    return None;
                }
                let mut instructions =
                    pdf_redox::hayro_syntax::content::UntypedIter::new(&content.bytes);
                let mut index = 0;
                while let Some(instruction) = instructions.next() {
                    if &instruction.operator[..] == b"BI" {
                        continue;
                    }
                    if index == finding.operator_index {
                        return Some((stream, instruction.span()));
                    }
                    index += 1;
                }
                None
            });
        self.pending_hidden = None;
        let Some((stream, span)) = location else {
            "The hidden-text source location could not be resolved".clone_into(&mut self.status);
            return;
        };
        let found = page.inspection.nodes.iter().position(|node| {
            matches!(
                node.kind,
                pdf_redox::inspection::PaintKind::Text
                    | pdf_redox::inspection::PaintKind::InvisibleText
            ) && node.positions.iter().any(|position| {
                position.stream == stream
                    && position.operator.as_ref().is_some_and(|op| op.span == span)
            })
        });
        if let Some(id) = found {
            self.select_paint(id, true);
        } else {
            self.show_content(stream, Some(span));
            "Source text is not emitted as a visible interpreter paint"
                .clone_into(&mut self.status);
        }
    }

    pub fn input(&mut self, event: CanvasInput) {
        match event {
            CanvasInput::Click(point) => {
                self.supersede_selection();
                let side = if self.mode == ComparisonMode::Split {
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
                let point = viewport.transform.inverse() * point;
                let difference = self.mode == ComparisonMode::Difference;
                let invisible = !difference && self.invisible;
                if self.visible_pick && !invisible && (difference || !self.geometry_only) {
                    let tile = page
                        .tiles
                        .iter()
                        .find(|(key, _)| key.rect().contains(point))
                        .map_or_else(
                            || {
                                tiles::TileKey::at(
                                    self.page,
                                    viewport.scale * self.device_scale,
                                    point,
                                )
                            },
                            |(key, _)| *key,
                        );
                    self.send(Request::Pick(PickRequest {
                        ticket: self.pick_ticket,
                        side,
                        tile,
                        point,
                        previous: self.selection,
                    }));
                    return;
                }
                let hits = page.inspection.hit_test(point, invisible);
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
                    self.schedule();
                }
            }
            CanvasInput::Scroll { position, delta } => {
                let side = if self.mode == ComparisonMode::Split
                    && position.x >= self.canvas_size.width / 2.0
                {
                    Side::After
                } else if self.mode == ComparisonMode::Split {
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
        self.difference = None;
        self.rendered = None;
        self.clear_selection();
        self.refresh();
    }

    fn clamp_page(&mut self) {
        let count = self.count();
        if count == 0 {
            self.page = 0;
            self.page_input.clear();
        } else {
            self.page = self.page.min(count - 1);
            self.page_input = (self.page + 1).to_string();
        }
    }

    fn opened(&mut self, side: Side, info: DocumentInfo) {
        self.busy = false;
        if side == Side::Before {
            self.docs[1] = None;
            self.hidden.clear();
            self.hidden_scanned = false;
            self.config.clear_overrides();
            self.page = 0;
            self.save_path = info.path.as_ref().map_or_else(String::new, |path| {
                path.with_extension("optimized.pdf")
                    .to_string_lossy()
                    .into_owned()
            });
            self.camera = Camera::default();
        }
        if let Some(path) = &info.path {
            self.open_path = path.to_string_lossy().into_owned();
        }
        self.docs[side.index()] = Some(info);
        self.active = side;
        self.clamp_page();
        self.report = None;
        self.status = format!("Opened {side:?}");
        self.invalidate();
        if side == Side::Before
            && let Some(path) = self.initial_after.take()
        {
            self.open(Side::After, path);
        }
    }

    pub fn receive(&mut self, reply: Reply) {
        match reply {
            Reply::Opened(side, info) => self.opened(side, info),
            Reply::Optimized(info, report) => {
                self.busy = false;
                self.docs[1] = Some(info);
                self.clamp_page();
                self.report = match report {
                    Ok(report) => {
                        self.status = report.size_change();
                        Some(*report)
                    }
                    Err(error) => {
                        self.status =
                            format!("Optimization completed; could not display report: {error}");
                        None
                    }
                };
                self.invalidate();
            }
            Reply::Rendered(key, result) => {
                self.rendering = None;
                let crate::worker::RenderResult {
                    pages,
                    difference,
                    errors,
                } = *result;
                if key.page == self.page {
                    let active = self.active.index();
                    let changed = match (&self.pages[active], &pages[active]) {
                        (Some(old), Some(new)) => {
                            !std::sync::Arc::ptr_eq(&old.inspection, &new.inspection)
                        }
                        (None, None) => false,
                        _ => true,
                    };
                    self.pages = pages;
                    self.difference = if self.mode == ComparisonMode::Difference {
                        difference
                    } else {
                        None
                    };
                    self.rendered = Some(key);
                    if !errors.is_empty() {
                        self.status = errors.join(" · ");
                    }
                    if changed {
                        self.refresh();
                    }
                    // Resolve an explicit hidden-source reveal before any
                    // automatic source-tab initialization can supersede it.
                    self.apply_hidden_reveal();
                    if self.pending_hidden.is_none()
                        && self.tab == Tab::Content
                        && self.content.is_none()
                    {
                        self.browse_content(0);
                    }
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
            Reply::Picked(ticket, side, page, result) => {
                if ticket == self.pick_ticket && side == self.active && page == self.page {
                    match result {
                        Ok(Some(id)) => self.select_paint(id, true),
                        Ok(None) => {
                            self.selection = None;
                        }
                        Err(error) => self.status = error,
                    }
                }
            }
            Reply::Hidden(result) => {
                self.busy = false;
                match result {
                    Ok(findings) => {
                        self.hidden = findings;
                        self.hidden_scanned = true;
                        self.status = format!("{} hidden-text findings", self.hidden.len());
                        self.refresh();
                    }
                    Err(error) => self.status = error,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn document(path: &str, pages: usize) -> DocumentInfo {
        DocumentInfo {
            path: Some(PathBuf::from(path)),
            bytes: 100,
            pages: vec![Size::new(600.0, 800.0); pages],
            catalog: ObjectId::new(1, 0),
            objects: Vec::new(),
        }
    }

    #[test]
    fn opening_and_saving_use_distinct_paths() -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.receive(Reply::Opened(Side::Before, document("original.pdf", 5)));
        assert_eq!(state.open_path, "original.pdf");
        assert_eq!(state.save_path, "original.optimized.pdf");
        assert_eq!(state.page_input, "1");
        state.receive(Reply::Opened(Side::After, document("comparison.pdf", 6)));
        assert_eq!(state.open_path, "comparison.pdf");
        assert_eq!(state.save_path, "original.optimized.pdf");
        state.save_path = "export.pdf".to_owned();
        state.save();
        assert!(matches!(rx.try_recv()?, Request::Render(_)));
        assert!(
            matches!(rx.try_recv()?, Request::Save(path) if path == std::path::Path::new("export.pdf"))
        );
        Ok(())
    }

    #[test]
    fn page_navigation_checks_bounds_and_survives_shorter_comparison()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.receive(Reply::Opened(Side::Before, document("original.pdf", 2)));
        state.receive(Reply::Opened(Side::After, document("comparison.pdf", 8)));
        state.page_input = " 8 ".to_owned();
        state.jump_to_page();
        assert_eq!(state.page, 7);
        assert_eq!(state.page_input, "8");
        for invalid in ["0", "9", "NaN", ""] {
            state.page_input = invalid.to_owned();
            state.jump_to_page();
            assert_eq!(state.page, 7);
        }
        state.receive(Reply::Opened(Side::After, document("shorter.pdf", 3)));
        assert_eq!(state.page, 2);
        assert_eq!(state.page_input, "3");
        state.go(1);
        assert_eq!(state.page_input, "2");
        Ok(())
    }

    #[test]
    fn report_filter_preserves_original_row_identity() -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let fixture = crate::worker::tests::fixture()?;
        let (_, mut report) = pdf_redox::optimize_pdf(&fixture, &pdf_redox::Config::default())?;
        report.jpeg_entropy_streams_considered = 12;
        report.jpeg_entropy_streams_optimized = 5;
        state.report = Some(ReportView::new(&report)?);
        state.set_tab(Tab::Report);
        state.filter(" JPEG_ENTROPY_STREAMS ".to_owned());
        let report = state.report.as_ref().ok_or("report missing")?;
        let visible = state
            .report_rows
            .iter()
            .map(|&index| report.metrics[index].path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            visible,
            [
                "/jpeg_entropy_streams_considered",
                "/jpeg_entropy_streams_optimized"
            ]
        );
        state.filter("unmatched".to_owned());
        assert_eq!(state.report_rows, [] as [usize; 0]);
        state.set_tab(Tab::Paint);
        state.set_tab(Tab::Report);
        assert!(state.report_rows.len() >= 2);
        state.filter("jpeg_entropy_streams".to_owned());
        state.set_report_mode(ReportMode::Json);
        assert_eq!(state.report_rows.len(), 2);
        state.set_report_mode(ReportMode::Metrics);
        assert_eq!(state.report_rows.len(), 2);
        Ok(())
    }

    #[test]
    fn comparison_mode_requests_registered_tiles_for_both_sides()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs = [
            Some(document("original.pdf", 2)),
            Some(document("optimized.pdf", 2)),
        ];
        state.canvas_size = Size::new(1200.0, 800.0);
        state.set_mode(ComparisonMode::Difference);
        let Request::Render(key) = rx.try_recv()? else {
            return Err("expected comparison render request".into());
        };
        assert!(key.difference);
        assert_ne!(key.tiles[0], [] as [tiles::TileKey; 0]);
        assert_eq!(key.tiles[0], key.tiles[1]);
        let before = state.pane(Side::Before).ok_or("before pane")?;
        let after = state.pane(Side::After).ok_or("after pane")?;
        assert_eq!(before.transform, after.transform);
        state.go(1);
        assert!(state.difference.is_none());
        Ok(())
    }

    #[test]
    fn revisiting_a_page_during_another_render_reissues_the_lost_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs[0] = Some(document("original.pdf", 2));
        state.canvas_size = Size::new(1200.0, 800.0);
        state.schedule();
        let Request::Render(first) = rx.try_recv()? else {
            return Err("expected first render".into());
        };
        let empty_result = || {
            Box::new(crate::worker::RenderResult {
                pages: [None, None],
                difference: None,
                errors: Vec::new(),
            })
        };
        state.receive(Reply::Rendered(first.clone(), empty_result()));
        state.go(1);
        let Request::Render(second) = rx.try_recv()? else {
            return Err("expected second render".into());
        };
        assert_eq!(second.page, 1);
        state.go(0);
        state.receive(Reply::Rendered(second, empty_result()));
        let Request::Render(revisited) = rx.try_recv()? else {
            return Err("expected replacement render".into());
        };
        assert_eq!(revisited, first);
        Ok(())
    }

    #[test]
    fn pending_render_status_tracks_current_page_and_restores_last_action()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs[0] = Some(document("original.pdf", 2));
        state.canvas_size = Size::new(1200.0, 800.0);
        state.status = "Opened Before".to_owned();
        state.schedule();
        let Request::Render(first) = rx.try_recv()? else {
            return Err("expected first render".into());
        };
        assert_eq!(state.display_status(), "Rendering page 1…");
        state.go(1);
        assert_eq!(state.display_status(), "Rendering page 2…");
        let empty_result = || {
            Box::new(crate::worker::RenderResult {
                pages: [None, None],
                difference: None,
                errors: Vec::new(),
            })
        };
        state.receive(Reply::Rendered(first, empty_result()));
        let Request::Render(second) = rx.try_recv()? else {
            return Err("expected second render".into());
        };
        assert_eq!(second.page, 1);
        state.receive(Reply::Rendered(second, empty_result()));
        assert_eq!(state.display_status(), "Opened Before");
        Ok(())
    }

    #[test]
    fn source_search_and_row_selection_supersede_delayed_canvas_picks()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let inspection = std::sync::Arc::new(source.inspect_page(0)?);
        let mut info = document("fixture.pdf", 1);
        info.pages[0] = inspection.extent.size();
        state.docs[0] = Some(info);
        state.pages[0] = Some(RenderedPage {
            inspection: inspection.clone(),
            tiles: Vec::new(),
        });
        state.canvas_size = Size::new(1200.0, 800.0);
        state.browse_content(0);
        let point = state.pane(Side::Before).ok_or("missing pane")?.transform
            * yarugc_app::kurbo::Point::new(25.0, 25.0);
        state.input(CanvasInput::Click(point));
        let Request::Pick(pick) = rx.try_recv()? else {
            return Err("expected canvas pick".into());
        };
        state.query = "f".to_owned();
        state.find_content(SearchDirection::Forward);
        let selected = state.selection.ok_or("source match must select a paint")?;
        let span = state
            .content
            .as_ref()
            .and_then(|view| view.selected.clone())
            .ok_or("source match missing")?;
        assert_eq!(&inspection.contents[0].bytes[span.clone()], b"f");
        let other = inspection
            .nodes
            .iter()
            .enumerate()
            .find(|(index, node)| *index != selected && !node.kind.is_scope())
            .map(|(index, _)| index)
            .ok_or("second paint missing")?;
        state.receive(Reply::Picked(pick.ticket, Side::Before, 0, Ok(Some(other))));
        assert!(state.tab == Tab::Content);
        assert_eq!(state.selection, Some(selected));
        assert_eq!(
            state
                .content
                .as_ref()
                .and_then(|view| view.selected.clone()),
            Some(span)
        );

        state.input(CanvasInput::Click(point));
        // A render can be queued by receive; select the actual pick request.
        let second = loop {
            if let Request::Pick(pick) = rx.try_recv()? {
                break pick;
            }
        };
        let row = state
            .content
            .as_ref()
            .and_then(ContentView::jump)
            .ok_or("source row missing")?;
        state.select_content_row(row);
        let row_span = state
            .content
            .as_ref()
            .and_then(|view| view.selected.clone());
        let selected = state.selection;
        state.receive(Reply::Picked(
            second.ticket,
            Side::Before,
            0,
            Ok(Some(other)),
        ));
        assert!(state.tab == Tab::Content);
        assert_eq!(state.selection, selected);
        assert_eq!(
            state
                .content
                .as_ref()
                .and_then(|view| view.selected.clone()),
            row_span
        );
        Ok(())
    }

    #[test]
    fn changing_inspector_tab_cancels_pending_hidden_reveal()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs[0] = Some(document("fixture.pdf", 1));
        state.canvas_size = Size::new(1200.0, 800.0);
        state.hidden.push(HiddenTextFinding {
            id: "p1-o2".to_owned(),
            page_number: 1,
            operator_index: 2,
            mechanism: pdf_redox::HiddenTextMechanism::RenderingModeInvisible,
            category: pdf_redox::HiddenTextCategory::OtherInvisible,
            suggested_action: pdf_redox::HiddenTextAction::Keep,
            text: "hidden".to_owned(),
            raw_hex: String::new(),
            bounds: None,
            confidence: 1.0,
            artifact: false,
        });
        state.set_tab(Tab::Hidden);
        state.schedule();
        let Request::Render(key) = rx.try_recv()? else {
            return Err("expected render request".into());
        };
        state.reveal_hidden(0);
        state.set_tab(Tab::Report);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let inspection = std::sync::Arc::new(source.inspect_page(0)?);
        state.receive(Reply::Rendered(
            key,
            Box::new(crate::worker::RenderResult {
                pages: [
                    Some(RenderedPage {
                        inspection,
                        tiles: Vec::new(),
                    }),
                    None,
                ],
                difference: None,
                errors: Vec::new(),
            }),
        ));
        assert!(state.tab == Tab::Report);
        assert!(state.selection.is_none());
        assert!(state.content.is_none());
        Ok(())
    }
}

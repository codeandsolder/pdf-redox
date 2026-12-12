use crate::tiles;
use crate::{
    backlinks::Backlinks,
    camera::{Camera, Pane},
    config_editor::ConfigEditor,
    content_view::{ByteMatch, ByteSearch, ContentView, HexColumns, SearchDirection},
    hidden_review::{HiddenFilter, HiddenReview},
    report_view::{ReportMode, ReportView},
    worker::{
        DocumentInfo, InteractionTicket, PickRequest, RenderErrors, RenderKey, RenderedPage, Reply,
        Request, SearchTarget, Side, StreamEncoding, difference::RenderedDifference,
    },
};
use pdf_redox::{
    Config, HiddenTextAction, HiddenTextFinding, ObjectId,
    cos_inspection::CosInspection,
    inspection::{InspectionContent, InstructionIndex},
};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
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

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum PayloadTool {
    #[default]
    Browse,
    Find,
    Offset,
    Export,
}

/// Document-scoped history of visited indirect objects. Repeated selection
/// does not duplicate entries, and a new branch discards the forward path.
#[derive(Default)]
struct ObjectHistory {
    entries: Vec<ObjectId>,
    cursor: usize,
}

impl ObjectHistory {
    fn current(&self) -> Option<ObjectId> {
        self.entries.get(self.cursor).copied()
    }

    fn visit(&mut self, id: ObjectId) {
        if self.current() != Some(id) {
            self.entries.truncate(self.cursor.saturating_add(1));
            self.entries.push(id);
            self.cursor = self.entries.len() - 1;
        }
    }

    const fn can_back(&self) -> bool {
        self.cursor > 0
    }

    const fn can_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }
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
    window_size: Size,
    pub device_scale: f64,
    pub colors: bool,
    pub geometry_only: bool,
    pub bounds: bool,
    pub invisible: bool,
    pub visible_pick: bool,
    pick_ticket: InteractionTicket,
    pub hidden: Vec<HiddenTextFinding>,
    pub hidden_scanned: bool,
    pending_hidden: Option<usize>,
    pub config: ConfigEditor,
    pub config_query: String,
    pub open_path: String,
    pub save_path: String,
    pub settings_path: String,
    pub report_path: String,
    pub page_input: String,
    pub show_config: bool,
    pub show_inspector: bool,
    pub status: String,
    pub busy: bool,
    rendering: Option<(RenderKey, InteractionTicket)>,
    rendered: Option<RenderKey>,
    render_errors: RenderErrors,
    pub tab: Tab,
    pub selection: Option<usize>,
    pub object: Option<ObjectId>,
    object_history: [ObjectHistory; 2],
    object_ticket: InteractionTicket,
    pub object_error: Option<String>,
    pub details: Option<CosInspection>,
    pub object_detail: ObjectDetail,
    detail_ticket: InteractionTicket,
    pub payload_tool: PayloadTool,
    hex_columns: HexColumns,
    pub payload_query: String,
    pub payload_offset: String,
    pub payload_path: String,
    pub payload_jump_revision: u64,
    pub content: Option<ContentView>,
    source_occurrences: Vec<usize>,
    pub source_all_streams: bool,
    search_ticket: InteractionTicket,
    searching: Option<SearchTarget>,
    content_index_ticket: InteractionTicket,
    indexing_content: Option<Arc<[u8]>>,
    pub collapsed: BTreeSet<usize>,
    pub rows: Vec<(usize, usize)>,
    pub object_rows: Vec<ObjectId>,
    pub hidden_review: HiddenReview,
    hidden_review_revision: u64,
    pub report_rows: Vec<usize>,
    pub query: String,
    pub jump: Option<usize>,
    pub jump_revision: u64,
    pub revision: u64,
    pub report: Option<ReportView>,
    result_config: Option<Box<Config>>,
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
            window_size: Size::new(1500.0, 900.0),
            device_scale: 1.0,
            colors: false,
            geometry_only: false,
            bounds: false,
            invisible: false,
            visible_pick: true,
            pick_ticket: InteractionTicket::default(),
            hidden: Vec::new(),
            hidden_scanned: false,
            pending_hidden: None,
            config: ConfigEditor::new(),
            config_query: String::new(),
            open_path: String::new(),
            save_path: String::new(),
            settings_path: String::new(),
            report_path: String::new(),
            page_input: String::new(),
            show_config: true,
            show_inspector: true,
            status: "Open a PDF to inspect it".to_owned(),
            busy: false,
            rendering: None,
            rendered: None,
            render_errors: RenderErrors::default(),
            tab: Tab::Paint,
            selection: None,
            object: None,
            object_history: std::array::from_fn(|_| ObjectHistory::default()),
            object_ticket: InteractionTicket::default(),
            object_error: None,
            details: None,
            object_detail: ObjectDetail::Fields,
            detail_ticket: InteractionTicket::default(),
            payload_tool: PayloadTool::Browse,
            hex_columns: HexColumns::Eight,
            payload_query: String::new(),
            payload_offset: String::new(),
            payload_path: String::new(),
            payload_jump_revision: 0,
            content: None,
            source_occurrences: Vec::new(),
            source_all_streams: false,
            search_ticket: InteractionTicket::default(),
            searching: None,
            content_index_ticket: InteractionTicket::default(),
            indexing_content: None,
            collapsed: BTreeSet::new(),
            rows: Vec::new(),
            object_rows: Vec::new(),
            hidden_review: HiddenReview::default(),
            hidden_review_revision: 0,
            report_rows: Vec::new(),
            query: String::new(),
            jump: None,
            jump_revision: 0,
            revision: 0,
            report: None,
            result_config: None,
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
        self.cancel_detail_request();
        self.supersede_selection();
        self.cancel_content_index();
        self.cancel_render();
        self.status = format!("Opening {}…", path.display());
        self.busy = self.send(Request::Open(side, path));
    }

    pub fn optimize(&mut self) {
        if self.busy {
            return;
        }
        match self.config.config() {
            Ok(config) => {
                self.cancel_detail_request();
                self.supersede_selection();
                self.cancel_content_index();
                self.cancel_render();
                "Optimizing…".clone_into(&mut self.status);
                self.busy = self.send(Request::Optimize(Box::new(config)));
            }
            Err(error) => self.status = error,
        }
    }

    /// The after document is immutable until a successful replacement. Draft
    /// settings can change even while its optimization is running.
    pub fn result_config_status(&self) -> Option<&'static str> {
        self.docs[Side::After.index()].as_ref()?;
        Some(match &self.result_config {
            Some(config) if self.config.matches(config) => "After: current optimizer settings",
            Some(_) => "After: previous optimizer settings · optimize again to apply edits",
            None => "After: external PDF · optimizer settings unknown",
        })
    }

    pub fn can_restore_result_config(&self) -> bool {
        self.result_config
            .as_ref()
            .is_some_and(|config| !self.config.matches(config))
    }

    pub fn restore_result_config(&mut self) {
        if let Some(config) = &self.result_config {
            self.config.replace(config.as_ref().clone());
        }
    }

    pub fn save(&mut self) {
        if !self.busy && !self.save_path.trim().is_empty() {
            "Saving optimized document…".clone_into(&mut self.status);
            self.busy = self.send(Request::Save(PathBuf::from(&self.save_path)));
        }
    }

    pub fn load_settings(&mut self) {
        if self.busy || self.settings_path.trim().is_empty() {
            return;
        }
        let path = PathBuf::from(&self.settings_path);
        self.status = format!("Loading settings from {}…", path.display());
        self.busy = self.send(Request::LoadSettings(path, self.config.revision()));
    }

    pub const fn has_result_config(&self) -> bool {
        self.result_config.is_some()
    }

    pub fn save_settings(&mut self, result: bool) {
        if self.busy || self.settings_path.trim().is_empty() {
            return;
        }
        let config = if result {
            self.result_config
                .as_deref()
                .cloned()
                .ok_or_else(|| "No generated result settings".to_owned())
        } else {
            self.config.config()
        };
        match config {
            Ok(config) => {
                let path = PathBuf::from(&self.settings_path);
                self.status = format!("Saving settings to {}…", path.display());
                self.busy = self.send(Request::SaveSettings(path, Box::new(config)));
            }
            Err(error) => self.status = error,
        }
    }

    pub fn save_report(&mut self) {
        if self.busy || self.report_path.trim().is_empty() {
            return;
        }
        let Some(report) = &self.report else {
            return;
        };
        let path = PathBuf::from(&self.report_path);
        let lines = report.json.clone();
        self.status = format!("Saving complete report to {}…", path.display());
        self.busy = self.send(Request::SaveReport(path, lines));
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
            self.cancel_render();
            self.mode = mode;
            self.difference = None;
            self.rendered = None;
            self.schedule();
        }
    }

    pub const fn render_pending(&self) -> bool {
        self.rendering.is_some()
    }

    pub fn render_errors(&self) -> Option<&RenderErrors> {
        (!self.busy && !self.render_pending() && !self.render_errors.is_empty())
            .then_some(&self.render_errors)
    }

    pub fn retry_render(&mut self) {
        if self.render_errors().is_some() {
            self.rendered = None;
            self.schedule();
        }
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

    pub fn set_geometry_only(&mut self, enabled: bool) {
        if enabled != self.geometry_only {
            self.geometry_only = enabled;
            self.supersede_selection();
            self.schedule();
        }
    }

    fn tile_requests(&self) -> [Vec<tiles::TileKey>; 2] {
        if self.geometry_only && self.mode != ComparisonMode::Difference {
            return [Vec::new(), Vec::new()];
        }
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

    fn cancel_render(&self) {
        if let Some((_, ticket)) = &self.rendering {
            ticket.cancel();
        }
    }

    pub fn schedule(&mut self) {
        if self.busy || self.count() == 0 {
            return;
        }
        let key = RenderKey {
            page: self.page,
            difference: self.mode == ComparisonMode::Difference,
            tiles: self.tile_requests(),
        };
        if let Some((pending, ticket)) = &self.rendering {
            // Keep overlapping work useful while panning. A different page,
            // sampling mode or disjoint viewport no longer needs those tiles.
            if pending != &key
                && (pending.page != key.page
                    || pending.difference != key.difference
                    || !pending
                        .tiles
                        .iter()
                        .zip(&key.tiles)
                        .any(|(old, new)| old.iter().any(|tile| new.contains(tile))))
            {
                ticket.cancel();
            }
            // One outstanding request. Its terminal reply coalesces all
            // intermediate camera updates into the latest viewport.
            return;
        }
        if self.rendered.as_ref() != Some(&key) {
            let ticket = InteractionTicket::default();
            if self.send(Request::Render(key.clone(), ticket.clone())) {
                self.rendering = Some((key, ticket));
            }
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
            self.invalidate_page();
            self.schedule();
        }
    }

    pub fn set_side(&mut self, side: Side) {
        if self.active != side {
            self.active = side;
            self.clear_selection();
            self.refresh();
            if self.tab == Tab::Objects {
                self.restore_object();
            }
            if self.tab == Tab::Content {
                self.browse_content(0);
            }
            self.schedule();
        }
    }

    /// Any newer explicit selection supersedes asynchronous paint and
    /// hidden-source reveals, regardless of which inspector tab is active.
    fn supersede_selection(&mut self) {
        self.cancel_byte_search();
        self.pick_ticket.supersede();
        if self.pending_hidden.take().is_some() {
            self.cancel_content_index();
        }
    }

    fn clear_page_selection(&mut self) {
        self.supersede_selection();
        self.cancel_content_index();
        self.selection = None;
        self.content = None;
        self.source_occurrences.clear();
        self.collapsed.clear();
        self.jump = None;
    }

    pub const fn resize_window(&mut self, size: Size) {
        self.window_size = size;
    }

    /// Keep a full-height inspector usable when the canvas and two sidebars
    /// cannot comfortably coexist. Paint remains the return to the workspace.
    pub fn compact_inspection(&self) -> bool {
        self.show_inspector
            && self.tab != Tab::Paint
            && (self.window_size.width < 1120.0 || self.window_size.height < 680.0)
    }

    pub fn resize_inspector(&mut self, size: Size) {
        let columns = HexColumns::for_width(size.width);
        if columns == self.hex_columns {
            return;
        }
        self.hex_columns = columns;
        if let Some(content) = &mut self.content {
            content.set_columns(columns);
            if self.tab == Tab::Content {
                self.jump = content.jump();
                self.jump_revision = self.jump_revision.wrapping_add(1);
            }
        }
        if let ObjectDetail::Payload(_, content) = &mut self.object_detail {
            content.set_columns(columns);
            self.payload_jump_revision = self.payload_jump_revision.wrapping_add(1);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn close_object_detail(&mut self) {
        self.cancel_byte_search();
        if !matches!(self.object_detail, ObjectDetail::Fields) {
            self.detail_ticket.supersede();
            self.object_detail = ObjectDetail::Fields;
            self.payload_tool = PayloadTool::Browse;
            self.payload_query.clear();
            self.payload_offset.clear();
            self.payload_path.clear();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn cancel_detail_request(&mut self) {
        if matches!(
            self.object_detail,
            ObjectDetail::LoadingBacklinks | ObjectDetail::LoadingPayload(_)
        ) {
            self.close_object_detail();
        }
    }

    pub fn object_paint_uses(&self) -> &[usize] {
        self.object
            .and_then(|object| {
                self.pages[self.active.index()]
                    .as_ref()
                    .map(|page| page.inspection.object_nodes(object))
            })
            .unwrap_or_default()
    }

    pub fn show_object_paint_uses(&mut self) {
        if self.tab != Tab::Objects || self.object.is_none() {
            return;
        }
        self.close_object_detail();
        self.object_detail = ObjectDetail::PaintUses;
        self.revision = self.revision.wrapping_add(1);
    }

    /// The row may have been produced for an earlier page or object. Check
    /// the exact snapshot and membership before navigating.
    pub fn reveal_object_paint_use(
        &mut self,
        side: Side,
        inspection: &crate::source_paints::IndexedPage,
        object: ObjectId,
        id: usize,
    ) {
        if self.tab == Tab::Objects
            && matches!(self.object_detail, ObjectDetail::PaintUses)
            && self.active == side
            && self.object == Some(object)
            && self.pages[side.index()]
                .as_ref()
                .is_some_and(|page| std::ptr::eq(page.inspection.as_ref(), inspection))
            && self.object_paint_uses().binary_search(&id).is_ok()
        {
            self.close_object_detail();
            self.select_paint(id, true);
            self.focus_selection();
        }
    }

    pub fn show_backlinks(&mut self) {
        let Some(id) = self.object.filter(|_| self.tab == Tab::Objects) else {
            return;
        };
        self.cancel_byte_search();
        self.detail_ticket.supersede();
        self.object_detail = ObjectDetail::LoadingBacklinks;
        if !self.send(Request::Backlinks(
            self.detail_ticket.clone(),
            self.active,
            id,
        )) {
            self.object_detail = ObjectDetail::BacklinksFailed(self.status.clone());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn show_payload(&mut self, encoding: StreamEncoding) {
        let Some(id) = self.object.filter(|_| self.tab == Tab::Objects) else {
            return;
        };
        if !self
            .details
            .as_ref()
            .is_some_and(|detail| detail.id == id && detail.encoded_bytes.is_some())
        {
            return;
        }
        self.cancel_byte_search();
        self.detail_ticket.supersede();
        self.object_detail = ObjectDetail::LoadingPayload(encoding);
        self.payload_offset.clear();
        let kind = match encoding {
            StreamEncoding::Encoded => "encoded",
            StreamEncoding::Decoded => "decoded",
        };
        let suffix = format!("object-{}-{}.{kind}.bin", id.number(), id.generation());
        self.payload_path = self.docs[self.active.index()]
            .as_ref()
            .and_then(|document| document.path.as_ref())
            .map_or_else(
                || suffix.clone(),
                |path| path.with_extension(&suffix).to_string_lossy().into_owned(),
            );
        if !self.send(Request::Payload(
            self.detail_ticket.clone(),
            self.active,
            id,
            encoding,
        )) {
            self.object_detail = ObjectDetail::PayloadFailed(encoding, self.status.clone());
        }
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn set_payload_query(&mut self, query: String) {
        if query != self.payload_query {
            self.cancel_byte_search();
            self.payload_query = query;
        }
    }

    pub fn find_payload(&mut self, direction: SearchDirection) {
        let ObjectDetail::Payload(_, content) = &self.object_detail else {
            return;
        };
        let request = content.search_request(0, self.payload_query.clone(), direction);
        self.start_byte_search(SearchTarget::Payload, request);
    }

    pub fn jump_payload_offset(&mut self) {
        self.cancel_byte_search();
        let ObjectDetail::Payload(_, content) = &mut self.object_detail else {
            return;
        };
        match content.select_offset(&self.payload_offset) {
            Ok(()) => {
                self.payload_jump_revision = self.payload_jump_revision.wrapping_add(1);
                self.revision = self.revision.wrapping_add(1);
            }
            Err(error) => error.clone_into(&mut self.status),
        }
    }

    pub fn save_payload(&mut self) {
        if self.busy || self.payload_path.trim().is_empty() {
            return;
        }
        let ObjectDetail::Payload(_, content) = &self.object_detail else {
            return;
        };
        let path = PathBuf::from(&self.payload_path);
        let bytes = content.bytes.clone();
        self.status = format!("Saving stream payload to {}…", path.display());
        self.busy = self.send(Request::SavePayload(path, bytes));
    }

    pub fn select_payload_row(&mut self, row: usize) {
        self.cancel_byte_search();
        if let ObjectDetail::Payload(_, content) = &mut self.object_detail
            && let Some(span) = content.range(row)
        {
            content.select_span(span);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn clear_object_selection(&mut self) {
        self.close_object_detail();
        self.object_ticket.supersede();
        self.object = None;
        self.details = None;
        self.object_error = None;
    }

    fn clear_selection(&mut self) {
        self.clear_page_selection();
        self.clear_object_selection();
    }

    pub fn refresh(&mut self) {
        self.rows.clear();
        self.object_rows.clear();
        self.hidden_review.rows.clear();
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
            let reference_query = query.to_ascii_uppercase();
            self.object_rows
                .extend(doc.objects.iter().copied().filter(|id| {
                    reference_query.is_empty() || object_name(*id).contains(&reference_query)
                }));
        }
        if self.tab == Tab::Hidden {
            self.hidden_review
                .refresh(&self.hidden, self.config.hidden_policy(), query);
            self.hidden_review_revision = self.config.revision();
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
        self.cancel_content_index();
        self.cancel_detail_request();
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
        // A selected COS object is independent of page paint selection.
        if reveal {
            let mut rows_changed = changed_tab || !self.query.is_empty() || self.rows.is_empty();
            while let Some(p) = parent {
                rows_changed |= self.collapsed.remove(&p);
                parent = page.inspection.nodes[p].parent;
            }
            self.query.clear();
            if rows_changed {
                self.refresh();
            }
            self.jump = self.rows.binary_search_by_key(&id, |(row, _)| *row).ok();
            self.jump_revision = self.jump_revision.wrapping_add(1);
        } else if changed_tab {
            self.query.clear();
            self.refresh();
        }
    }

    pub fn select_object(&mut self, id: ObjectId) {
        self.object_history[self.active.index()].visit(id);
        self.display_object(id, true);
    }

    pub fn select_object_row(&mut self, id: ObjectId) {
        self.object_history[self.active.index()].visit(id);
        self.display_object(id, false);
    }

    pub const fn can_previous_object(&self) -> bool {
        self.object_history[self.active.index()].can_back()
    }

    pub const fn can_next_object(&self) -> bool {
        self.object_history[self.active.index()].can_forward()
    }

    pub fn previous_object(&mut self) {
        let history = &mut self.object_history[self.active.index()];
        if history.can_back() {
            history.cursor -= 1;
            self.restore_object();
        }
    }

    pub fn next_object(&mut self) {
        let history = &mut self.object_history[self.active.index()];
        if history.can_forward() {
            history.cursor += 1;
            self.restore_object();
        }
    }

    fn restore_object(&mut self) {
        if let Some(id) = self.object_history[self.active.index()].current() {
            self.display_object(id, true);
        }
    }

    fn display_object(&mut self, id: ObjectId, reveal: bool) {
        self.close_object_detail();
        self.supersede_selection();
        self.cancel_content_index();
        self.tab = Tab::Objects;
        self.object = Some(id);
        self.details = None;
        self.object_error = None;
        self.object_ticket.supersede();
        if reveal {
            self.query.clear();
        }
        self.refresh();
        self.jump = if reveal {
            self.object_rows.iter().position(|row| *row == id)
        } else {
            None
        };
        if reveal {
            self.jump_revision = self.jump_revision.wrapping_add(1);
        }
        if !self.send(Request::Object(self.object_ticket.clone(), self.active, id)) {
            self.object_error = Some(self.status.clone());
        }
    }

    pub fn set_tab(&mut self, tab: Tab) {
        self.supersede_selection();
        if tab != Tab::Objects {
            self.cancel_detail_request();
        }
        if tab != Tab::Content {
            self.cancel_content_index();
        }
        self.tab = tab;
        self.query.clear();
        self.jump = None;
        self.refresh();
        if tab == Tab::Objects && self.object.is_none() {
            self.restore_object();
        } else if tab == Tab::Content && self.content.is_some() {
            self.update_source_occurrences(self.selection);
        }
    }

    fn cancel_content_index(&mut self) {
        if self.indexing_content.take().is_some() {
            self.content_index_ticket.supersede();
        }
    }

    pub const fn content_index_pending(&self) -> bool {
        self.indexing_content.is_some()
    }

    fn request_content_index(&mut self, content: InspectionContent) -> bool {
        if self
            .indexing_content
            .as_ref()
            .is_some_and(|bytes| Arc::ptr_eq(bytes, content.bytes()))
        {
            return true;
        }
        self.cancel_content_index();
        let bytes = content.bytes().clone();
        if self.send(Request::IndexContent(
            self.content_index_ticket.clone(),
            content,
        )) {
            self.indexing_content = Some(bytes);
            true
        } else {
            false
        }
    }

    pub fn retry_content_index(&mut self) {
        let Some(view) = &self.content else {
            return;
        };
        let Some(content) = self.pages[self.active.index()]
            .as_ref()
            .and_then(|page| page.inspection.contents.get(view.stream))
            .filter(|content| Arc::ptr_eq(&view.bytes, content.bytes()))
            .cloned()
        else {
            return;
        };
        if let Some(index) = content.cached_instruction_index() {
            self.attach_content_index(index);
        } else {
            self.request_content_index(content);
        }
    }

    fn attach_content_index(&mut self, index: Arc<InstructionIndex>) {
        if let Some(view) = &mut self.content {
            view.attach_index(index);
            self.jump = view.jump();
            self.jump_revision = self.jump_revision.wrapping_add(1);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn receive_content_index(
        &mut self,
        ticket: &InteractionTicket,
        bytes: &Arc<[u8]>,
        index: Arc<InstructionIndex>,
    ) {
        if !ticket.is_current()
            || !self
                .indexing_content
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, bytes))
        {
            return;
        }
        self.indexing_content = None;
        if self.pending_hidden.is_some() {
            self.apply_hidden_reveal();
        } else if self.tab == Tab::Content
            && self
                .content
                .as_ref()
                .is_some_and(|view| Arc::ptr_eq(&view.bytes, bytes))
        {
            self.attach_content_index(index);
        }
    }

    pub fn show_content(&mut self, stream: usize, span: Option<std::ops::Range<usize>>) {
        let Some(content) = self.pages[self.active.index()]
            .as_ref()
            .and_then(|page| page.inspection.contents.get(stream))
            .cloned()
        else {
            return;
        };
        let previous = self.selection;
        self.set_tab(Tab::Content);
        let index = content.cached_instruction_index();
        let missing = index.is_none();
        self.content = Some(ContentView::new(
            stream,
            content.bytes().clone(),
            index,
            span,
        ));
        if missing {
            self.request_content_index(content);
        } else {
            self.cancel_content_index();
        }
        if let Some(content) = &mut self.content {
            content.set_columns(self.hex_columns);
        }
        self.update_source_occurrences(previous);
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
        let hex = self.content.as_ref().is_some_and(ContentView::prefers_hex);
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
            content.set_hex(hex);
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

    pub fn set_source_query(&mut self, query: String) {
        if query != self.query {
            self.cancel_byte_search();
            self.query = query;
        }
    }

    pub fn set_source_all_streams(&mut self, all: bool) {
        if self.source_all_streams != all {
            self.cancel_byte_search();
            self.source_all_streams = all;
        }
    }

    pub fn find_content(&mut self, direction: SearchDirection) {
        let Some(content) = &self.content else {
            return;
        };
        let request = content.search_request(content.stream, self.query.clone(), direction);
        let request = if self.source_all_streams {
            let Some(request) = self.pages[self.active.index()]
                .as_ref()
                .and_then(|page| request.across_page(&page.inspection.contents))
            else {
                "Current source snapshot is no longer available".clone_into(&mut self.status);
                return;
            };
            request
        } else {
            request
        };
        self.start_byte_search(SearchTarget::Source, request);
    }

    fn start_byte_search(&mut self, target: SearchTarget, request: ByteSearch) {
        self.supersede_selection();
        self.search_ticket.supersede();
        if self.send(Request::Search(self.search_ticket.clone(), target, request)) {
            self.searching = Some(target);
        }
    }

    pub const fn byte_search_pending(&self) -> bool {
        self.searching.is_some()
    }

    pub fn cancel_byte_search(&mut self) {
        if self.searching.take().is_some() {
            self.search_ticket.supersede();
        }
    }

    fn receive_byte_search(
        &mut self,
        ticket: &InteractionTicket,
        target: SearchTarget,
        search: &ByteSearch,
        result: Result<Option<ByteMatch>, &'static str>,
    ) {
        if !ticket.is_current() || self.searching != Some(target) {
            return;
        }
        self.searching = None;
        let matches = match target {
            SearchTarget::Source => {
                self.tab == Tab::Content
                    && self.query == search.query
                    && self.content.as_ref().is_some_and(|content| {
                        search.origin_matches(content.stream, &content.bytes)
                    })
            }
            SearchTarget::Payload => {
                self.tab == Tab::Objects
                    && self.payload_query == search.query
                    && matches!(&self.object_detail, ObjectDetail::Payload(_, content)
                    if search.origin_matches(0, &content.bytes))
            }
        };
        if !matches {
            return;
        }
        match result {
            Ok(Some(hit)) => self.apply_byte_match(target, search, hit),
            Ok(None) => match target {
                SearchTarget::Source if self.source_all_streams => {
                    "No matching bytes in this page's decoded streams".clone_into(&mut self.status);
                }
                SearchTarget::Source => {
                    "No matching bytes in this decoded stream".clone_into(&mut self.status);
                }
                SearchTarget::Payload => {
                    "No matching bytes in this stream representation".clone_into(&mut self.status);
                }
            },
            Err(error) => error.clone_into(&mut self.status),
        }
    }

    fn apply_byte_match(&mut self, target: SearchTarget, search: &ByteSearch, hit: ByteMatch) {
        let label = match target {
            SearchTarget::Source if self.source_all_streams => {
                format!("Source stream {}", hit.stream + 1)
            }
            SearchTarget::Source => "Source".to_owned(),
            SearchTarget::Payload => "Payload".to_owned(),
        };
        self.status = format!(
            "{label} match at 0x{:08x} · {} bytes",
            hit.span.start,
            hit.span.len()
        );
        match target {
            SearchTarget::Source => {
                if self
                    .content
                    .as_ref()
                    .is_some_and(|content| content.stream != hit.stream)
                {
                    if !self.pages[self.active.index()]
                        .as_ref()
                        .and_then(|page| page.inspection.contents.get(hit.stream))
                        .is_some_and(|content| search.stream_matches(hit.stream, content.bytes()))
                    {
                        return;
                    }
                    let hex = self.content.as_ref().is_some_and(ContentView::prefers_hex);
                    self.show_content(hit.stream, Some(hit.span.clone()));
                    search.query.clone_into(&mut self.query);
                    if hex {
                        self.content_hex(true);
                    }
                }
                self.select_content_span(hit.span, true);
                self.jump = self.content.as_ref().and_then(ContentView::jump);
                self.jump_revision = self.jump_revision.wrapping_add(1);
            }
            SearchTarget::Payload => {
                if let ObjectDetail::Payload(_, content) = &mut self.object_detail {
                    content.select_span(hit.span);
                    self.payload_jump_revision = self.payload_jump_revision.wrapping_add(1);
                    self.revision = self.revision.wrapping_add(1);
                }
            }
        }
    }

    fn select_content_span(&mut self, span: std::ops::Range<usize>, reveal_exact: bool) {
        self.supersede_selection();
        let Some(content) = &mut self.content else {
            return;
        };
        if reveal_exact {
            content.select_match(&self.query, span);
        } else {
            if content.hex() {
                content.set_hex(true);
            }
            content.selected = Some(span);
        }
        self.update_source_occurrences(None);
        self.revision = self.revision.wrapping_add(1);
    }

    fn update_source_occurrences(&mut self, preferred: Option<usize>) {
        self.source_occurrences = self
            .content
            .as_ref()
            .and_then(|content| {
                let page = self.pages[self.active.index()].as_ref()?;
                let span = content.selected.as_ref()?;
                let stream = page.inspection.contents.get(content.stream)?;
                Arc::ptr_eq(stream.bytes(), &content.bytes)
                    .then(|| page.inspection.matching_paints(content.stream, span))
            })
            .unwrap_or_default();
        self.selection = preferred
            .filter(|id| self.source_occurrences.binary_search(id).is_ok())
            .or_else(|| self.source_occurrences.first().copied());
    }

    pub fn source_occurrence(&self) -> (usize, usize) {
        let current = self
            .selection
            .and_then(|id| self.source_occurrences.binary_search(&id).ok())
            .map_or(0, |index| index + 1);
        (current, self.source_occurrences.len())
    }

    pub fn cycle_source_occurrence(&mut self, direction: SearchDirection) {
        if self.tab != Tab::Content || self.source_occurrences.is_empty() {
            return;
        }
        let (current, count) = self.source_occurrence();
        let index = match direction {
            SearchDirection::Forward => current % count,
            SearchDirection::Backward => {
                if current <= 1 {
                    count - 1
                } else {
                    current - 2
                }
            }
        };
        self.supersede_selection();
        self.selection = Some(self.source_occurrences[index]);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Configuration changes originate in either sidebar, including imports
    /// and preset restoration. Refresh policy-derived rows before drawing.
    pub fn sync_hidden_review(&mut self) {
        if self.tab == Tab::Hidden && self.hidden_review_revision != self.config.revision() {
            self.refresh();
        }
    }

    pub fn set_hidden_filter(&mut self, filter: HiddenFilter) {
        self.hidden_review.filter = filter;
        self.refresh();
    }

    pub fn override_shown_hidden(&mut self, action: Option<HiddenTextAction>, generation: u64) {
        if self.tab != Tab::Hidden {
            return;
        }
        // A delayed button event must never apply a previously displayed
        // count to a newly filtered set or a replacement document.
        if self.hidden_review.generation != generation
            || self.hidden_review_revision != self.config.revision()
        {
            self.sync_hidden_review();
            "Hidden-text selection changed; review the current rows and apply again"
                .clone_into(&mut self.status);
            return;
        }
        let findings = &self.hidden;
        self.config.override_actions(
            self.hidden_review
                .rows
                .iter()
                .filter_map(|&index| findings.get(index).map(|finding| finding.id.as_str())),
            action,
        );
        self.refresh();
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
        // Share the exact untyped instruction index with the source pane.
        // Optimizer ordinals exclude inline images, unlike source rows.
        let mut location = None;
        for (stream, content) in page.inspection.contents.iter().enumerate() {
            if content.source.kind != hayro::hayro_interpret::ContentKind::Page {
                continue;
            }
            let Some(index) = content.cached_instruction_index() else {
                if !self.request_content_index(content.clone()) {
                    self.pending_hidden = None;
                }
                return;
            };
            if let Some(span) = index.non_inline_span(finding.operator_index) {
                location = Some((stream, span));
                break;
            }
        }
        self.pending_hidden = None;
        let Some((stream, span)) = location else {
            "The hidden-text source location could not be resolved".clone_into(&mut self.status);
            return;
        };
        let found = page
            .inspection
            .matching_paints(stream, &span)
            .into_iter()
            .find(|&id| {
                let node = &page.inspection.nodes[id];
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
                self.cancel_detail_request();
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
                if !page.inspection.extent.contains(point) {
                    self.selection = None;
                    return;
                }
                let difference = self.mode == ComparisonMode::Difference;
                let invisible = !difference && self.invisible;
                if self.visible_pick && !invisible && (difference || !self.geometry_only) {
                    // A loaded inspection is not evidence that a raster was
                    // displayed. Do not select a paint through a blank tile
                    // while a new viewport or comparison is being rendered.
                    if difference && self.difference.is_none() {
                        return;
                    }
                    let Some((tile, _)) = page
                        .tiles
                        .iter()
                        .find(|(key, _)| key.rect().contains(point))
                    else {
                        return;
                    };
                    let tile = *tile;
                    self.send(Request::Pick(PickRequest {
                        ticket: self.pick_ticket.clone(),
                        side,
                        tile,
                        sampling_extent: page.sampling_extent,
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

    pub fn selected_bounds(&self) -> Option<Rect> {
        self.pages[self.active.index()]
            .as_ref()?
            .inspection
            .nodes
            .get(self.selection?)?
            .bounds
            .filter(Rect::is_finite)
    }

    pub fn focus_selection(&mut self) {
        if let (Some(bounds), Some(pane)) = (self.selected_bounds(), self.pane(self.active)) {
            let extent = self.extent();
            if self.camera.focus(bounds, pane, extent) {
                self.schedule();
            }
        }
    }

    pub fn zoom(&mut self, factor: f64) {
        if let Some(pane) = self.pane(self.active) {
            self.camera.zoom_at(factor, pane.rect.center(), pane);
            self.schedule();
        }
    }

    fn invalidate_page(&mut self) {
        self.cancel_render();
        self.pages = [None, None];
        self.difference = None;
        self.rendered = None;
        self.render_errors = RenderErrors::default();
        self.clear_page_selection();
        self.refresh();
    }

    fn invalidate(&mut self) {
        self.clear_object_selection();
        self.invalidate_page();
        if self.tab == Tab::Objects {
            self.restore_object();
        }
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
            self.object_history = std::array::from_fn(|_| ObjectHistory::default());
            self.docs[1] = None;
            self.hidden.clear();
            self.hidden_scanned = false;
            self.config.clear_overrides();
            self.page = 0;
            let suggested_path = |extension: &str| {
                info.path.as_ref().map_or_else(String::new, |path| {
                    path.with_extension(extension)
                        .to_string_lossy()
                        .into_owned()
                })
            };
            self.save_path = suggested_path("optimized.pdf");
            self.settings_path = suggested_path("settings.json");
            self.report_path = suggested_path("report.json");
            self.camera = Camera::default();
        }
        if let Some(path) = &info.path {
            self.open_path = path.to_string_lossy().into_owned();
        }
        self.object_history[side.index()] = ObjectHistory::default();
        self.docs[side.index()] = Some(info);
        self.active = side;
        self.clamp_page();
        self.report = None;
        self.result_config = None;
        self.status = format!("Opened {side:?}");
        self.invalidate();
        if side == Side::Before
            && let Some(path) = self.initial_after.take()
        {
            self.open(Side::After, path);
        }
    }

    fn finish_render(&mut self, key: &RenderKey) -> bool {
        self.rendering
            .as_ref()
            .is_some_and(|(pending, _)| pending == key)
            && self
                .rendering
                .take()
                .is_some_and(|(_, ticket)| ticket.is_current())
    }

    fn receive_render(&mut self, key: RenderKey, result: crate::worker::RenderResult) {
        if !self.finish_render(&key) {
            return;
        }
        let crate::worker::RenderResult {
            pages,
            difference,
            errors,
        } = result;
        if key.page == self.page {
            let active = self.active.index();
            let changed = match (&self.pages[active], &pages[active]) {
                (Some(old), Some(new)) => !std::sync::Arc::ptr_eq(&old.inspection, &new.inspection),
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
            self.render_errors = errors;
            if changed {
                if self.content.is_some() {
                    self.cancel_byte_search();
                    self.cancel_content_index();
                    self.content = None;
                    self.source_occurrences.clear();
                    self.selection = None;
                }
                self.refresh();
            }
            // Resolve an explicit hidden-source reveal before any
            // automatic source-tab initialization can supersede it.
            self.apply_hidden_reveal();
            if self.pending_hidden.is_none() && self.tab == Tab::Content && self.content.is_none() {
                self.browse_content(0);
            }
        }
    }

    fn current_object_reply(&self, ticket: &InteractionTicket, side: Side, id: ObjectId) -> bool {
        ticket.is_current() && side == self.active && Some(id) == self.object
    }

    fn receive_payload(
        &mut self,
        ticket: &InteractionTicket,
        side: Side,
        id: ObjectId,
        encoding: StreamEncoding,
        result: Result<Arc<[u8]>, String>,
    ) {
        if self.current_object_reply(ticket, side, id) {
            self.object_detail = match result {
                Ok(bytes) => {
                    let mut content = ContentView::binary(id, bytes);
                    content.set_columns(self.hex_columns);
                    ObjectDetail::Payload(encoding, content)
                }
                Err(error) => ObjectDetail::PayloadFailed(encoding, error),
            };
            self.payload_jump_revision = self.payload_jump_revision.wrapping_add(1);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn receive(&mut self, reply: Reply) {
        match reply {
            Reply::Opened(side, info) => self.opened(side, info),
            Reply::Optimized(info, config, report) => {
                self.busy = false;
                self.object_history[Side::After.index()] = ObjectHistory::default();
                self.docs[1] = Some(info);
                self.result_config = Some(config);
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
            Reply::Rendered(key, result) => self.receive_render(key, *result),
            Reply::RenderCancelled(key) => {
                self.finish_render(&key);
            }
            Reply::Object(ticket, side, id, result) => {
                if self.current_object_reply(&ticket, side, id) {
                    match result {
                        Ok(details) => self.details = Some(details),
                        Err(error) => self.object_error = Some(error),
                    }
                }
            }
            Reply::Backlinks(ticket, side, id, result) => {
                if self.current_object_reply(&ticket, side, id) {
                    self.object_detail = match result {
                        Ok(backlinks) => ObjectDetail::Backlinks(backlinks),
                        Err(error) => ObjectDetail::BacklinksFailed(error),
                    };
                    self.revision = self.revision.wrapping_add(1);
                }
            }
            Reply::Payload(ticket, side, id, encoding, result) => {
                self.receive_payload(&ticket, side, id, encoding, result);
            }
            Reply::ContentIndexed(ticket, bytes, index) => {
                self.receive_content_index(&ticket, &bytes, index);
            }
            Reply::SearchCompleted(ticket, target, search, result) => {
                self.receive_byte_search(&ticket, target, &search, result);
            }
            Reply::Picked(ticket, side, page, result) => {
                if ticket.is_current() && side == self.active && page == self.page {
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
            Reply::SettingsLoaded(path, revision, config) => {
                self.busy = false;
                if revision == self.config.revision() {
                    self.config.replace(*config);
                    self.status = format!("Loaded settings from {}", path.display());
                } else {
                    "Settings changed while loading; load again to replace the current draft"
                        .clone_into(&mut self.status);
                }
            }
            Reply::Failed(error) => {
                self.busy = false;
                self.status = error;
            }
        }
        self.schedule();
    }
}

pub enum ObjectDetail {
    Fields,
    PaintUses,
    LoadingBacklinks,
    Backlinks(Backlinks),
    BacklinksFailed(String),
    LoadingPayload(StreamEncoding),
    Payload(StreamEncoding, ContentView<ObjectId>),
    PayloadFailed(StreamEncoding, String),
}

impl ObjectDetail {
    pub const fn encoding(&self) -> Option<StreamEncoding> {
        match self {
            Self::LoadingPayload(encoding)
            | Self::Payload(encoding, _)
            | Self::PayloadFailed(encoding, _) => Some(*encoding),
            _ => None,
        }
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
        assert!(matches!(rx.try_recv()?, Request::Render(_, _)));
        assert!(
            matches!(rx.try_recv()?, Request::Save(path) if path == std::path::Path::new("export.pdf"))
        );
        Ok(())
    }

    #[test]
    fn result_settings_follow_the_completed_run_not_the_editable_draft()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs[0] = Some(document("original.pdf", 1));
        assert_eq!(state.result_config_status(), None);
        state.optimize();
        let Request::Optimize(config) = rx.try_recv()? else {
            return Err("expected optimizer request".into());
        };
        let original = config.as_ref().clone();
        state
            .config
            .boolean(("Preservation", "links"), !original.preservation.links);
        state.receive(Reply::Optimized(
            document("result.pdf", 1),
            config,
            Err("report unavailable".to_owned()),
        ));
        assert!(state.can_restore_result_config());
        assert_eq!(
            state.result_config_status(),
            Some("After: previous optimizer settings · optimize again to apply edits")
        );
        state.receive(Reply::Failed("another run failed".to_owned()));
        assert!(state.can_restore_result_config());
        state.restore_result_config();
        assert_eq!(state.config.config()?, original);
        assert!(!state.can_restore_result_config());
        state.config.number(
            ("Raster layout", "max_reconstructed_pixels"),
            "-1".to_owned(),
        );
        assert!(state.can_restore_result_config());
        state.restore_result_config();
        assert_eq!(state.config.config()?, original);
        state.receive(Reply::Opened(Side::After, document("external.pdf", 1)));
        assert_eq!(
            state.result_config_status(),
            Some("After: external PDF · optimizer settings unknown")
        );
        assert!(!state.can_restore_result_config());
        state.receive(Reply::Opened(Side::Before, document("new.pdf", 1)));
        assert_eq!(state.result_config_status(), None);
        Ok(())
    }

    #[test]
    fn hidden_review_filters_configured_actions_and_bulk_edits_only_displayed_findings()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::hidden_review::HiddenCounts;
        use pdf_redox::{HiddenTextCategory, HiddenTextMechanism};

        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let finding = |page, index, category, text: &str, suggested_action| HiddenTextFinding {
            id: format!("p{page}-o{index}"),
            page_number: page,
            operator_index: index,
            mechanism: HiddenTextMechanism::RenderingModeInvisible,
            category,
            suggested_action,
            text: text.to_owned(),
            raw_hex: String::new(),
            bounds: None,
            bounds_kind: None,
            confidence: 0.9,
            artifact: false,
        };
        state.hidden = vec![
            finding(
                1,
                0,
                HiddenTextCategory::LikelyRedactionLeak,
                "secret alpha",
                HiddenTextAction::Remove,
            ),
            finding(
                1,
                1,
                HiddenTextCategory::LikelyRedactionLeak,
                "secret beta",
                HiddenTextAction::Remove,
            ),
            finding(
                2,
                0,
                HiddenTextCategory::OcrOverlay,
                "searchable text",
                HiddenTextAction::Keep,
            ),
        ];
        state.set_tab(Tab::Hidden);
        assert_eq!(
            state.hidden_review.counts,
            HiddenCounts {
                keep: 3,
                remove: 0,
                overridden: 0,
                differs_from_recommendation: 2,
            }
        );
        state
            .config
            .category(HiddenTextCategory::LikelyRedactionLeak, true);
        state.sync_hidden_review();
        state.set_hidden_filter(HiddenFilter::Configured(HiddenTextAction::Remove));
        assert_eq!(state.hidden_review.rows, [0, 1]);
        let both_shown = state.hidden_review.generation;
        state.filter("alpha".to_owned());
        assert_eq!(state.hidden_review.rows, [0]);
        state.override_shown_hidden(Some(HiddenTextAction::Keep), both_shown);
        assert!(state.config.override_for("p1-o0").is_none());
        assert!(state.config.override_for("p1-o1").is_none());
        state.override_shown_hidden(Some(HiddenTextAction::Keep), state.hidden_review.generation);
        assert_eq!(state.hidden_review.rows, [] as [usize; 0]);
        assert_eq!(
            state.config.override_for("p1-o0"),
            Some(HiddenTextAction::Keep)
        );
        assert_eq!(state.config.override_for("p1-o1"), None);
        assert_eq!(state.config.override_for("p2-o0"), None);
        state.filter(String::new());
        state.set_hidden_filter(HiddenFilter::Overridden);
        assert_eq!(state.hidden_review.rows, [0]);
        assert_eq!(
            state.hidden_review.counts,
            HiddenCounts {
                keep: 2,
                remove: 1,
                overridden: 1,
                differs_from_recommendation: 1,
            }
        );
        state.override_shown_hidden(None, state.hidden_review.generation);
        assert_eq!(state.hidden_review.rows, [] as [usize; 0]);
        state.set_hidden_filter(HiddenFilter::Configured(HiddenTextAction::Keep));
        assert_eq!(state.hidden_review.rows, [2]);
        Ok(())
    }

    #[test]
    fn importing_settings_respects_edits_made_while_loading()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.settings_path = "preset.json".to_owned();
        state.load_settings();
        let Request::LoadSettings(path, revision) = rx.try_recv()? else {
            return Err("expected settings load".into());
        };
        assert_eq!(path, std::path::Path::new("preset.json"));
        state.config.number(
            ("Raster layout", "max_reconstructed_pixels"),
            "-1".to_owned(),
        );
        state.receive(Reply::SettingsLoaded(
            path.clone(),
            revision,
            Box::new(Config::print()),
        ));
        assert!(
            state.config.config().is_err(),
            "new draft must survive old import"
        );
        assert!(!state.busy);
        state.load_settings();
        let Request::LoadSettings(_, revision) = rx.try_recv()? else {
            return Err("expected second settings load".into());
        };
        state.receive(Reply::SettingsLoaded(
            path,
            revision,
            Box::new(Config::print()),
        ));
        assert_eq!(state.config.config()?, Config::print());
        assert!(!state.busy);
        Ok(())
    }

    #[test]
    fn exports_snapshot_the_requested_configuration_and_unfiltered_report()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.settings_path = "settings.json".to_owned();
        state.report_path = "report.json".to_owned();
        let original = Config::print();
        state.result_config = Some(Box::new(original.clone()));
        state.config.replace(Config::default());
        state.save_settings(true);
        let Request::SaveSettings(path, saved) = rx.try_recv()? else {
            return Err("expected result settings export".into());
        };
        assert_eq!(path, std::path::Path::new("settings.json"));
        assert_eq!(*saved, original);
        state.receive(Reply::Saved(path));
        state.save_settings(false);
        let Request::SaveSettings(path, saved) = rx.try_recv()? else {
            return Err("expected draft settings export".into());
        };
        assert_eq!(*saved, Config::default());
        state.receive(Reply::Saved(path));
        state.config.number(
            ("Raster layout", "max_reconstructed_pixels"),
            "-1".to_owned(),
        );
        state.save_settings(false);
        assert!(rx.try_recv().is_err());
        assert!(!state.busy);

        let fixture = crate::worker::tests::fixture()?;
        let (_, mut report) = pdf_redox::optimize_pdf(&fixture, &original)?;
        // These representative measured timings lose a ULP in the default
        // JSON parser; the exported report must preserve the original values.
        report
            .stage_timings_ms
            .insert("round-trip precision".to_owned(), 0.110_780_999_999_999_99);
        let view = ReportView::new(&report)?;
        let expected = view.json.clone();
        state.report = Some(view);
        state.set_tab(Tab::Report);
        state.filter("impossible report field xyz".to_owned());
        assert_eq!(state.report_rows, [] as [usize; 0]);
        state.save_report();
        let Request::SaveReport(path, lines) = rx.try_recv()? else {
            return Err("expected report export".into());
        };
        assert_eq!(path, std::path::Path::new("report.json"));
        assert_eq!(lines, expected);
        let serialized: serde_json::Value = serde_json::from_str(&lines.join("\n"))?;
        assert_eq!(serialized, serde_json::to_value(&report)?);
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
        let Request::Render(key, _) = rx.try_recv()? else {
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

    struct RenderFixture {
        _runtime: tokio::runtime::Runtime,
        state: State,
        rx: tokio::sync::mpsc::UnboundedReceiver<Request>,
    }

    fn render_fixture() -> Result<RenderFixture, Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.docs[0] = Some(document("original.pdf", 2));
        state.canvas_size = Size::new(1200.0, 800.0);
        state.status = "Opened Before".to_owned();
        state.schedule();
        Ok(RenderFixture {
            _runtime: runtime,
            state,
            rx,
        })
    }

    fn next_render(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Request>,
    ) -> Result<RenderKey, Box<dyn std::error::Error>> {
        match rx.try_recv()? {
            Request::Render(key, _) => Ok(key),
            _ => Err("expected render request".into()),
        }
    }

    fn empty_render_result() -> Box<crate::worker::RenderResult> {
        Box::new(crate::worker::RenderResult {
            pages: [None, None],
            difference: None,
            errors: RenderErrors::default(),
        })
    }

    #[test]
    fn geometry_mode_inspects_without_rasters_and_restores_registered_comparison()
    -> Result<(), Box<dyn std::error::Error>> {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let Request::Render(first, ticket) = rx.try_recv()? else {
            return Err("expected raster request".into());
        };
        assert_ne!(first.tiles[0], [] as [tiles::TileKey; 0]);
        state.set_geometry_only(true);
        assert!(!ticket.is_current());
        state.receive(Reply::RenderCancelled(first));
        let geometry = next_render(&mut rx)?;
        assert_eq!(geometry.tiles, [Vec::new(), Vec::new()]);
        state.receive(Reply::Rendered(geometry, empty_render_result()));
        state.zoom(2.0);
        assert!(rx.try_recv().is_err());
        state.go(1);
        let geometry = next_render(&mut rx)?;
        assert_eq!(geometry.page, 1);
        assert_eq!(geometry.tiles, [Vec::new(), Vec::new()]);
        state.receive(Reply::Rendered(geometry, empty_render_result()));
        state.docs[1] = Some(document("optimized.pdf", 2));
        state.set_mode(ComparisonMode::Difference);
        let difference = next_render(&mut rx)?;
        assert!(difference.difference);
        assert_ne!(difference.tiles[0], [] as [tiles::TileKey; 0]);
        assert_eq!(difference.tiles[0], difference.tiles[1]);
        state.receive(Reply::Rendered(difference, empty_render_result()));
        state.set_mode(ComparisonMode::Split);
        let geometry = next_render(&mut rx)?;
        assert_eq!(geometry.tiles, [Vec::new(), Vec::new()]);
        state.receive(Reply::Rendered(geometry, empty_render_result()));
        state.set_geometry_only(false);
        let raster = next_render(&mut rx)?;
        assert_ne!(raster.tiles[0], [] as [tiles::TileKey; 0]);
        assert_ne!(raster.tiles[1], [] as [tiles::TileKey; 0]);
        Ok(())
    }

    #[test]
    fn revisiting_a_page_during_another_render_reissues_the_lost_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let first = next_render(&mut rx)?;
        state.receive(Reply::Rendered(first.clone(), empty_render_result()));
        state.go(1);
        let second = next_render(&mut rx)?;
        assert_eq!(second.page, 1);
        state.go(0);
        state.receive(Reply::Rendered(second, empty_render_result()));
        let revisited = next_render(&mut rx)?;
        assert_eq!(revisited, first);
        Ok(())
    }

    #[test]
    fn obsolete_renders_cancel_and_coalesce_to_latest_view()
    -> Result<(), Box<dyn std::error::Error>> {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let Request::Render(first, ticket) = rx.try_recv()? else {
            return Err("expected render".into());
        };
        state.go(1);
        assert!(!ticket.is_current());
        state.go(0);
        state.go(1);
        assert!(rx.try_recv().is_err(), "only one render may be outstanding");
        state.receive(Reply::RenderCancelled(first));
        let Request::Render(latest, ticket) = rx.try_recv()? else {
            return Err("expected replacement render".into());
        };
        assert_eq!(latest.page, 1);
        assert!(ticket.is_current());
        state.set_mode(ComparisonMode::Difference);
        assert!(!ticket.is_current());
        state.receive(Reply::Rendered(latest, empty_render_result()));
        let Request::Render(comparison, current) = rx.try_recv()? else {
            return Err("expected registered render".into());
        };
        assert!(comparison.difference);
        assert!(current.is_current());
        state.receive(Reply::Rendered(comparison, empty_render_result()));
        assert!(!state.render_pending());
        Ok(())
    }

    #[test]
    fn overlapping_pan_keeps_useful_render_work() -> Result<(), Box<dyn std::error::Error>> {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let Request::Render(initial, _) = rx.try_recv()? else {
            return Err("expected render".into());
        };
        state.receive(Reply::Rendered(initial, empty_render_result()));
        state.camera.zoom = 8.0;
        state.schedule();
        let Request::Render(zoomed, ticket) = rx.try_recv()? else {
            return Err("expected zoomed render".into());
        };
        let tile = *zoomed.tiles[0].first().ok_or("no visible tile")?;
        let span = tile.rect().width();
        state.camera.pan.x += span / 2.0;
        state.schedule();
        assert!(ticket.is_current(), "overlapping tiles remain useful");
        assert!(rx.try_recv().is_err());
        state.camera.pan.x += 10_000.0;
        state.schedule();
        assert!(!ticket.is_current(), "disjoint view cancels old work");
        state.receive(Reply::RenderCancelled(zoomed));
        let Request::Render(latest, _) = rx.try_recv()? else {
            return Err("expected latest viewport".into());
        };
        assert_eq!(latest.tiles[0], [] as [tiles::TileKey; 0]);
        Ok(())
    }

    #[test]
    fn pending_render_status_tracks_current_page_and_restores_last_action()
    -> Result<(), Box<dyn std::error::Error>> {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let first = next_render(&mut rx)?;
        assert_eq!(state.display_status(), "Rendering page 1…");
        state.go(1);
        assert_eq!(state.display_status(), "Rendering page 2…");
        state.receive(Reply::Rendered(first, empty_render_result()));
        let second = next_render(&mut rx)?;
        assert_eq!(second.page, 1);
        state.receive(Reply::Rendered(second, empty_render_result()));
        assert_eq!(state.display_status(), "Opened Before");
        Ok(())
    }

    #[test]
    fn render_diagnostics_are_page_scoped_and_retryable() -> Result<(), Box<dyn std::error::Error>>
    {
        let RenderFixture {
            _runtime,
            mut state,
            mut rx,
        } = render_fixture()?;
        let first = next_render(&mut rx)?;
        let failed = || {
            Box::new(crate::worker::RenderResult {
                pages: [None, None],
                difference: None,
                errors: RenderErrors {
                    pages: [Some("invalid page dimensions".to_owned()), None],
                    comparison: None,
                },
            })
        };
        state.receive(Reply::Rendered(first.clone(), failed()));
        assert_eq!(
            state
                .render_errors()
                .and_then(|errors| errors.pages[0].as_deref()),
            Some("invalid page dimensions")
        );
        assert_eq!(state.display_status(), "Opened Before");
        state.retry_render();
        let retry = next_render(&mut rx)?;
        assert_eq!(retry, first);
        assert!(state.render_errors().is_none());
        state.go(1);
        state.receive(Reply::Rendered(retry, failed()));
        let second = next_render(&mut rx)?;
        assert_eq!(second.page, 1);
        state.receive(Reply::Rendered(second, empty_render_result()));
        assert!(state.render_errors().is_none());
        assert_eq!(state.display_status(), "Opened Before");
        Ok(())
    }

    #[test]
    fn visible_picking_requires_a_displayed_raster_but_geometry_picking_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let mut rendered = crate::worker::tests::rendered_fixture()?;
        let mut info = document("fixture.pdf", 1);
        info.pages[0] = rendered.inspection.extent.size();
        state.docs[0] = Some(info);
        state.canvas_size = Size::new(1200.0, 800.0);
        let point = state.pane(Side::Before).ok_or("missing pane")?.transform
            * yarugc_app::kurbo::Point::new(25.0, 25.0);
        let tiles = std::mem::take(&mut rendered.tiles);
        state.pages[0] = Some(rendered);
        state.input(CanvasInput::Click(point));
        assert!(rx.try_recv().is_err());
        assert!(state.selection.is_none());
        state.geometry_only = true;
        state.input(CanvasInput::Click(point));
        assert!(state.selection.is_some());
        assert!(rx.try_recv().is_err());
        state.geometry_only = false;
        let page = state.pages[0].as_mut().ok_or("missing page")?;
        page.tiles = tiles;
        state.input(CanvasInput::Click(point));
        assert!(matches!(rx.try_recv()?, Request::Pick(_)));
        Ok(())
    }

    fn complete_byte_search(
        state: &mut State,
        rx: &mut UnboundedReceiver<Request>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Request::Search(ticket, target, search) = rx.try_recv()? else {
            return Err("expected byte search request".into());
        };
        let result = search
            .execute(|| ticket.is_current())
            .ok_or("search cancelled")?;
        state.receive(Reply::SearchCompleted(ticket, target, search, result));
        Ok(())
    }

    fn selected_source_span(state: &State) -> Option<std::ops::Range<usize>> {
        state
            .content
            .as_ref()
            .and_then(|view| view.selected.clone())
    }

    #[test]
    fn source_search_and_row_selection_supersede_delayed_canvas_picks()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let rendered = crate::worker::tests::rendered_fixture()?;
        let inspection = rendered.inspection.clone();
        let mut info = document("fixture.pdf", 1);
        info.pages[0] = inspection.extent.size();
        state.docs[0] = Some(info);
        state.pages[0] = Some(rendered);
        state.canvas_size = Size::new(1200.0, 800.0);
        state.browse_content(0);
        let Request::IndexContent(index_ticket, source_content) = rx.try_recv()? else {
            return Err("expected lazy content index".into());
        };
        assert!(state.content_index_pending());
        assert!(state.content.as_ref().is_some_and(ContentView::hex));
        assert!(source_content.cached_instruction_index().is_none());
        let point = state.pane(Side::Before).ok_or("missing pane")?.transform
            * yarugc_app::kurbo::Point::new(25.0, 25.0);
        state.input(CanvasInput::Click(point));
        let Request::Pick(pick) = rx.try_recv()? else {
            return Err("expected canvas pick".into());
        };
        state.query = "f".to_owned();
        state.find_content(SearchDirection::Forward);
        complete_byte_search(&mut state, &mut rx)?;
        let selected = state.selection.ok_or("source match must select a paint")?;
        let span = selected_source_span(&state).ok_or("source match missing")?;
        assert_eq!(&inspection.contents[0].bytes()[span.clone()], b"f");
        let index = source_content
            .instruction_index(|| true)
            .ok_or("cancelled index")?;
        state.receive(Reply::ContentIndexed(
            index_ticket,
            source_content.bytes().clone(),
            index,
        ));
        assert!(!state.content_index_pending());
        assert!(
            state
                .content
                .as_ref()
                .is_some_and(|view| view.has_index() && !view.hex())
        );
        assert_eq!(selected_source_span(&state), Some(span.clone()));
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
        assert_eq!(selected_source_span(&state), Some(span));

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
        let row_span = selected_source_span(&state);
        let selected = state.selection;
        state.receive(Reply::Picked(
            second.ticket,
            Side::Before,
            0,
            Ok(Some(other)),
        ));
        assert!(state.tab == Tab::Content);
        assert_eq!(state.selection, selected);
        assert_eq!(selected_source_span(&state), row_span);
        Ok(())
    }

    #[test]
    fn superseded_byte_searches_cannot_replace_newer_queries_or_selections()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.tab = Tab::Content;
        state.content = Some(ContentView::binary(0, Arc::from(&b"abc def abc"[..])));
        state.set_source_query("abc".to_owned());
        state.find_content(SearchDirection::Forward);
        let Request::Search(old, target, request) = rx.try_recv()? else {
            return Err("expected original search".into());
        };
        let result = request.execute(|| true).ok_or("cancelled")?;
        state.set_source_query("def".to_owned());
        assert!(!old.is_current());
        state.find_content(SearchDirection::Forward);
        assert!(state.byte_search_pending());
        state.receive(Reply::SearchCompleted(old, target, request, result));
        assert!(state.byte_search_pending());
        assert_eq!(selected_source_span(&state), None);
        complete_byte_search(&mut state, &mut rx)?;
        assert_eq!(selected_source_span(&state), Some(4..7));
        assert!(!state.byte_search_pending());

        state.tab = Tab::Objects;
        let id = ObjectId::new(4, 0);
        state.object_detail = ObjectDetail::Payload(
            StreamEncoding::Decoded,
            ContentView::binary(id, Arc::from(&b"needle other"[..])),
        );
        state.set_payload_query("needle".to_owned());
        state.find_payload(SearchDirection::Forward);
        let Request::Search(old, target, request) = rx.try_recv()? else {
            return Err("expected payload search".into());
        };
        let result = request.execute(|| true).ok_or("cancelled")?;
        state.payload_offset = "8".to_owned();
        state.jump_payload_offset();
        assert!(!old.is_current());
        state.receive(Reply::SearchCompleted(old, target, request, result));
        assert!(
            matches!(&state.object_detail, ObjectDetail::Payload(_, content)
            if content.selected == Some(8..9))
        );
        state.find_payload(SearchDirection::Backward);
        let Request::Search(old, target, request) = rx.try_recv()? else {
            return Err("expected second payload search".into());
        };
        let result = request.execute(|| true).ok_or("cancelled")?;
        state.close_object_detail();
        assert!(!old.is_current());
        state.receive(Reply::SearchCompleted(old, target, request, result));
        assert!(matches!(state.object_detail, ObjectDetail::Fields));
        assert!(!state.byte_search_pending());
        Ok(())
    }

    fn install_repeated_form_page(
        state: &mut State,
    ) -> Result<Arc<crate::source_paints::IndexedPage>, Box<dyn std::error::Error>> {
        let source =
            pdf_redox::SourcePdf::from_bytes(crate::worker::tests::repeated_form_fixture()?)?;
        let page = Arc::new(crate::source_paints::IndexedPage::new(
            source.inspect_page(0)?,
        ));
        state.pages[0] = Some(RenderedPage {
            sampling_extent: page.extent,
            inspection: page.clone(),
            tiles: Vec::new(),
        });
        Ok(page)
    }

    #[test]
    fn cos_page_use_navigation_reveals_exact_occurrence_and_rejects_old_page()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let old_page = install_repeated_form_page(&mut state)?;
        let object = ObjectId::new(6, 0);
        state.select_object(object);
        state.show_object_paint_uses();
        let id = state
            .object_paint_uses()
            .iter()
            .copied()
            .find(|&id| old_page.nodes[id].kind == pdf_redox::inspection::PaintKind::Vector)
            .ok_or("missing Form paint")?;
        let page = install_repeated_form_page(&mut state)?;
        state.reveal_object_paint_use(Side::Before, &old_page, object, id);
        assert!(matches!(state.object_detail, ObjectDetail::PaintUses));
        assert!(state.selection.is_none());
        state.reveal_object_paint_use(Side::Before, &page, object, id);
        assert!(state.tab == Tab::Paint);
        assert_eq!(state.selection, Some(id));
        assert_eq!(state.object, Some(object));
        assert!(matches!(state.object_detail, ObjectDetail::Fields));
        state.set_tab(Tab::Objects);
        assert_eq!(state.object, Some(object));
        Ok(())
    }

    #[test]
    fn revealing_paint_reuses_rows_until_filter_or_ancestor_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let page = install_repeated_form_page(&mut state)?;
        let (id, parent) = page
            .nodes
            .iter()
            .enumerate()
            .find_map(|(id, node)| {
                (!node.kind.is_scope())
                    .then_some(node.parent.map(|parent| (id, parent)))
                    .flatten()
            })
            .ok_or("nested paint missing")?;
        state.refresh();
        let revision = state.revision;
        state.select_paint(id, true);
        assert_eq!(state.selection, Some(id));
        assert_eq!(
            state
                .jump
                .and_then(|row| state.rows.get(row))
                .map(|row| row.0),
            Some(id)
        );
        assert_eq!(state.revision, revision);
        state.toggle(parent);
        assert!(
            state
                .rows
                .binary_search_by_key(&id, |(row, _)| *row)
                .is_err()
        );
        state.select_paint(id, true);
        assert!(!state.collapsed.contains(&parent));
        assert_eq!(
            state
                .jump
                .and_then(|row| state.rows.get(row))
                .map(|row| row.0),
            Some(id)
        );
        state.filter("does not exist".to_owned());
        assert_eq!(state.rows, [] as [(usize, usize); 0]);
        state.select_paint(id, true);
        assert_eq!(state.query, "");
        assert_eq!(
            state
                .jump
                .and_then(|row| state.rows.get(row))
                .map(|row| row.0),
            Some(id)
        );
        Ok(())
    }

    #[test]
    fn page_search_reveals_nested_stream_match_and_preserves_query_and_scope()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let page = install_repeated_form_page(&mut state)?;
        state.browse_content(0);
        let Request::IndexContent(ticket, content) = rx.try_recv()? else {
            return Err("expected page index request".into());
        };
        let index = content
            .instruction_index(|| true)
            .ok_or("cancelled index")?;
        state.receive(Reply::ContentIndexed(
            ticket,
            content.bytes().clone(),
            index,
        ));
        state.set_source_all_streams(true);
        state.set_source_query("hex: 66".to_owned());
        state.find_content(SearchDirection::Forward);
        complete_byte_search(&mut state, &mut rx)?;
        assert_eq!(state.query, "hex: 66");
        assert!(state.source_all_streams);
        assert!(
            state
                .content
                .as_ref()
                .is_some_and(|view| view.stream == 2 && view.hex())
        );
        assert_eq!(state.source_occurrence(), (1, 4));
        let span = selected_source_span(&state).ok_or("source range missing")?;
        assert_eq!(&page.contents[2].bytes()[span.clone()], b"f");
        let Request::IndexContent(ticket, content) = rx.try_recv()? else {
            return Err("expected nested stream index".into());
        };
        let index = content
            .instruction_index(|| true)
            .ok_or("cancelled index")?;
        state.receive(Reply::ContentIndexed(
            ticket,
            content.bytes().clone(),
            index,
        ));
        assert_eq!(selected_source_span(&state), Some(span));
        state.set_source_query("/Outer".to_owned());
        state.find_content(SearchDirection::Forward);
        complete_byte_search(&mut state, &mut rx)?;
        assert!(state.content.as_ref().is_some_and(|view| view.stream == 0));
        assert_eq!(state.query, "/Outer");
        assert_eq!(state.source_occurrence(), (1, 2));

        state.find_content(SearchDirection::Forward);
        let Request::Search(old, target, request) = rx.try_recv()? else {
            return Err("expected page search".into());
        };
        let result = request.execute(|| true).ok_or("cancelled")?;
        let previous = selected_source_span(&state);
        state.set_source_all_streams(false);
        assert!(!old.is_current());
        state.receive(Reply::SearchCompleted(old, target, request, result));
        assert_eq!(selected_source_span(&state), previous);
        Ok(())
    }

    #[test]
    fn repeated_form_source_navigation_cycles_all_occurrences_and_preserves_origin()
    -> Result<(), Box<dyn std::error::Error>> {
        use pdf_redox::inspection::PaintKind;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let page = install_repeated_form_page(&mut state)?;
        let occurrences = page
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(id, node)| (node.kind == PaintKind::Vector).then_some(id))
            .collect::<Vec<_>>();
        assert_eq!(occurrences.len(), 4);
        let position = page.nodes[occurrences[2]]
            .positions
            .last()
            .ok_or("missing source")?;
        let span = position
            .operator
            .as_ref()
            .ok_or("missing instruction")?
            .span
            .clone();
        let stream = position.stream;
        state.select_paint(occurrences[2], true);
        state.show_content(stream, Some(span.clone()));
        assert_eq!(state.source_occurrence(), (3, 4));
        assert_eq!(state.selection, Some(occurrences[2]));
        let Request::IndexContent(ticket, content) = rx.try_recv()? else {
            return Err("expected source index".into());
        };
        let index = content
            .instruction_index(|| true)
            .ok_or("cancelled index")?;
        state.receive(Reply::ContentIndexed(
            ticket,
            content.bytes().clone(),
            index,
        ));
        for expected in [3, 0, 1, 2] {
            state.cycle_source_occurrence(SearchDirection::Forward);
            assert_eq!(state.selection, Some(occurrences[expected]));
            assert_eq!(state.source_occurrence(), (expected + 1, 4));
            assert_eq!(selected_source_span(&state), Some(span.clone()));
        }
        state.cycle_source_occurrence(SearchDirection::Backward);
        assert_eq!(state.selection, Some(occurrences[1]));
        state.select_paint(occurrences[1], true);
        state.set_tab(Tab::Content);
        assert_eq!(state.source_occurrence(), (2, 4));
        state.browse_content(stream);
        assert_eq!(state.source_occurrence(), (0, 0));
        assert!(state.selection.is_none());
        state.clear_page_selection();
        state.cycle_source_occurrence(SearchDirection::Forward);
        assert!(state.selection.is_none());
        Ok(())
    }

    #[test]
    fn compact_inspection_reflows_without_losing_the_active_selection()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.tab = Tab::Objects;
        let id = ObjectId::new(4, 0);
        let mut content = ContentView::binary(id, Arc::from((0_u8..64).collect::<Vec<_>>()));
        content.select_span(23..27);
        state.object_detail = ObjectDetail::Payload(StreamEncoding::Decoded, content);
        state.resize_window(Size::new(900.0, 550.0));
        assert!(state.compact_inspection());
        state.resize_inspector(Size::new(900.0, 440.0));
        state.resize_window(Size::new(1500.0, 900.0));
        assert!(!state.compact_inspection());
        state.resize_inspector(Size::new(290.0, 670.0));
        let ObjectDetail::Payload(_, content) = &state.object_detail else {
            return Err("payload selection was lost".into());
        };
        assert_eq!(content.selected, Some(23..27));
        assert_eq!(content.jump(), Some(5));
        state.set_tab(Tab::Paint);
        state.resize_window(Size::new(900.0, 550.0));
        assert!(!state.compact_inspection());
        Ok(())
    }

    #[test]
    fn revisiting_source_reuses_index_and_rejects_late_replies()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        state.pages[0] = Some(crate::worker::tests::rendered_fixture()?);
        state.browse_content(0);
        let Request::IndexContent(first, stream) = rx.try_recv()? else {
            return Err("expected index request".into());
        };
        state.set_tab(Tab::Paint);
        assert!(!first.is_current());
        // A worker can finish and cache an index immediately before it sees
        // cancellation; the old UI reply must not reopen the source panel.
        let index = stream.instruction_index(|| true).ok_or("index cancelled")?;
        state.receive(Reply::ContentIndexed(first, stream.bytes().clone(), index));
        assert!(state.tab == Tab::Paint);
        state.browse_content(0);
        assert!(
            state
                .content
                .as_ref()
                .is_some_and(|view| view.has_index() && !view.hex())
        );
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn hidden_reveal_uses_shared_inline_aware_index_and_ignores_stale_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let fixture = crate::worker::tests::hidden_inline_fixture()?;
        let source = pdf_redox::SourcePdf::from_bytes(fixture.clone())?;
        let inspection = Arc::new(crate::source_paints::IndexedPage::new(
            source.inspect_page(0)?,
        ));
        state.pages[0] = Some(RenderedPage {
            sampling_extent: inspection.extent,
            inspection: inspection.clone(),
            tiles: Vec::new(),
        });
        state.hidden = pdf_redox::analyze_pdf_hidden_text(&fixture)?;
        let finding = state
            .hidden
            .iter()
            .position(|finding| finding.text == "hidden")
            .ok_or("hidden-text finding missing")?;
        state.set_tab(Tab::Hidden);
        state.reveal_hidden(finding);
        let Request::IndexContent(ticket, content) = rx.try_recv()? else {
            return Err("expected hidden source index".into());
        };
        assert!(state.selection.is_none());
        state.set_tab(Tab::Report);
        assert!(!ticket.is_current());
        let index = content
            .instruction_index(|| true)
            .ok_or("index cancelled")?;
        let span = index
            .non_inline_span(state.hidden[finding].operator_index)
            .ok_or("hidden-text span missing")?;
        assert_eq!(&content.bytes()[span.clone()], b"(hidden) Tj");
        state.receive(Reply::ContentIndexed(
            ticket,
            content.bytes().clone(),
            index,
        ));
        assert!(state.tab == Tab::Report);
        assert!(state.selection.is_none());
        state.set_tab(Tab::Hidden);
        state.reveal_hidden(finding);
        let selected = state.selection.ok_or("invisible paint not selected")?;
        let node = &inspection.nodes[selected];
        assert_eq!(node.kind, pdf_redox::inspection::PaintKind::InvisibleText);
        assert!(
            node.positions
                .iter()
                .any(|position| position.operator.as_ref().is_some_and(|op| op.span == span))
        );
        assert!(
            rx.try_recv().is_err(),
            "cached index must not queue another parse"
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
            bounds_kind: None,
            confidence: 1.0,
            artifact: false,
        });
        state.set_tab(Tab::Hidden);
        state.schedule();
        let Request::Render(key, _) = rx.try_recv()? else {
            return Err("expected render request".into());
        };
        state.reveal_hidden(0);
        state.set_tab(Tab::Report);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let inspection = std::sync::Arc::new(crate::source_paints::IndexedPage::new(
            source.inspect_page(0)?,
        ));
        state.receive(Reply::Rendered(
            key,
            Box::new(crate::worker::RenderResult {
                pages: [
                    Some(RenderedPage {
                        sampling_extent: inspection.extent,
                        inspection,
                        tiles: Vec::new(),
                    }),
                    None,
                ],
                difference: None,
                errors: RenderErrors::default(),
            }),
        ));
        assert!(state.tab == Tab::Report);
        assert!(state.selection.is_none());
        assert!(state.content.is_none());
        Ok(())
    }

    fn next_object_request(
        requests: &mut UnboundedReceiver<Request>,
    ) -> Result<(InteractionTicket, Side, ObjectId), tokio::sync::mpsc::error::TryRecvError> {
        loop {
            if let Request::Object(ticket, side, id) = requests.try_recv()? {
                return Ok((ticket, side, id));
            }
        }
    }

    #[test]
    fn payload_selection_is_representation_and_document_scoped()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let id = ObjectId::new(4, 0);
        state.select_object(id);
        let (ticket, side, id) = next_object_request(&mut rx)?;
        state.receive(Reply::Object(
            ticket,
            side,
            id,
            Ok(source.inspect_object(id)?),
        ));
        state.show_payload(StreamEncoding::Encoded);
        let Request::Payload(encoded_ticket, Side::Before, requested, StreamEncoding::Encoded) =
            rx.try_recv()?
        else {
            return Err("expected encoded query".into());
        };
        assert_eq!(requested, id);
        state.show_payload(StreamEncoding::Decoded);
        let Request::Payload(decoded_ticket, Side::Before, requested, StreamEncoding::Decoded) =
            rx.try_recv()?
        else {
            return Err("expected decoded query".into());
        };
        assert_eq!(requested, id);
        assert!(!encoded_ticket.is_current());
        state.receive(Reply::Payload(
            encoded_ticket,
            Side::Before,
            id,
            StreamEncoding::Encoded,
            Ok(std::sync::Arc::from(&b"encoded"[..])),
        ));
        assert!(matches!(
            state.object_detail,
            ObjectDetail::LoadingPayload(StreamEncoding::Decoded)
        ));
        let bytes = std::sync::Arc::from(&b"first\x00needle last"[..]);
        state.receive(Reply::Payload(
            decoded_ticket,
            Side::Before,
            id,
            StreamEncoding::Decoded,
            Ok(bytes),
        ));
        state.payload_query = "hex: 00 6e".to_owned();
        state.find_payload(SearchDirection::Forward);
        complete_byte_search(&mut state, &mut rx)?;
        let ObjectDetail::Payload(StreamEncoding::Decoded, content) = &state.object_detail else {
            return Err("expected decoded result".into());
        };
        assert_eq!(content.selected, Some(5..7));
        assert_eq!(content.stream, id);
        assert_eq!(content.jump(), Some(0));
        state.payload_offset = "0xC".to_owned();
        state.jump_payload_offset();
        assert!(
            matches!(&state.object_detail, ObjectDetail::Payload(_, content) if content.selected == Some(12..13))
        );
        state.payload_path = "payload.bin".to_owned();
        state.save_payload();
        let Request::SavePayload(path, snapshot) = rx.try_recv()? else {
            return Err("expected payload export".into());
        };
        assert_eq!(path, PathBuf::from("payload.bin"));
        assert_eq!(snapshot.as_ref(), b"first\x00needle last");
        state.receive(Reply::Saved(path));
        state.show_payload(StreamEncoding::Encoded);
        let Request::Payload(ticket, Side::Before, _, StreamEncoding::Encoded) = rx.try_recv()?
        else {
            return Err("expected encoded query".into());
        };
        state.receive(Reply::Opened(Side::Before, document("replacement.pdf", 1)));
        assert!(!ticket.is_current());
        state.receive(Reply::Payload(
            ticket,
            Side::Before,
            id,
            StreamEncoding::Encoded,
            Ok(std::sync::Arc::from(&b"stale"[..])),
        ));
        assert!(matches!(state.object_detail, ObjectDetail::Fields));
        assert_eq!(state.payload_query, "");
        Ok(())
    }

    #[test]
    fn backlink_queries_are_cancelled_on_tab_or_object_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let id = ObjectId::new(1, 0);
        let other = ObjectId::new(2, 0);
        state.select_object(id);
        let _ = next_object_request(&mut rx)?;
        state.show_backlinks();
        let Request::Backlinks(first, Side::Before, requested) = rx.try_recv()? else {
            return Err("expected backlink query".into());
        };
        assert_eq!(requested, id);
        state.set_tab(Tab::Paint);
        assert!(!first.is_current());
        assert!(matches!(state.object_detail, ObjectDetail::Fields));

        state.set_tab(Tab::Objects);
        state.show_backlinks();
        let Request::Backlinks(second, Side::Before, requested) = rx.try_recv()? else {
            return Err("expected backlink query".into());
        };
        assert_eq!(requested, id);
        state.select_object(other);
        let _ = next_object_request(&mut rx)?;
        assert!(!second.is_current());

        state.show_backlinks();
        let Request::Backlinks(third, Side::Before, requested) = rx.try_recv()? else {
            return Err("expected backlink query".into());
        };
        assert_eq!(requested, other);
        state.receive(Reply::Backlinks(
            second,
            Side::Before,
            id,
            Err("stale".to_owned()),
        ));
        assert!(matches!(
            state.object_detail,
            ObjectDetail::LoadingBacklinks
        ));
        state.receive(Reply::Backlinks(
            third,
            Side::Before,
            other,
            Ok(Backlinks {
                owners: vec![id],
                unreadable: 0,
                scanned: 2,
            }),
        ));
        assert!(
            matches!(&state.object_detail, ObjectDetail::Backlinks(result) if result.owners == [id])
        );
        state.select_object(id);
        assert!(matches!(state.object_detail, ObjectDetail::Fields));
        assert!(state.can_previous_object());
        Ok(())
    }

    #[test]
    fn cos_reference_history_preserves_filters_and_branches()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let mut info = document("fixture.pdf", 2);
        info.objects = source.object_ids();
        info.objects.sort_unstable();
        state.docs[0] = Some(info);
        let catalog = source.catalog_id();
        let catalog_details = source.inspect_object(catalog)?;
        let pages = catalog_details
            .entries
            .iter()
            .find_map(|entry| (entry.key == "/Pages").then_some(entry.reference).flatten())
            .ok_or("missing Pages reference")?;
        let page = source
            .inspect_object(pages)?
            .entries
            .iter()
            .find_map(|entry| (entry.key == "[0]").then_some(entry.reference).flatten())
            .ok_or("missing page reference")?;

        state.set_tab(Tab::Objects);
        state.filter(object_name(catalog).to_ascii_lowercase());
        assert_eq!(state.object_rows, [catalog]);
        state.filter(object_name(catalog));
        state.select_object_row(catalog);
        assert_eq!(state.object_rows, [catalog]);
        assert_eq!(state.query, object_name(catalog));
        let (ticket, side, id) = next_object_request(&mut rx)?;
        assert_eq!(id, catalog);
        state.receive(Reply::Object(ticket, side, id, Ok(catalog_details)));
        state.go(1);
        assert_eq!(state.object, Some(catalog));
        assert_eq!(state.query, object_name(catalog));
        assert!(state.details.is_some());
        // Page navigation must not reload the same COS object.
        assert!(next_object_request(&mut rx).is_err());

        state.select_object(pages);
        state.select_object(page);
        assert!(state.can_previous_object());
        assert!(!state.can_next_object());
        state.previous_object();
        assert_eq!(state.object, Some(pages));
        state.previous_object();
        assert_eq!(state.object, Some(catalog));
        assert!(!state.can_previous_object());
        state.next_object();
        assert_eq!(state.object, Some(pages));
        assert!(state.can_next_object());
        state.select_object(pages);
        assert!(state.can_next_object());
        state.select_object(catalog);
        assert!(!state.can_next_object());
        state.previous_object();
        assert_eq!(state.object, Some(pages));
        Ok(())
    }

    #[test]
    fn cos_history_and_pending_replies_are_isolated_by_document()
    -> Result<(), Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_, replies) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(runtime.handle().clone(), requests, replies);
        let source = pdf_redox::SourcePdf::from_bytes(crate::worker::tests::fixture()?)?;
        let catalog = source.catalog_id();
        let pages = ObjectId::new(2, 0);
        state.docs = [
            Some(document("original.pdf", 1)),
            Some(document("comparison.pdf", 1)),
        ];
        state.select_object(catalog);
        state.select_object(pages);
        state.set_side(Side::After);
        assert!(state.object.is_none());
        assert!(!state.can_previous_object());
        state.select_object(catalog);
        let (first_ticket, first_side, first_id) = next_object_request(&mut rx)?;
        assert_eq!(first_side, Side::Before);
        assert_eq!(first_id, catalog);
        let _ = next_object_request(&mut rx)?;
        let (old_ticket, side, id) = next_object_request(&mut rx)?;
        assert_eq!(side, Side::After);
        state.receive(Reply::Opened(Side::After, document("replacement.pdf", 1)));
        assert!(state.object.is_none());
        assert!(!state.can_previous_object());
        state.select_object(catalog);
        let (ticket, new_side, new_id) = next_object_request(&mut rx)?;
        assert_eq!(new_side, Side::After);
        assert_eq!(new_id, catalog);
        state.receive(Reply::Object(
            old_ticket,
            side,
            id,
            Err("stale reply".to_owned()),
        ));
        assert!(state.object_error.is_none());
        state.receive(Reply::Object(
            ticket,
            new_side,
            new_id,
            Ok(source.inspect_object(catalog)?),
        ));
        assert_eq!(
            state.details.as_ref().map(|details| details.id),
            Some(catalog)
        );
        state.set_side(Side::Before);
        assert_eq!(state.object, Some(pages));
        assert!(state.can_previous_object());
        state.receive(Reply::Object(
            first_ticket,
            first_side,
            first_id,
            Ok(source.inspect_object(catalog)?),
        ));
        assert!(state.details.is_none());
        state.previous_object();
        assert_eq!(state.object, Some(catalog));
        state.receive(Reply::Opened(Side::Before, document("new-original.pdf", 1)));
        assert!(state.object.is_none());
        assert!(!state.can_previous_object());
        state.set_side(Side::After);
        assert!(state.object.is_none());
        Ok(())
    }
}

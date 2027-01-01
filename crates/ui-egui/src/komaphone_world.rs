//! Shared canvases: controls and pointer presentation only. All durable changes
//! use the same engine commands as automation.
use crate::komaphone_stroke_draft::{CanvasFrameSample, DraftStroke, record_frame_sample};
pub(super) use crate::{PhotocraftApp, theme::Tokens};
pub(super) use egui::{Rect, Sense};
pub(super) use photocraft_engine::scene::{self, Camera, CanvasId, StrokeId, Viewport, shared::TourStop};
use serde::{Deserialize, Serialize};
pub(super) use serde_json::{Value, json};
use std::collections::VecDeque;

#[cfg(test)]
mod batch8b_tests;
mod collaborators;
mod folder_ui;
pub(crate) mod folders;
mod hud;
mod input;
mod layers_panel;
mod line;
mod modals;
mod panels;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod qol009_evidence;
#[cfg(not(target_arch = "wasm32"))]
mod render;
mod review;
mod shape;
mod thumbnails;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use render::Presentation;
pub(crate) fn sync_account_transition(app: &mut PhotocraftApp) {
    let active_account = app.session.worlds.active_account().cloned();
    let mode_changed = app.ui.world.last_mode != app.session.worlds.mode;
    if app.ui.world.account != active_account || mode_changed {
        let had_account = app.ui.world.account.is_some();
        let preserve_pending_deep_link = !mode_changed && !app.session.worlds.is_local() && !had_account && app.session.worlds.account.is_some();
        app.ui.world.cancel_gesture_for_switch();
        app.ui.world.account = active_account;
        app.ui.world.last_mode = app.session.worlds.mode;
        app.ui.world.selected = None;
        app.ui.world.name = WorldUi::default().name;
        app.ui.world.rename.clear();
        app.ui.world.bookmark = WorldUi::default().bookmark;
        if !preserve_pending_deep_link {
            app.ui.world.accept_code.clear();
            app.ui.world.pending_deep_link = None;
            app.ui.world.pending_invite_endpoint = None;
        }
        app.ui.world.invite_to = None;
        app.ui.world.tour_name = WorldUi::default().tour_name;
        app.ui.world.tour_stops.clear();
        app.ui.world.tour_edit = None;
        app.ui.world.export_path.clear();
        app.ui.world.export_tour = None;
        app.ui.world.source = None;
        app.ui.world.pending_create_canvas = None;
        app.ui.world.last_world_error = None;
        app.ui.world.renaming_layer = None;
        app.ui.world.layer_opacity_drag = None;
        app.ui.world.retained_visual_drafts.clear();
        app.ui.world.cursor_toast = None;
        app.ui.world.blender_active = false;
        if !mode_changed {
            app.ui.world.canvas_gallery_open = false;
        }
        app.ui.world.gallery_trash_open = false;
        app.ui.world.share_modal_open = false;
        app.ui.world.pending_trash = None;
        app.ui.world.pending_purge = None;
        app.ui.world.pending_copy_to_local = None;
        app.ui.world.dock_new_local_folder = None;
        app.ui.world.dock_new_local_folder_error = None;
        app.ui.world.last_active_name = None;
        app.ui.world.last_deleted_name = None;
        app.ui.world.notice_seen = None;
        app.ui.world.peer_away.clear();
        app.ui.world.pending_layer_opacity = None;
        app.ui.world.pending_layer_order = None;
        app.ui.world.last_stroke_end = None;
        app.ui.world.last_presence = None;
        app.ui.world.folder_ui.reset_for_account_switch();
        #[cfg(not(target_arch = "wasm32"))]
        app.world_render.clear_live_blender();
        if !app.ui.world.unfinished() {
            app.ui.world.message = None;
        }
        app.ui.world.highlights = Default::default();
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prune(app: &mut PhotocraftApp, ctx: &egui::Context) {
    render::prune(app);
    thumbnails::prune(app, ctx);
    sync_account_transition(app);
}

/// Active tab inside the Shared Canvas hideable right dock.
///
/// Legacy `"layers"` and `"colors"` serialized values map safely to [`Self::Draw`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldDockTab {
    #[default]
    #[serde(alias = "layers", alias = "colors")]
    Draw,
    World,
}

pub use folders::{FolderView, WorldFolder, WorldFolderUi, WorldFoldersStore};
pub use line::{WorldLineCap, WorldLineOptions, WorldLineStyle};
pub use shape::{WorldShapeJoin, WorldShapeKind, WorldShapeMode, WorldShapeOptions};

/// Active tool in the Shared Canvas workspace.
///
/// `Blender` is retained as a legacy enum variant only so older callers compile; deserialization,
/// selection, and sync all map it cleanly back to [`Self::Brush`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum WorldTool {
    #[default]
    Brush,
    Pencil,
    Eraser,
    Blender,
    Fill,
    Line,
    Rectangle,
    Triangle,
    Ellipse,
    Eyedropper,
    Pan,
}

impl WorldTool {
    pub(crate) fn shape_kind(self) -> Option<WorldShapeKind> {
        match self {
            Self::Rectangle => Some(WorldShapeKind::Rectangle),
            Self::Triangle => Some(WorldShapeKind::Triangle),
            Self::Ellipse => Some(WorldShapeKind::Ellipse),
            _ => None,
        }
    }

    pub(crate) fn is_shape(self) -> bool {
        self.shape_kind().is_some()
    }
}

impl<'de> Deserialize<'de> for WorldTool {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        enum WireWorldTool {
            Brush,
            Pencil,
            Eraser,
            Blender,
            Fill,
            Line,
            Rectangle,
            Triangle,
            Ellipse,
            Eyedropper,
            Pan,
        }
        Ok(match WireWorldTool::deserialize(deserializer)? {
            WireWorldTool::Brush | WireWorldTool::Blender => Self::Brush,
            WireWorldTool::Pencil => Self::Pencil,
            WireWorldTool::Eraser => Self::Eraser,
            WireWorldTool::Fill => Self::Fill,
            WireWorldTool::Line => Self::Line,
            WireWorldTool::Rectangle => Self::Rectangle,
            WireWorldTool::Triangle => Self::Triangle,
            WireWorldTool::Ellipse => Self::Ellipse,
            WireWorldTool::Eyedropper => Self::Eyedropper,
            WireWorldTool::Pan => Self::Pan,
        })
    }
}

/// Tool state for the Shared Canvas workspace.
/// Unknown fields from legacy persisted `CanvasUi` JSON are ignored so old `UiState`
/// files continue to deserialize cleanly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldToolState {
    pub brush_width: f64,
    pub color: [f32; 4],
    pub erase: bool,
    pub pan: bool,
    pub lock_width: bool,
    #[serde(skip)]
    pub frame_samples: VecDeque<CanvasFrameSample>,
    #[serde(skip)]
    previous_frame_time: Option<f64>,
}

impl Default for WorldToolState {
    fn default() -> Self {
        Self {
            brush_width: 5.0,
            color: [0.08, 0.12, 0.18, 1.0],
            erase: false,
            pan: false,
            lock_width: false,
            frame_samples: VecDeque::new(),
            previous_frame_time: None,
        }
    }
}

impl WorldToolState {
    /// Retain a bounded measurement ring without persisting transient timings.
    pub fn record_frame(&mut self, frame: u64, cpu_ms: f64, at_seconds: f64) {
        record_frame_sample(&mut self.frame_samples, &mut self.previous_frame_time, frame, cpu_ms, at_seconds);
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldUi {
    pub open: bool,
    pub sidebar_collapsed: bool,
    pub show_peer_labels: bool,
    #[serde(default)]
    pub active_drawer: WorldDockTab,
    #[serde(skip)]
    pub canvas_gallery_open: bool,
    #[serde(skip)]
    pub share_modal_open: bool,
    pub tool: WorldTool,
    pub fill_tolerance: u8,
    pub fill_expand: u8,
    pub fill_anti_alias: bool,
    pub fill_all_layers: bool,
    #[serde(default)]
    pub line: WorldLineOptions,
    #[serde(default)]
    pub shape: WorldShapeOptions,
    pub tools: WorldToolState,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub rename: String,
    #[serde(skip)]
    pub bookmark: String,
    #[serde(skip)]
    pub invite_to: Option<scene::OwnerId>,
    #[serde(skip)]
    pub accept_code: String,
    #[serde(skip)]
    pub tour_name: String,
    #[serde(skip)]
    pub tour_stops: Vec<TourStop>,
    #[serde(skip)]
    pub tour_edit: Option<(scene::shared::TourId, u64)>,
    #[serde(skip)]
    pub source: Option<scene::world_protocol::GameMediaSource>,
    #[serde(skip)]
    pub export_path: String,
    pub export_width: u32,
    pub export_height: u32,
    pub export_fps: u32,
    #[serde(skip)]
    pub export_tour: Option<scene::shared::TourId>,
    #[serde(skip)]
    pub(crate) highlights: review::Highlights,
    #[serde(skip)]
    pub message: Option<String>,
    #[serde(skip)]
    pub(crate) close_prompt: bool,
    #[serde(skip)]
    pub(crate) close_approval: Option<crate::discard_ui::world_close::Approval>,
    #[serde(skip)]
    selected: Option<CanvasId>,
    #[serde(skip)]
    pub(crate) world_locked_width: Option<(u8, f64)>,
    #[serde(skip)]
    pub(crate) line_locked_width: Option<(u8, f64)>,
    #[serde(skip)]
    pub(crate) shape_locked_width: Option<(u8, f64)>,
    #[serde(skip)]
    draft: Option<Box<Draft>>,
    #[serde(skip)]
    pub(crate) line_draft: Option<Box<line::LineDraft>>,
    #[serde(skip)]
    pub(crate) shape_draft: Option<Box<shape::ShapeDraft>>,
    #[serde(skip)]
    pan: Option<Pan>,
    #[serde(skip)]
    pub(crate) brush_resize: Option<WorldBrushResize>,
    #[serde(skip)]
    next_view_checkpoint: f64,
    #[serde(skip)]
    view_save_due: Option<f64>,
    #[serde(skip)]
    last_time: Option<f64>,
    #[serde(skip)]
    review_pending_ms: u64,
    #[serde(skip)]
    review_clock_pos: Option<(CanvasId, u64, u64)>,
    #[serde(skip)]
    account: Option<photocraft_engine::worlds::Account>,
    #[serde(skip)]
    pub(crate) last_mode: photocraft_engine::worlds::WorldMode,
    #[serde(skip)]
    pub(crate) pending_create_canvas: Option<CanvasId>,
    #[serde(skip)]
    pub(crate) pending_deep_link: Option<crate::file_open::DeepLinkJoin>,
    #[serde(skip)]
    pub(crate) pending_invite_endpoint: Option<String>,
    #[serde(skip)]
    last_locked_brush_size: Option<f32>,
    #[serde(skip)]
    last_locked_line_weight: Option<f32>,
    #[serde(skip)]
    last_locked_shape_width: Option<f32>,
    #[serde(skip)]
    pub(crate) last_shape_tool: WorldTool,
    #[serde(skip)]
    last_world_error: Option<String>,
    #[serde(skip)]
    pub(crate) blender_active: bool,
    #[serde(skip)]
    pub(crate) renaming_layer: Option<(u8, String)>,
    #[serde(skip)]
    pub(crate) layer_opacity_drag: Option<(u8, f32)>,
    #[serde(skip)]
    retained_visual_drafts: Vec<RetainedVisualDraft>,
    #[serde(skip)]
    pub(crate) cursor_toast: Option<(String, egui::Pos2, web_time::Instant)>,
    #[serde(skip)]
    pub(crate) history_backfill_key: Option<(u64, CanvasId, u64)>,
    #[serde(skip)]
    pub(crate) pending_trash: Option<PendingTrashCanvas>,
    #[serde(skip)]
    pub(crate) pending_purge: Option<PendingPurgeCanvas>,
    #[serde(skip)]
    pub(crate) pending_copy_to_local: Option<PendingCopyToLocal>,
    #[serde(skip)]
    pub(crate) copy_completed_notice: Option<CopyCompletedNotice>,
    #[serde(skip)]
    pub(crate) copy_local_folder_target: Option<String>,
    #[serde(skip)]
    pub(crate) dock_new_local_folder: Option<String>,
    #[serde(skip)]
    pub(crate) dock_new_local_folder_error: Option<String>,
    #[serde(skip)]
    pub(crate) last_active_name: Option<String>,
    #[serde(skip)]
    pub(crate) last_deleted_name: Option<String>,
    #[serde(skip)]
    pub(crate) notice_seen: Option<(String, f64)>,
    #[serde(skip)]
    pub(crate) peer_away: Vec<collaborators::PeerAwayTrack>,
    #[serde(skip)]
    pub(crate) pending_layer_opacity: Option<(CanvasId, u8, f32, f64)>,
    #[serde(skip)]
    pub(crate) pending_layer_order: Option<(CanvasId, [u8; scene::shared::LAYER_COUNT], f64)>,
    #[serde(skip)]
    pub(crate) last_stroke_end: Option<(CanvasId, u8, scene::Point, f32)>,
    #[serde(skip)]
    pub(crate) last_presence: Option<Box<LastPresenceState>>,
    #[serde(skip)]
    pub(super) dismiss_pointer: Option<egui::PointerButton>,
    #[serde(skip)]
    pub(super) popup_open_at_frame_start: bool,
    #[serde(skip)]
    pub(crate) gallery_trash_open: bool,
    #[serde(skip)]
    pub folders: WorldFoldersStore,
    #[serde(skip)]
    pub folder_ui: WorldFolderUi,
}

/// Last dispatched transient presence snapshot for idle delta-gating (`IRFP-03`).
#[derive(Clone, PartialEq)]
pub(crate) struct LastPresenceState {
    pub(crate) epoch: u64,
    pub(crate) camera: Camera,
    pub(crate) cursor: Option<scene::Point>,
    pub(crate) preview: Vec<[f64; 2]>,
    pub(crate) style: Option<scene::world_protocol::PreviewStyle>,
    pub(crate) active_layer: u8,
    pub(crate) dispatched_at: f64,
}

/// Maximum review playback wall-clock milliseconds drained on a single settled frame (`REV-01`).
pub(super) const MAX_REVIEW_STEP_MS: u64 = 33;
/// Maximum banked review catch-up backlog across unsettled frames (`REV-01`).
pub(super) const MAX_REVIEW_CATCHUP_MS: u64 = 120;

impl WorldUi {
    pub(super) fn tick_review_clock(&mut self, active: Option<(CanvasId, u64, u64, bool)>, delta_ms: u64, ready: bool) -> u64 {
        let Some((canvas, end, pos, true)) = active else {
            self.review_clock_pos = None;
            self.review_pending_ms = 0;
            return 0;
        };
        let key = (canvas, end, pos);
        if self.review_clock_pos != Some(key) {
            // Playback just started, switched interval, or user scrubbed manually:
            // anchor the clock so an idle delta never lurches past the start frame.
            self.review_clock_pos = Some(key);
            self.review_pending_ms = 0;
            return 0;
        }
        let bank = self.review_pending_ms.saturating_add(delta_ms).min(MAX_REVIEW_CATCHUP_MS);
        if ready {
            let step_ms = bank.min(MAX_REVIEW_STEP_MS);
            self.review_pending_ms = bank.saturating_sub(step_ms).min(MAX_REVIEW_CATCHUP_MS);
            step_ms
        } else {
            self.review_pending_ms = bank;
            0
        }
    }

    #[cfg(test)]
    pub(super) fn review_pending_ms(&self) -> u64 {
        self.review_pending_ms
    }
}

/// Pending confirmation payload before moving a canvas to Trash (`SK-D17`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingTrashCanvas {
    pub canvas: CanvasId,
    pub name: String,
    pub expected_epoch: u64,
}

/// Pending confirmation payload before permanently deleting a trashed Local canvas from PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPurgeCanvas {
    pub canvas: CanvasId,
    pub name: String,
}

/// Tracks an in-flight `Copy to Local` request started from a Shared Canvas card or dock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingCopyToLocal {
    pub source_canvas: CanvasId,
    pub source_name: String,
    pub target_folder_id: Option<String>,
    pub dispatched: bool,
}

/// Confirmation banner metadata shown once `Copy to Local` completes with an `Open in Local` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyCompletedNotice {
    pub source_canvas: CanvasId,
    pub local_canvas: CanvasId,
    pub name: String,
    pub folder_id: Option<String>,
    pub folder_name: Option<String>,
}

impl std::fmt::Debug for WorldUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldUi")
            .field("open", &self.open)
            .field("sidebar_collapsed", &self.sidebar_collapsed)
            .field("show_peer_labels", &self.show_peer_labels)
            .field("active_drawer", &self.active_drawer)
            .field("canvas_gallery_open", &self.canvas_gallery_open)
            .field("share_modal_open", &self.share_modal_open)
            .field("tool", &self.tool)
            .field("accept_code", &"<redacted>")
            .field("selected", &self.selected)
            .field("pending_deep_link", &self.pending_deep_link)
            .field("pending_invite_endpoint", &self.pending_invite_endpoint)
            .field("close_prompt", &self.close_prompt)
            .finish_non_exhaustive()
    }
}
impl Default for WorldUi {
    fn default() -> Self {
        Self {
            open: false,
            sidebar_collapsed: false,
            show_peer_labels: true,
            active_drawer: WorldDockTab::Draw,
            canvas_gallery_open: false,
            share_modal_open: false,
            tool: WorldTool::Brush,
            fill_tolerance: 32,
            fill_expand: 0,
            fill_anti_alias: true,
            fill_all_layers: false,
            line: WorldLineOptions::default(),
            shape: WorldShapeOptions::default(),
            tools: Default::default(),
            name: String::new(),
            rename: String::new(),
            bookmark: "A detail".into(),
            invite_to: None,
            accept_code: String::new(),
            tour_name: "A tour".into(),
            tour_stops: vec![],
            tour_edit: None,
            source: None,
            export_path: String::new(),
            export_width: 1024,
            export_height: 768,
            export_fps: 12,
            export_tour: None,
            highlights: Default::default(),
            message: None,
            close_prompt: false,
            close_approval: None,
            selected: None,
            world_locked_width: None,
            line_locked_width: None,
            shape_locked_width: None,
            draft: None,
            line_draft: None,
            shape_draft: None,
            pan: None,
            brush_resize: None,
            next_view_checkpoint: 0.0,
            view_save_due: None,
            last_time: None,
            review_pending_ms: 0,
            review_clock_pos: None,
            account: None,
            last_mode: photocraft_engine::worlds::WorldMode::Shared,
            pending_create_canvas: None,
            pending_deep_link: None,
            pending_invite_endpoint: None,
            last_locked_brush_size: None,
            last_locked_line_weight: None,
            last_locked_shape_width: None,
            last_shape_tool: WorldTool::Line,
            last_world_error: None,
            blender_active: false,
            renaming_layer: None,
            layer_opacity_drag: None,
            retained_visual_drafts: Vec::new(),
            cursor_toast: None,
            history_backfill_key: None,
            pending_trash: None,
            pending_purge: None,
            pending_copy_to_local: None,
            copy_completed_notice: None,
            copy_local_folder_target: None,
            dock_new_local_folder: None,
            dock_new_local_folder_error: None,
            last_active_name: None,
            last_deleted_name: None,
            notice_seen: None,
            peer_away: Vec::new(),
            pending_layer_opacity: None,
            pending_layer_order: None,
            last_stroke_end: None,
            last_presence: None,
            dismiss_pointer: None,
            popup_open_at_frame_start: false,
            gallery_trash_open: false,
            folders: WorldFoldersStore::default(),
            folder_ui: WorldFolderUi::default(),
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
struct RetainedVisualDraft {
    scope_gen: u64,
    draft: Box<Draft>,
    retained_at: web_time::Instant,
}
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    account: photocraft_engine::worlds::Account,
    id: StrokeId,
    layer: u8,
    preserve_alpha: bool,
    stroke: DraftStroke,
    brush: Option<Box<scene::brush::StrokeBrush>>,
    preview_brush: Option<Box<scene::brush::StrokeBrush>>,
    samples: Vec<scene::brush::StrokeSample>,
    start_time: f64,
    last_screen: [f64; 2],
    last_tick_time: f64,
    drawing: bool,
    submitted: bool,
}
#[derive(Clone, Debug, PartialEq)]
struct Pan {
    camera: Camera,
    start: [f64; 2],
    button: egui::PointerButton,
}
/// Active `Alt+Right-drag` live brush resize gesture in the Shared Canvas workspace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorldBrushResize {
    pub anchor: [f32; 2],
    pub start_size: f32,
    pub start_hardness: f32,
    pub vary_hardness: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DrawingSnapshot {
    draft: Option<Box<Draft>>,
}
impl WorldUi {
    pub fn unfinished(&self) -> bool {
        self.draft.is_some() || self.blender_active || self.line_draft.is_some() || self.shape_draft.is_some()
    }
    pub fn is_resizing_brush(&self) -> bool {
        self.brush_resize.is_some()
    }
    /// True only while the pointer is actively extending an unsubmitted stroke, blender pass, line, or shape.
    pub(crate) fn is_actively_drawing(&self) -> bool {
        self.is_drawing_draft() || self.blender_active || self.line_draft.is_some() || self.shape_draft.is_some()
    }
    /// True only when an unfinished stroke is stranded (interrupted or failed
    /// to save) rather than actively being drawn or briefly awaiting its local
    /// SQLite commit. Used for visual control disabling so the chrome does not
    /// grey out and flash on every normal stroke while `unfinished()` still
    /// blocks clicks, shortcuts, and close-time exits.
    pub(crate) fn has_stranded_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| !draft.drawing && !draft.submitted)
    }
    pub(super) fn is_drawing_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.drawing)
    }
    pub(super) fn is_erasing_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.drawing && draft.stroke.erase)
    }
    pub(super) fn is_submitted_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.submitted)
    }
    pub(crate) fn cancel_gesture_for_switch(&mut self) {
        self.pan = None;
        self.brush_resize = None;
        self.line_draft = None;
        self.shape_draft = None;
        self.blender_active = false;
        self.renaming_layer = None;
        self.layer_opacity_drag = None;
        self.retained_visual_drafts.clear();
        self.cursor_toast = None;
        self.pending_trash = None;
        self.pending_purge = None;
        self.pending_layer_opacity = None;
        self.pending_layer_order = None;
        self.last_stroke_end = None;
        if let Some(draft) = self.draft.as_mut() {
            draft.drawing = false;
            self.message = Some("An unfinished stroke is retained. Return to its original account and canvas to save it.".into());
        }
    }
    pub(crate) fn drawing_snapshot(&self) -> DrawingSnapshot {
        DrawingSnapshot { draft: self.draft.clone() }
    }
    pub(crate) fn prepare_close(&mut self) {
        self.cancel_gesture_for_switch();
    }
}

/// Non-default Komaphone local view preferences stored in `Preferences::komaphone_view`.
/// `Value::Null` when everything matches the defaults.
fn remembered_view_prefs(app: &PhotocraftApp) -> Value {
    let mut map = serde_json::Map::new();
    if app.ui.world.sidebar_collapsed {
        map.insert("worldSidebarCollapsed".into(), Value::Bool(true));
    }
    if !app.ui.world.show_peer_labels {
        map.insert("worldShowPeerLabels".into(), Value::Bool(false));
    }
    if app.ui.world.fill_tolerance != 32 {
        map.insert("worldFillTolerance".into(), Value::from(app.ui.world.fill_tolerance));
    }
    if app.ui.world.fill_expand != 0 {
        map.insert("worldFillExpand".into(), Value::from(app.ui.world.fill_expand.min(2)));
    }
    if !app.ui.world.fill_anti_alias {
        map.insert("worldFillAntiAlias".into(), Value::Bool(false));
    }
    if app.ui.world.fill_all_layers {
        map.insert("worldFillAllLayers".into(), Value::Bool(true));
    }
    crate::komaphone_presets::write_to_view_prefs(&app.ui.komaphone.dock, &app.ui.komaphone.quick_wheel, &mut map);
    app.ui.world.folders.write_to_view_prefs(&mut map);
    if map.is_empty() { Value::Null } else { Value::Object(map) }
}

/// Persist local Komaphone view preferences (shared-canvas sidebar collapse, peer name labels,
/// paint-bucket fill options, stacked dock splits, recent colors, preset favorites/tags, and
/// per-preset overrides) once the pointer is released. Never synced to the server or other users.
pub(crate) fn persist_view_prefs(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if ctx.input(|i| i.pointer.any_down()) {
        return;
    }
    let fill_opts = (app.ui.world.fill_tolerance, app.ui.world.fill_expand.min(2), app.ui.world.fill_anti_alias, app.ui.world.fill_all_layers);
    let sig = app.ui.komaphone.dock.persistence_sig(
        app.ui.world.sidebar_collapsed,
        app.ui.world.show_peer_labels,
        fill_opts,
        &app.ui.komaphone.quick_wheel.recent_colors,
        &app.ui.world.folders,
    );
    if app.ui.komaphone.dock.last_saved_sig == Some(sig) {
        return;
    }
    let now = remembered_view_prefs(app);
    if app.session.prefs().komaphone_view != now {
        app.session.prefs.edit(|p| p.komaphone_view = now);
        ctx.request_repaint();
    }
    app.ui.komaphone.dock.last_saved_sig = Some(sig);
}

/// Restore local Komaphone view preferences at launch; invalid or unexpected values keep defaults.
pub(crate) fn restore_view_prefs(app: &mut PhotocraftApp) {
    let saved = app.session.prefs().komaphone_view.clone();
    if !saved.is_null() && !saved.is_object() {
        log::warn!("Preferences: komaphoneView is not an object; using defaults");
        crate::komaphone_presets::acknowledge_brush_state(app);
        return;
    }
    if let Some(collapsed) = saved.get("worldSidebarCollapsed").and_then(Value::as_bool) {
        app.ui.world.sidebar_collapsed = collapsed;
    }
    if let Some(show_labels) = saved.get("worldShowPeerLabels").and_then(Value::as_bool) {
        app.ui.world.show_peer_labels = show_labels;
    }
    if let Some(tol) = saved.get("worldFillTolerance").and_then(Value::as_u64).and_then(|v| u8::try_from(v).ok()) {
        app.ui.world.fill_tolerance = tol;
    }
    if let Some(exp) = saved.get("worldFillExpand").and_then(Value::as_u64).filter(|&v| v <= 2) {
        app.ui.world.fill_expand = exp as u8;
    }
    if let Some(aa) = saved.get("worldFillAntiAlias").and_then(Value::as_bool) {
        app.ui.world.fill_anti_alias = aa;
    }
    if let Some(all_layers) = saved.get("worldFillAllLayers").and_then(Value::as_bool) {
        app.ui.world.fill_all_layers = all_layers;
    }
    if saved.is_object() {
        crate::komaphone_presets::restore_from_view_prefs(&saved, &mut app.ui.komaphone.dock, &mut app.ui.komaphone.quick_wheel);
        app.ui.world.folders = WorldFoldersStore::restore_from_view_prefs(&saved);
    } else {
        app.ui.world.folders = WorldFoldersStore::default();
    }
    crate::komaphone_presets::acknowledge_brush_state(app);
}
pub(crate) fn can_retry_unfinished(app: &PhotocraftApp) -> bool {
    app.ui.world.draft.as_ref().is_some_and(|draft| {
        !draft.submitted
            && app.session.worlds.active_account() == Some(&draft.account)
            && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == draft.stroke.viewport.camera.canvas)
    })
}
pub(crate) fn retry_unfinished(app: &mut PhotocraftApp) {
    input::finish(app);
}
/// Whether the Shared Canvas right dock is currently visible (honors persisted `!sidebar_collapsed`).
pub(crate) fn is_right_dock_visible(app: &PhotocraftApp) -> bool {
    !app.ui.world.sidebar_collapsed
}

/// Show or hide the Shared Canvas right dock.
pub(crate) fn set_right_dock_visible(app: &mut PhotocraftApp, visible: bool) {
    app.ui.world.sidebar_collapsed = !visible;
}

pub(super) const WORLD_NOTICE_TTL_SECS: f64 = 12.0;

pub(super) fn clear_world_notice(app: &mut PhotocraftApp) {
    app.session.worlds.notice = None;
    app.ui.world.notice_seen = None;
}

fn sync_world_notice(app: &mut PhotocraftApp, ctx: &egui::Context, now: f64) {
    const GENERIC_TRASH_PREFIX: &str = "Canvas moved to Trash.";
    if let Some(current) = app.session.worlds.notice.as_deref()
        && let Some(rest) = current.strip_prefix(GENERIC_TRASH_PREFIX)
        && let Some(name) = app.ui.world.last_deleted_name.take().or_else(|| app.ui.world.last_active_name.clone())
        && !name.trim().is_empty()
    {
        let trimmed = name.trim();
        let enriched = format!("\"{trimmed}\" moved to Trash.{rest}");
        app.session.worlds.notice = Some(enriched);
    }
    let Some(text) = app.session.worlds.notice.clone().filter(|s| !s.is_empty()) else {
        app.ui.world.notice_seen = None;
        return;
    };
    match app.ui.world.notice_seen.as_ref() {
        Some((prev, since)) if prev == &text => {
            let elapsed = (now - *since).max(0.0);
            if elapsed >= WORLD_NOTICE_TTL_SECS {
                clear_world_notice(app);
            } else {
                let wait = (WORLD_NOTICE_TTL_SECS - elapsed).clamp(0.05, WORLD_NOTICE_TTL_SECS);
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
            }
        }
        _ => {
            app.ui.world.notice_seen = Some((text, now));
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(WORLD_NOTICE_TTL_SECS));
        }
    }
}

pub(super) fn run(app: &mut PhotocraftApp, id: &str, params: Value) -> bool {
    if matches!(id, "komaphone.world.open" | "komaphone.world.create") {
        layers_panel::flush_pending_layer_edits_now(app);
    }
    if let Some(reason) = app.session.disabled_reason_with(id, &params) {
        if id == "komaphone.world.delete" {
            app.ui.world.last_deleted_name = None;
        }
        app.ui.world.message = Some(reason);
        return false;
    }
    match app.run(id, params) {
        Ok(_) => {
            app.ui.world.message = None;
            if matches!(id, "komaphone.world.create" | "komaphone.world.open") {
                clear_world_notice(app);
            }
            true
        }
        Err(error) => {
            if id == "komaphone.world.delete" {
                app.ui.world.last_deleted_name = None;
            }
            let prefix = format!("command `{id}` is not available right now: ");
            let clean = error.strip_prefix(&prefix).unwrap_or(&error).to_owned();
            app.ui.world.message = Some(clean);
            false
        }
    }
}
pub(super) fn remember(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}
pub(super) fn button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, id: &str, params: Value, enabled: bool) {
    let response = ui.add_enabled(enabled && app.session.is_enabled(id), egui::Button::new(label));
    remember(ui, id, &response);
    if response.clicked() && (id == "komaphone.world.export.cancel" || !app.ui.world.unfinished()) {
        run(app, id, params);
    }
}
pub fn open(app: &mut PhotocraftApp) {
    if app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before opening canvases.".into());
        return;
    }
    app.ui.world.open = true;
    app.ui.world.canvas_gallery_open = false;
    app.ui.world.share_modal_open = false;
    app.ui.canvas.open = false;
    app.ui.gallery.open = false;
    app.ui.rooms.open = false;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    if !app.ui.world.unfinished() {
        if app.ui.world.tool == WorldTool::Blender {
            app.ui.world.tool = WorldTool::Brush;
        }
        crate::komaphone_workspace::sanitize_komaphone_brush(app);
    }
    if app.session.worlds.is_local() {
        if app.session.worlds.ready() {
            run(app, "komaphone.world.list", json!({}));
            run(app, "komaphone.world.trash", json!({}));
        }
    } else if app.session.worlds.connected() {
        run(app, "komaphone.world.list", json!({}));
        run(app, "komaphone.world.people", json!({}));
    }
}

/// Open the Canvases workspace directly in `WorldMode::Local` (works 100% offline/signed out).
pub fn open_local(app: &mut PhotocraftApp) {
    if app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before opening Local Canvases.".into());
        return;
    }
    if app.ui.world.unfinished() {
        app.ui.world.message = Some("Finish the current stroke before switching to Local Canvases.".into());
        return;
    }
    if !app.session.worlds.is_local()
        && let Err(error) = app.run("komaphone.world.mode", json!({"mode": "local"}))
    {
        app.ui.status = error;
        app.ui.status_error = true;
        return;
    }
    open(app);
}

/// Open the Canvases workspace directly in `WorldMode::Shared`.
pub fn open_shared(app: &mut PhotocraftApp) {
    if app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before opening Shared Canvases.".into());
        return;
    }
    if app.ui.world.unfinished() {
        app.ui.world.message = Some("Finish the current stroke before switching to Shared Canvases.".into());
        return;
    }
    if app.session.worlds.is_local()
        && let Err(error) = app.run("komaphone.world.mode", json!({"mode": "shared"}))
    {
        app.ui.status = error;
        app.ui.status_error = true;
        return;
    }
    open(app);
}

/// Start copying a Shared Canvas to Local PC storage, automatically opening the canvas first if needed
/// and auto-filing the completed local copy into `target_folder_id` under `local_account.profile`.
pub(super) fn begin_copy_to_local(app: &mut PhotocraftApp, canvas: CanvasId, name: String, target_folder_id: Option<String>) {
    if app.session.worlds.is_local() || app.ui.world.unfinished() {
        return;
    }
    if !app.session.worlds.local_available() || app.session.worlds.local_account.is_none() {
        app.ui.world.message = Some("Local canvas storage is unavailable.".into());
        return;
    }
    if app.session.worlds.copy_to_local.as_ref().is_some_and(|s| s.busy) {
        app.ui.world.message = Some("A copy to Local is already in progress.".into());
        return;
    }
    app.ui.world.copy_completed_notice = None;
    app.session.worlds.clear_copy_to_local();
    let already_open = app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas);
    if already_open {
        if run(app, "komaphone.world.copyToLocal", json!({ "canvas": canvas })) {
            app.ui.world.pending_copy_to_local = Some(PendingCopyToLocal { source_canvas: canvas, source_name: name, target_folder_id, dispatched: true });
        }
    } else if run(app, "komaphone.world.open", json!({ "canvas": canvas })) {
        app.ui.world.pending_copy_to_local = Some(PendingCopyToLocal { source_canvas: canvas, source_name: name, target_folder_id, dispatched: false });
    }
}

/// Switch cleanly into `WorldMode::Local` and open a freshly copied Local Canvas immediately.
pub(super) fn open_copied_local_canvas(app: &mut PhotocraftApp, local_canvas: CanvasId, folder_id: Option<String>) {
    if app.ui.world.unfinished() {
        app.ui.world.message = Some("Finish the current stroke before opening the Local copy.".into());
        return;
    }
    app.ui.world.copy_completed_notice = None;
    app.session.worlds.clear_copy_to_local();
    let switched = if app.session.worlds.is_local() { true } else { run(app, "komaphone.world.mode", json!({ "mode": "local" })) };
    if switched {
        sync_account_transition(app);
        if let Some(fid) = folder_id {
            app.ui.world.folder_ui.view = FolderView::Folder(fid);
        }
        run(app, "komaphone.world.list", json!({}));
        run(app, "komaphone.world.trash", json!({}));
        run(app, "komaphone.world.open", json!({ "canvas": local_canvas }));
        app.ui.world.canvas_gallery_open = false;
    }
}

pub(crate) fn source_from_gallery_into(app: &mut PhotocraftApp, still: bool, target: Option<CanvasId>) {
    use photocraft_engine::party::{gallery::GalleryContent, room::RevealedEntry};
    let Some(manifest) = app.session.gallery.active.clone() else { return };
    let GalleryContent::Game { room } = &manifest.content else { return };
    let Some(game) = room.reveal.first().map(|entry| match entry {
        RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment.id.game,
    }) else {
        return;
    };
    let (Ok(room), Ok(game)) = (scene::shared::SourceId::new(room.id.as_str()), scene::shared::SourceId::new(game.as_str())) else { return };
    open_shared(app);
    if app.ui.world.open {
        app.ui.world.source = Some(scene::world_protocol::GameMediaSource {
            room,
            game,
            chain: app.ui.gallery.chain,
            frame: still.then_some(u16::from(app.ui.gallery.frame)),
            fps: app.ui.gallery.fps,
            looping: app.ui.gallery.looping,
        });
        if let Some(canvas) = target
            && app.session.worlds.active.as_ref().map(|active| active.info.canvas) != Some(canvas)
        {
            run(app, "komaphone.world.open", json!({"canvas": canvas}));
        }
        if app.ui.world.source.is_some() {
            app.ui.world.active_drawer = WorldDockTab::World;
            set_right_dock_visible(app, true);
        }
    }
}
pub(crate) fn refresh_locked_width_from_brush(app: &mut PhotocraftApp) {
    let size = app.session.tools.brush.size;
    app.ui.world.last_locked_brush_size = Some(size);
    if app.ui.world.tools.lock_width
        && let Some(active) = app.session.worlds.active.as_ref()
    {
        let cam = &active.viewer.camera;
        app.ui.world.world_locked_width = Some((cam.region.depth, f64::from(size) / cam.zoom));
    } else if !app.ui.world.tools.lock_width {
        app.ui.world.world_locked_width = None;
    }
}

pub(super) fn sync_lock_width(app: &mut PhotocraftApp, idle: bool, lock_width: bool, changed: bool, size_changed: bool) {
    let brush_size_changed_externally = app.ui.world.last_locked_brush_size != Some(app.session.tools.brush.size);
    if idle && (changed || size_changed || (lock_width && (app.ui.world.world_locked_width.is_none() || brush_size_changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_width_from_brush(app);
        if !lock_width {
            app.ui.world.line_locked_width = None;
            app.ui.world.shape_locked_width = None;
        }
    }
}

pub(crate) fn refresh_locked_line_width(app: &mut PhotocraftApp) {
    app.ui.world.line.sanitize();
    let size = app.ui.world.line.weight;
    app.ui.world.last_locked_line_weight = Some(size);
    if app.ui.world.tools.lock_width
        && let Some(active) = app.session.worlds.active.as_ref()
        && active.viewer.camera.zoom.is_finite()
        && active.viewer.camera.zoom > 0.0
    {
        let cam = &active.viewer.camera;
        app.ui.world.line_locked_width = Some((cam.region.depth, f64::from(size) / cam.zoom));
    } else if !app.ui.world.tools.lock_width {
        app.ui.world.line_locked_width = None;
    }
}

pub(super) fn sync_line_lock_width(app: &mut PhotocraftApp, idle: bool, lock_width: bool, changed: bool, size_changed: bool) {
    let changed_externally = app.ui.world.last_locked_line_weight != Some(app.ui.world.line.weight);
    if idle && (changed || size_changed || (lock_width && (app.ui.world.line_locked_width.is_none() || changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_line_width(app);
        if !lock_width {
            app.ui.world.world_locked_width = None;
            app.ui.world.shape_locked_width = None;
        }
    }
}

pub(crate) fn refresh_locked_shape_width(app: &mut PhotocraftApp) {
    app.ui.world.shape.sanitize();
    let size = app.ui.world.shape.stroke_width;
    app.ui.world.last_locked_shape_width = Some(size);
    if app.ui.world.tools.lock_width
        && let Some(active) = app.session.worlds.active.as_ref()
        && active.viewer.camera.zoom.is_finite()
        && active.viewer.camera.zoom > 0.0
    {
        let cam = &active.viewer.camera;
        app.ui.world.shape_locked_width = Some((cam.region.depth, f64::from(size) / cam.zoom));
    } else if !app.ui.world.tools.lock_width {
        app.ui.world.shape_locked_width = None;
    }
}

pub(super) fn sync_shape_lock_width(app: &mut PhotocraftApp, idle: bool, lock_width: bool, changed: bool, size_changed: bool) {
    let changed_externally = app.ui.world.last_locked_shape_width != Some(app.ui.world.shape.stroke_width);
    if idle && (changed || size_changed || (lock_width && (app.ui.world.shape_locked_width.is_none() || changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_shape_width(app);
        if !lock_width {
            app.ui.world.world_locked_width = None;
            app.ui.world.line_locked_width = None;
        }
    }
}

use collaborators::offscreen_peer_indicators;

pub(super) fn fly_to_peer_camera(app: &mut PhotocraftApp, camera: &Camera) -> bool {
    let Some(active) = app.session.worlds.active.as_ref() else {
        return false;
    };
    if camera.canvas != active.info.canvas || scene::coordinates::validate_camera(camera).is_err() {
        return false;
    }
    let from = active.viewer.camera.clone();
    if scene::coordinates::flight(&from, camera, 0.5).is_err() {
        return false;
    }
    app.session.worlds.tour_playback = None;
    app.session.worlds.flight = Some(photocraft_engine::canvases::Flight { from, to: camera.clone(), elapsed: 0.0, duration: 1.0, paused: false });
    app.ui.world.message = None;
    true
}

/// Clears tracked hit-rects and closes popovers for all Shared Canvas chrome, dock, and modals.
pub(crate) fn forget_controls(ctx: &egui::Context) {
    hud::forget_hud_controls(ctx);
    panels::forget_dock_rects(ctx, true);
    modals::forget_modal_rects(ctx);
    line::clear_preview_cache(ctx);
    shape::clear_preview_cache(ctx);
}

/// Clears transient modal/draft flags and tracked hit-rects when Shared Canvases are closed.
pub(crate) fn clear_closed_state(app: &mut PhotocraftApp, ctx: &egui::Context) {
    layers_panel::flush_pending_layer_edits_now(app);
    app.ui.world.canvas_gallery_open = false;
    app.ui.world.share_modal_open = false;
    app.ui.world.pending_trash = None;
    app.ui.world.pending_purge = None;
    app.ui.world.pending_copy_to_local = None;
    app.ui.world.dock_new_local_folder = None;
    app.ui.world.dock_new_local_folder_error = None;
    app.ui.world.line_draft = None;
    app.ui.world.shape_draft = None;
    app.ui.world.last_stroke_end = None;
    app.ui.world.dismiss_pointer = None;
    app.ui.world.popup_open_at_frame_start = false;
    app.ui.world.gallery_trash_open = false;
    app.ui.world.folder_ui.clear_inline_editors();
    forget_controls(ctx);
    crate::komaphone_dock::forget_preset_rects(ctx, &app.session.tools.presets);
}

pub fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if app.ui.world.close_prompt {
        ui.disable();
    }
    app.ui.komaphone.studio_mode = true;
    sync(app, ui);
    app.ui.world.popup_open_at_frame_start = egui::Popup::is_any_open(ui.ctx());
    let tokens = Tokens::get(ui.ctx());
    hud::top_bar(app, ui);
    let has_canvas = app.session.worlds.ready() && app.session.worlds.active.is_some();
    if has_canvas {
        hud::left_tool_rail(app, ui);
        panels::right_dock(app, ui);
    } else {
        hud::forget_canvas_controls(ui.ctx());
        panels::forget_dock_rects(ui.ctx(), true);
        crate::komaphone_dock::forget_preset_rects(ui.ctx(), &app.session.tools.presets);
    }
    let mut canvas_rect: Option<Rect> = None;
    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
        if has_canvas {
            canvas_rect = Some(drawing_area(app, ui));
        } else {
            hud::disconnected_or_empty_state(app, ui);
        }
    });
    if let Some(rect) = canvas_rect {
        hud::floating_overlays(app, ui.ctx(), rect);
    } else {
        hud::floating_toast_only(app, ui.ctx(), ui.ctx().content_rect());
    }
    modals::show(app, ui.ctx());
    invite_preview_modal(app, ui.ctx());
    if !app.ui.world.open {
        clear_closed_state(app, ui.ctx());
    }
}

fn invite_preview_modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let Some(preview) = app.session.worlds.invite_preview.clone() else {
        crate::komaphone_workspace::forget_rects(ctx, ["world.invitePreview.join", "world.invitePreview.cancel"]);
        return;
    };
    let tokens = Tokens::get(ctx);
    let mut close_cancel = false;
    let mut do_join = false;
    let idle = !app.ui.world.unfinished();
    egui::Modal::new(egui::Id::unique("world-invite-preview")).show(ctx, |ui| {
        ui.set_min_width(340.0);
        ui.set_max_width(420.0);
        ui.heading("Join shared canvas");
        ui.add_space(6.0);
        ui.strong(&preview.name);
        ui.add_space(4.0);
        ui.label(format!("Owner: {}", preview.owner_label));
        let members_text = if preview.member_count == 1 { "1 member".to_owned() } else { format!("{} members", preview.member_count) };
        ui.label(format!("Members: {members_text}"));
        let endpoint = preview.endpoint.as_deref().or(app.ui.world.pending_invite_endpoint.as_deref()).unwrap_or("Connected service");
        ui.label(format!("Endpoint: {endpoint}"));
        if let (Some(requested), Some(active)) = (app.ui.world.pending_invite_endpoint.as_deref(), preview.endpoint.as_deref())
            && !requested.eq_ignore_ascii_case(active)
        {
            ui.add_space(4.0);
            ui.colored_label(tokens.warning, format!("Note: link specified {requested}; previewing via your signed-in endpoint {active}."));
        }
        let expires = crate::komaphone_time::format_unix_ms(preview.expires_at_ms);
        let exp_resp = ui.label(format!("Expires: {}", expires.display));
        if let Some(tooltip) = &expires.tooltip {
            exp_resp.on_hover_text(tooltip);
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let can_join = idle && !preview.code_or_token.is_empty();
            let join_resp = ui.add_enabled(can_join, egui::Button::new("Join"));
            remember(ui, "world.invitePreview.join", &join_resp);
            if join_resp.clicked() {
                do_join = true;
            }
            let cancel_resp = ui.button("Cancel");
            remember(ui, "world.invitePreview.cancel", &cancel_resp);
            if cancel_resp.clicked() {
                close_cancel = true;
            }
        });
    });
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close_cancel = true;
    }
    if do_join {
        if run(app, "komaphone.world.accept", json!({"code_or_token": preview.code_or_token})) {
            app.ui.world.accept_code.clear();
            app.ui.world.pending_invite_endpoint = None;
        }
    } else if close_cancel {
        let _ = app.run("komaphone.world.previewInvite.cancel", json!({}));
        app.ui.world.pending_invite_endpoint = None;
    }
}
fn sync_pending_state(app: &mut PhotocraftApp) {
    sync_account_transition(app);
    let current_world_err = app.session.worlds.error.clone();
    if current_world_err.is_none()
        && let Some(prev) = app.ui.world.last_world_error.take()
        && app.ui.world.message.as_ref() == Some(&prev)
    {
        app.ui.world.message = None;
    } else {
        app.ui.world.last_world_error = current_world_err;
    }
    if let Some(created_canvas) = app.ui.world.pending_create_canvas {
        let confirmed = app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == created_canvas)
            || app.session.worlds.items.iter().any(|item| item.canvas == created_canvas);
        if confirmed {
            if let Some((profile, pending_canvas, folder_id)) = app.ui.world.folder_ui.pending_create_canvas_folder.take()
                && pending_canvas == created_canvas
                && app.session.worlds.active_account().is_some_and(|a| a.profile == profile)
            {
                let live: Vec<CanvasId> = app.session.worlds.items.iter().map(|i| i.canvas).collect();
                let _ = app.ui.world.folders.assign_canvas(profile, created_canvas, Some(&folder_id), &live);
            }
            app.ui.world.name.clear();
            app.ui.world.pending_create_canvas = None;
        } else if app.session.worlds.error.is_some() {
            app.ui.world.pending_create_canvas = None;
            app.ui.world.folder_ui.pending_create_canvas_folder = None;
        }
    }
    sync_copy_to_local_state(app);
    if !app.session.worlds.is_local()
        && app.session.worlds.connected()
        && let Some(join) = app.ui.world.pending_deep_link.take()
    {
        app.ui.world.accept_code = join.code_or_token.clone();
        app.ui.world.pending_invite_endpoint = join.endpoint.clone();
        run(app, "komaphone.world.previewInvite", json!({"code_or_token": join.code_or_token}));
    }
}

fn sync_copy_to_local_state(app: &mut PhotocraftApp) {
    if let Some(pending) = app.ui.world.pending_copy_to_local.clone() {
        if app.session.worlds.is_local() || !app.session.worlds.connected() {
            app.ui.world.pending_copy_to_local = None;
        } else if !pending.dispatched {
            let active_ready = app
                .session
                .worlds
                .active
                .as_ref()
                .is_some_and(|a| a.info.canvas == pending.source_canvas && a.pending == 0 && !app.session.worlds.has_pending_edits());
            if active_ready {
                if run(app, "komaphone.world.copyToLocal", json!({ "canvas": pending.source_canvas })) {
                    if let Some(entry) = app.ui.world.pending_copy_to_local.as_mut() {
                        entry.dispatched = true;
                    }
                } else {
                    app.ui.world.pending_copy_to_local = None;
                }
            } else if app.session.worlds.error.is_some() && !app.session.worlds.busy() && app.session.worlds.requests_pending() == 0 {
                app.ui.world.pending_copy_to_local = None;
            }
        } else if let Some(status) = app.session.worlds.copy_to_local.clone() {
            if let Some(done) = status.done
                && done.source_canvas == pending.source_canvas
            {
                let mut folder_name = None;
                if let (Some(fid), Some(local_acct)) = (pending.target_folder_id.as_deref(), app.session.worlds.local_account.as_ref())
                    && app.ui.world.folders.assign_canvas(local_acct.profile, done.local_canvas, Some(fid), &[]).is_ok()
                {
                    folder_name = app.ui.world.folders.folder_by_id(local_acct.profile, fid).map(|f| f.name.clone());
                }
                app.ui.world.copy_completed_notice = Some(CopyCompletedNotice {
                    source_canvas: done.source_canvas,
                    local_canvas: done.local_canvas,
                    name: done.name,
                    folder_id: pending.target_folder_id,
                    folder_name,
                });
                app.ui.world.pending_copy_to_local = None;
            } else if !status.busy {
                app.ui.world.pending_copy_to_local = None;
            }
        } else {
            app.ui.world.pending_copy_to_local = None;
        }
    }

    match app.session.worlds.copy_to_local.as_ref().and_then(|s| s.done.as_ref()) {
        Some(done) if app.ui.world.copy_completed_notice.as_ref().is_none_or(|n| n.local_canvas != done.local_canvas) => {
            app.ui.world.copy_completed_notice = Some(CopyCompletedNotice {
                source_canvas: done.source_canvas,
                local_canvas: done.local_canvas,
                name: done.name.clone(),
                folder_id: None,
                folder_name: None,
            });
        }
        None if app.session.worlds.copy_to_local.is_none() => {
            app.ui.world.copy_completed_notice = None;
        }
        _ => {}
    }
}

fn sync_review_history_backfill(app: &mut PhotocraftApp) {
    let review_history_needed = app.session.worlds.active.as_ref().and_then(|active| {
        let interval = active.viewer.review.as_ref()?.interval.as_ref()?;
        (interval.total_revisions() > 0 && !active.canonical.has_full_history()).then_some((
            app.session.worlds.activation,
            active.info.canvas,
            interval.end_inclusive,
        ))
    });
    if let Some(key @ (_, canvas, _)) = review_history_needed {
        if app.ui.world.history_backfill_key != Some(key) && !app.session.worlds.worker_stopped() {
            app.ui.world.history_backfill_key = Some(key);
            if let Err(error) = app.session.world_ensure_full_history(canvas) {
                app.ui.world.message = Some(error.to_string());
            }
        }
    } else if app.session.worlds.active.as_ref().is_none_or(|a| {
        a.canonical.has_full_history() || a.viewer.review.as_ref().is_none_or(|r| r.interval.as_ref().is_none_or(|iv| iv.total_revisions() == 0))
    }) {
        app.ui.world.history_backfill_key = None;
    }
}

fn sync_notices_peers_and_layers(app: &mut PhotocraftApp, ctx: &egui::Context, selected: Option<CanvasId>, now: f64) {
    if let Some(active) = app.session.worlds.active.as_ref() {
        app.ui.world.last_active_name = Some(active.info.name.clone());
    }
    if app.ui.world.pending_trash.as_ref().is_some_and(|pending| selected != Some(pending.canvas)) {
        app.ui.world.pending_trash = None;
    }
    sync_world_notice(app, ctx, now);
    collaborators::sync_peer_away(app, selected, now);
    layers_panel::flush_due_layer_edits(app, ctx, now);
}

fn sync(app: &mut PhotocraftApp, ui: &egui::Ui) {
    sync_pending_state(app);
    if !app.ui.world.unfinished() && app.ui.world.tool == WorldTool::Blender {
        app.ui.world.tool = WorldTool::Brush;
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(blender) = app.world_render.live_blender.as_deref_mut() {
        blender.ensure_wakeup(ui.ctx());
    }
    #[cfg(not(target_arch = "wasm32"))]
    input::poll_pending_blender(app, ui.ctx());
    #[cfg(not(target_arch = "wasm32"))]
    let cur_scope_gen = app.world_render.tile_manager_scope_gen();
    #[cfg(target_arch = "wasm32")]
    let cur_scope_gen = 0u64;
    let selected = app.session.worlds.active.as_ref().map(|a| a.info.canvas);
    if app.ui.world.selected != selected {
        app.ui.world.selected = selected;
        app.ui.world.rename = app.session.worlds.active.as_ref().map_or_else(String::new, |a| a.info.name.clone());
        app.ui.world.pan = None;
        app.ui.world.brush_resize = None;
        app.ui.world.line_draft = None;
        app.ui.world.shape_draft = None;
        app.ui.world.view_save_due = None;
        app.ui.world.blender_active = false;
        app.ui.world.retained_visual_drafts.retain(|entry| Some(entry.draft.stroke.viewport.camera.canvas) == selected);
        app.ui.world.cursor_toast = None;
        #[cfg(not(target_arch = "wasm32"))]
        app.world_render.clear_live_blender();
        app.ui.world.renaming_layer = None;
        app.ui.world.layer_opacity_drag = None;
        app.ui.world.pending_trash = None;
        app.ui.world.pending_layer_opacity = None;
        app.ui.world.pending_layer_order = None;
        app.ui.world.last_stroke_end = None;
        app.ui.world.last_presence = None;
        app.ui.world.peer_away.clear();
        if let Some(draft) = app.ui.world.draft.as_mut() {
            draft.drawing = false;
        }
        app.ui.world.tour_stops.clear();
        app.ui.world.tour_edit = None;
        app.ui.world.export_tour = None;
        app.ui.world.highlights = Default::default();
        app.ui.world.history_backfill_key = None;
        if selected.is_some() {
            app.ui.world.last_deleted_name = None;
            clear_world_notice(app);
            if !app.session.worlds.is_local() {
                run(app, "komaphone.world.members", json!({}));
                run(app, "komaphone.world.people", json!({}));
            }
        }
    }
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.active_account() == Some(&draft.account)
    {
        let canvas = draft.stroke.viewport.camera.canvas;
        let in_display = app
            .session
            .worlds
            .active
            .as_ref()
            .is_some_and(|a| a.info.canvas == canvas && a.display.canvas == canvas && a.display.strokes.contains_key(&draft.id));
        if app.session.worlds.durable_strokes.contains(&(canvas, draft.id)) || in_display {
            if let Some(taken) = app.ui.world.draft.take() {
                #[cfg(not(target_arch = "wasm32"))]
                let rendered = app.world_render.stroke_tiles_rendered(canvas, taken.id);
                #[cfg(target_arch = "wasm32")]
                let rendered = true;
                if !rendered {
                    if app.ui.world.retained_visual_drafts.len() >= 16 {
                        app.ui.world.retained_visual_drafts.remove(0);
                    }
                    app.ui.world.retained_visual_drafts.push(RetainedVisualDraft {
                        scope_gen: cur_scope_gen,
                        draft: taken,
                        retained_at: web_time::Instant::now(),
                    });
                }
            }
        } else if let Some(draft) = app.ui.world.draft.as_mut()
            && draft.submitted
            && !draft.drawing
            && (!app.session.worlds.has_pending_edits() || app.session.worlds.worker_stopped())
        {
            // No local edit remains in flight (and the stroke wasn't recorded in `durable_strokes`
            // or `display`), so even if a subsequent `Event::State` cleared `worlds.error`, drop
            // `submitted` so the draft surfaces honestly as stranded instead of wedging silently.
            draft.submitted = false;
        }
    }
    app.ui.world.retained_visual_drafts.retain(|entry| {
        let canvas = entry.draft.stroke.viewport.camera.canvas;
        let same_account = app.session.worlds.active_account() == Some(&entry.draft.account);
        let same_canvas = app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas);
        let same_scope = entry.scope_gen == 0 || entry.scope_gen == cur_scope_gen;
        let within_ttl = entry.retained_at.elapsed() < std::time::Duration::from_secs(5);
        let undone =
            app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas && a.display.strokes.get(&entry.draft.id).is_some_and(|s| !s.visible));
        #[cfg(not(target_arch = "wasm32"))]
        let rendered = app.world_render.stroke_tiles_rendered(canvas, entry.draft.id);
        #[cfg(target_arch = "wasm32")]
        let rendered = true;
        same_account && same_canvas && same_scope && within_ttl && !undone && !rendered
    });
    if let Some(min_remaining) =
        app.ui.world.retained_visual_drafts.iter().map(|entry| std::time::Duration::from_secs(5).saturating_sub(entry.retained_at.elapsed())).min()
    {
        ui.ctx().request_repaint_after(min_remaining.max(std::time::Duration::from_millis(1)));
    }
    let now = ui.input(|input| input.time);
    let delta = app.ui.world.last_time.replace(now).map_or(0.0, |last| (now - last).clamp(0.0, 0.25));
    sync_notices_peers_and_layers(app, ui.ctx(), selected, now);
    let ms = (delta * 1000.0) as u64;
    let mut arrived = false;
    if app.session.worlds.tour_playback.is_some() {
        app.session.worlds.flight = None;
    }
    if let Some(flight) = app.session.worlds.flight.as_mut()
        && !flight.paused
    {
        flight.elapsed = (flight.elapsed + delta).min(flight.duration);
        let progress = if flight.duration > 0.0 { flight.elapsed / flight.duration } else { 1.0 };
        match scene::coordinates::flight(&flight.from, &flight.to, progress) {
            Ok(camera) => {
                if let Some(active) = app.session.worlds.active.as_mut() {
                    active.viewer.camera = camera;
                }
                arrived = progress >= 1.0;
            }
            Err(error) => {
                app.ui.world.message = Some(error.to_string());
                arrived = true;
            }
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    if arrived {
        app.session.worlds.flight = None;
        if let Err(error) = app.session.world_save_view() {
            app.ui.world.message = Some(error.to_string());
        }
    }
    sync_review_history_backfill(app);
    advance_review_playback(app, ui, ms);
    if let Some(active) = app.session.worlds.active.as_mut()
        && let Some(playback) = app.session.worlds.tour_playback.as_mut()
    {
        if let Some(tour) = active.display.tours.get(&playback.tour) {
            match playback.advance(tour, ms) {
                Ok(frame) => active.viewer.camera = frame.camera,
                Err(error) => {
                    playback.playing = false;
                    app.ui.world.message = Some(error.to_string());
                }
            }
            if playback.playing {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
            }
        } else {
            app.session.worlds.tour_playback = None;
            app.ui.world.message = Some("This tour was removed. Your current view is unchanged.".into());
        }
    }
    if now >= app.ui.world.next_view_checkpoint
        && app.session.worlds.view_needs_save()
        && app.session.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some()))
    {
        app.ui.world.next_view_checkpoint = now + 0.5;
        if let Err(error) = app.session.world_save_view() {
            app.ui.world.message = Some(error.to_string());
        }
    }
    if let Some(due) = app.ui.world.view_save_due {
        if app.ui.world.pan.is_none() && now >= due {
            app.ui.world.view_save_due = None;
            if app.session.worlds.view_needs_save()
                && let Err(error) = app.session.world_save_view()
            {
                app.ui.world.message = Some(error.to_string());
            }
        } else {
            let wait = (due - now).clamp(0.016, 0.30);
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
    }
}

fn advance_review_playback(app: &mut PhotocraftApp, ui: &egui::Ui, ms: u64) {
    let review_meta = app.session.worlds.active.as_ref().and_then(|active| {
        let interval = active.viewer.review.as_ref()?.interval.as_ref()?;
        Some((active.info.canvas, interval.end_inclusive, interval.position, interval.playing))
    });
    #[cfg(not(target_arch = "wasm32"))]
    let review_ready = review_meta.is_some_and(|(_, end, pos, _)| app.world_render.review_settled_for(end, pos));
    #[cfg(target_arch = "wasm32")]
    let review_ready = true;
    if review_meta.is_some_and(|(_, _, _, playing)| playing) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    let review_advance_ms = app.ui.world.tick_review_clock(review_meta, ms, review_ready);
    if review_advance_ms == 0 {
        return;
    }
    if let Some(active) = app.session.worlds.active.as_mut()
        && let Some(review) = active.viewer.review.as_mut()
        && review.interval.is_some()
    {
        match review.advance(review_advance_ms, active.canonical.revision) {
            Ok(()) => {
                if let Some(interval) = review.interval.as_ref() {
                    if interval.playing {
                        app.ui.world.review_clock_pos = Some((active.info.canvas, interval.end_inclusive, interval.position));
                        if app.ui.world.review_pending_ms > 0 {
                            ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
                        }
                    } else {
                        app.ui.world.review_clock_pos = None;
                        app.ui.world.review_pending_ms = 0;
                    }
                }
            }
            Err(error) => {
                app.ui.world.message = Some(error.to_string());
            }
        }
    }
}
pub(super) fn layer_meta(app: &PhotocraftApp, layer: u8) -> Option<&scene::shared::WorldLayer> {
    app.session.worlds.active.as_ref()?.display.layers.get(usize::from(layer))
}

pub(super) fn active_layer_edit_error(app: &PhotocraftApp) -> Result<u8, &'static str> {
    let Some(active) = app.session.worlds.active.as_ref() else {
        return Err("Open a shared canvas first");
    };
    let layer = active.viewer.active_layer;
    if active.display.layers.get(usize::from(layer)).is_some_and(|l| l.locked) {
        return Err("Layer is locked");
    }
    if (active.viewer.hidden_layers & (1u8 << layer)) != 0 {
        return Err("This layer is hidden in your view");
    }
    Ok(layer)
}

pub(super) fn active_world_tool(app: &PhotocraftApp) -> crate::Tool {
    match app.ui.world.tool {
        WorldTool::Brush | WorldTool::Blender => crate::Tool::Brush,
        WorldTool::Pencil => crate::Tool::Pencil,
        WorldTool::Eraser => crate::Tool::Eraser,
        WorldTool::Fill => crate::Tool::PaintBucket,
        WorldTool::Line => crate::Tool::Line,
        WorldTool::Rectangle => crate::Tool::Rectangle,
        WorldTool::Triangle => crate::Tool::Triangle,
        WorldTool::Ellipse => crate::Tool::EllipseShape,
        WorldTool::Eyedropper => crate::Tool::Eyedropper,
        WorldTool::Pan => {
            if app.ui.world.tools.erase {
                crate::Tool::Eraser
            } else if app.ui.tool == crate::Tool::Pencil {
                crate::Tool::Pencil
            } else {
                crate::Tool::Brush
            }
        }
    }
}

pub(super) fn sync_world_tool(app: &mut PhotocraftApp) {
    let prev_tool = app.ui.world.tool;
    if app.ui.world.tool == WorldTool::Blender {
        app.ui.world.tool = WorldTool::Brush;
    }
    // Keep legacy `tools.pan` / `tools.erase` flags synchronized with `WorldTool`.
    if app.ui.world.tools.pan && app.ui.world.tool != WorldTool::Pan {
        app.ui.world.tool = WorldTool::Pan;
    } else if !app.ui.world.tools.pan && app.ui.world.tool == WorldTool::Pan {
        app.ui.world.tool = if app.ui.world.tools.erase {
            WorldTool::Eraser
        } else if app.ui.tool == crate::Tool::Pencil {
            WorldTool::Pencil
        } else if app.ui.tool == crate::Tool::Line {
            WorldTool::Line
        } else if app.ui.tool == crate::Tool::Rectangle {
            WorldTool::Rectangle
        } else if app.ui.tool == crate::Tool::Triangle {
            WorldTool::Triangle
        } else if app.ui.tool == crate::Tool::EllipseShape {
            WorldTool::Ellipse
        } else {
            WorldTool::Brush
        };
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.world.tools.erase {
        app.ui.world.tool = WorldTool::Eraser;
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.tool == crate::Tool::Pencil {
        app.ui.world.tool = WorldTool::Pencil;
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.tool == crate::Tool::Eraser {
        app.ui.world.tool = WorldTool::Eraser;
    }

    match app.ui.world.tool {
        WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender => {
            let wanted = active_world_tool(app);
            if app.ui.tool != wanted {
                crate::tool_memory::select(app, wanted);
            }
            crate::paint_mouse::sync_tool_brush(app);
            if !app.ui.world.unfinished() {
                crate::komaphone_workspace::sanitize_komaphone_brush(app);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = app.ui.world.tool == WorldTool::Eraser;
        }
        WorldTool::Fill => {
            if app.ui.tool != crate::Tool::PaintBucket {
                crate::tool_memory::select(app, crate::Tool::PaintBucket);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
        }
        WorldTool::Line => {
            if app.ui.tool != crate::Tool::Line {
                crate::tool_memory::select(app, crate::Tool::Line);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
            app.ui.world.line.sanitize();
        }
        WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse => {
            let wanted = active_world_tool(app);
            if app.ui.tool != wanted {
                crate::tool_memory::select(app, wanted);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
            app.ui.world.shape.sanitize();
        }
        WorldTool::Eyedropper => {
            if app.ui.tool != crate::Tool::Eyedropper {
                crate::tool_memory::select(app, crate::Tool::Eyedropper);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
        }
        WorldTool::Pan => {
            app.ui.world.tools.pan = true;
        }
    }
    if app.ui.world.tool != prev_tool {
        app.ui.world.cursor_toast = None;
    }
    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
    app.ui.world.tools.color = app.session.tools.foreground;
}

#[cfg(test)]
fn select_world_tool(app: &mut PhotocraftApp, tool: crate::Tool) {
    let kind = match tool {
        crate::Tool::Pencil => WorldTool::Pencil,
        crate::Tool::Eraser => WorldTool::Eraser,
        crate::Tool::PaintBucket => WorldTool::Fill,
        crate::Tool::Line => WorldTool::Line,
        crate::Tool::Rectangle => WorldTool::Rectangle,
        crate::Tool::Triangle => WorldTool::Triangle,
        crate::Tool::EllipseShape => WorldTool::Ellipse,
        crate::Tool::Eyedropper => WorldTool::Eyedropper,
        crate::Tool::Hand => WorldTool::Pan,
        _ => WorldTool::Brush,
    };
    select_world_tool_kind(app, kind);
}

pub(crate) fn select_world_tool_kind(app: &mut PhotocraftApp, tool: WorldTool) {
    let tool = if tool == WorldTool::Blender { WorldTool::Brush } else { tool };
    if app.ui.world.tool != tool {
        app.ui.world.cursor_toast = None;
    }
    app.ui.world.brush_resize = None;
    app.ui.world.line_draft = None;
    app.ui.world.shape_draft = None;
    app.ui.world.tool = tool;
    if matches!(tool, WorldTool::Line | WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse) {
        app.ui.world.last_shape_tool = tool;
    }
    app.ui.world.tools.pan = tool == WorldTool::Pan;
    app.ui.world.tools.erase = tool == WorldTool::Eraser;
    app.ui.world.message = None;
    match tool {
        WorldTool::Brush | WorldTool::Blender => {
            crate::tool_memory::select(app, crate::Tool::Brush);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Pencil => {
            crate::tool_memory::select(app, crate::Tool::Pencil);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Eraser => {
            crate::tool_memory::select(app, crate::Tool::Eraser);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Fill => {
            crate::brush_picker::close(&mut app.ui);
            crate::tool_memory::select(app, crate::Tool::PaintBucket);
        }
        WorldTool::Line => {
            crate::brush_picker::close(&mut app.ui);
            crate::tool_memory::select(app, crate::Tool::Line);
            app.ui.world.line.sanitize();
        }
        WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse => {
            crate::brush_picker::close(&mut app.ui);
            crate::tool_memory::select(app, active_world_tool(app));
            app.ui.world.shape.sanitize();
        }
        WorldTool::Eyedropper => {
            crate::tool_memory::select(app, crate::Tool::Eyedropper);
        }
        WorldTool::Pan => {}
    }
    sync_world_tool(app);
}

/// Keep Shared Canvas tool selection aligned when a user picks a preset from the Brush Picker popup,
/// mapping any legacy smudge/Blender preset cleanly back to a standard brush.
pub(crate) fn on_world_preset_picked(app: &mut PhotocraftApp) {
    if !app.ui.world.open {
        return;
    }
    if app.ui.world.tool == WorldTool::Blender || !matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser) {
        select_world_tool_kind(app, WorldTool::Brush);
    }
    if !app.ui.world.unfinished() {
        crate::komaphone_workspace::sanitize_komaphone_brush(app);
    }
    refresh_locked_width_from_brush(app);
    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
}

#[cfg(test)]
pub(super) fn toolbar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    hud::left_tool_rail(app, ui);
    let avail = ui.available_rect_before_wrap();
    let canvas_rect = if avail.is_positive() { avail } else { ui.ctx().content_rect() };
    hud::floating_overlays(app, ui.ctx(), canvas_rect);
}
fn paint_world_brush_resize_hud(app: &PhotocraftApp, ui: &egui::Ui, rect: Rect, resize: WorldBrushResize) {
    let center = egui::pos2(resize.anchor[0], resize.anchor[1]);
    if !center.x.is_finite() || !center.y.is_finite() {
        return;
    }
    let is_line = app.ui.world.tool == WorldTool::Line;
    let is_shape = app.ui.world.tool.is_shape();
    let (raw_size, raw_hardness, raw_opacity) = if is_line {
        (app.ui.world.line.weight, 1.0, app.ui.world.line.opacity)
    } else if is_shape {
        (app.ui.world.shape.stroke_width, 1.0, app.ui.world.shape.opacity)
    } else {
        let brush = &app.session.tools.brush;
        (brush.size, brush.hardness, brush.opacity)
    };
    let diameter = if raw_size.is_finite() { raw_size.clamp(1.0, photocraft_paint::MAX_BRUSH_SIZE) } else { 1.0 };
    let hardness = if raw_hardness.is_finite() { raw_hardness.clamp(0.0, 1.0) } else { 1.0 };
    let opacity = if raw_opacity.is_finite() { raw_opacity.clamp(0.0, 1.0) } else { 1.0 };
    let radius = (diameter * 0.5).clamp(1.0, 2048.0);
    let alpha = if resize.vary_hardness { 110 } else { ((opacity * 140.0).round() as u8).clamp(24, 160) };
    let tint = crate::color_picker_ui::parse_hex(&app.session.prefs().cursors.brush_preview_color).map_or(
        egui::Color32::from_rgba_unmultiplied(255, 0, 0, alpha),
        |c| {
            let chan = |v: f32| if v.is_finite() { (v.clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
            egui::Color32::from_rgba_unmultiplied(chan(c[0]), chan(c[1]), chan(c[2]), alpha)
        },
    );
    let painter = ui.painter_at(rect);
    crate::brush_resize::liquify_tip_preview(&painter, center, radius, hardness, tint);
    let [dark, light] = Tokens::cursor_outline();
    painter.circle_stroke(center, radius + 0.5, egui::Stroke::new(1.0, dark));
    painter.circle_stroke(center, radius, egui::Stroke::new(1.0, light));
    ui.ctx().set_cursor_icon(egui::CursorIcon::None);

    let size_label = if is_line {
        "Weight"
    } else if is_shape {
        "Outline"
    } else {
        "Diameter"
    };
    let (vert_label, vert_value) = if resize.vary_hardness && !is_line && !is_shape {
        ("Hardness", (hardness * 100.0).round() as i64)
    } else {
        ("Opacity", (opacity * 100.0).round() as i64)
    };
    let text = format!("{size_label}: {} px · {vert_label}: {vert_value}%", diameter.round() as i64);
    let tokens = Tokens::get(ui.ctx());
    let readout_pos =
        if radius > 160.0 { ui.ctx().pointer_latest_pos().unwrap_or(center) + egui::vec2(16.0, 18.0) } else { center + egui::vec2(radius + 12.0, -10.0) };
    egui::Area::new(egui::Id::unique("world-brush-resize-readout"))
        .order(egui::Order::Tooltip)
        .fixed_pos(readout_pos)
        .interactable(false)
        .constrain(true)
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(tokens.card)
                .stroke(egui::Stroke::new(1.0, tokens.card_border))
                .corner_radius(tokens.radius_sm)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).size(11.5).color(tokens.text)).extend().selectable(false));
                });
        });
}
fn drawing_area(app: &mut PhotocraftApp, ui: &mut egui::Ui) -> Rect {
    let (rect, response) = ui.allocate_exact_size(ui.available_size().max(egui::vec2(1.0, 1.0)), Sense::click_and_drag());
    app.last_canvas_rect = rect;
    remember(ui, "world.drawing", &response);
    let Some(camera) = app.session.worlds.active.as_ref().map(|a| a.viewer.camera.clone()) else { return rect };
    let viewport = Viewport {
        camera,
        width: (rect.width().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE),
        height: (rect.height().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE),
    };
    let camera_before_input = viewport.camera.clone();
    input::pointer(app, ui, rect, &response, &viewport);
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(blender) = app.world_render.live_blender.as_deref_mut() {
        blender.ensure_wakeup(ui.ctx());
    }
    let viewport = Viewport {
        camera: app.session.worlds.active.as_ref().map_or(viewport.camera, |a| a.viewer.camera.clone()),
        width: viewport.width,
        height: viewport.height,
    };
    let camera_changed_by_input = viewport.camera != camera_before_input;
    #[cfg(not(target_arch = "wasm32"))]
    render::paint(app, ui, rect, &viewport, camera_changed_by_input);
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (&viewport, camera_changed_by_input);
        ui.painter().rect_filled(rect, 0.0, egui::Color32::WHITE);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let skip_draft_raster = app.world_render.overlay_composited_in_canvas;
    #[cfg(target_arch = "wasm32")]
    let skip_draft_raster = false;
    if app.ui.world.line_draft.is_some() {
        shape::clear_preview_cache(ui.ctx());
        let preview_painter = ui.painter_at(rect);
        line::paint_preview(app, ui, &preview_painter, rect, skip_draft_raster);
    } else if app.ui.world.shape_draft.is_some() {
        line::clear_preview_cache(ui.ctx());
        let preview_painter = ui.painter_at(rect);
        shape::paint_preview(app, ui, &preview_painter, rect, skip_draft_raster);
    } else {
        line::clear_preview_cache(ui.ctx());
        shape::clear_preview_cache(ui.ctx());
        paint_shift_chain_preview(app, ui, rect, &response, &viewport);
    }
    if let Some(resize) = app.ui.world.brush_resize {
        paint_world_brush_resize_hud(app, ui, rect, resize);
    } else if response.hovered()
        || app.ui.world.pan.is_some()
        || app.ui.world.draft.as_ref().is_some_and(|d| d.drawing)
        || app.ui.world.line_draft.is_some()
        || app.ui.world.shape_draft.is_some()
        || app.ui.world.blender_active
    {
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let (space, alt_down) = ui.input(|i| (i.key_down(egui::Key::Space), i.modifiers.alt));
        let over_canvas_layer = hover_pos.is_some_and(|p| rect.contains(p) && ui.ctx().layer_id_at(p) == Some(response.layer_id));
        let over_pill = hover_pos
            .is_some_and(|p| over_canvas_layer && offscreen_peer_indicators(app, ui.ctx(), rect, &viewport).iter().any(|ind| ind.pill_rect.contains(p)));
        let quick_pick = alt_down
            && !app.ui.world.blender_active
            && app.ui.world.draft.is_none()
            && app.ui.world.line_draft.is_none()
            && app.ui.world.shape_draft.is_none()
            && matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Blender | WorldTool::Fill | WorldTool::Line);
        if over_pill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if app.ui.world.pan.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if app.ui.world.line_draft.as_ref().is_some_and(|d| d.reposition) || app.ui.world.shape_draft.as_ref().is_some_and(|d| d.reposition) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
        } else if app.ui.world.tools.pan || (space && app.ui.world.line_draft.is_none() && app.ui.world.shape_draft.is_none()) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        } else if reviewing(app) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
        } else if app.ui.world.tool == WorldTool::Eyedropper || quick_pick {
            if let Some(pos) = hover_pos.filter(|_| over_canvas_layer) {
                let painter = ui.painter_at(rect);
                let icon = crate::tool_cursor::crosshair(&painter, pos, 6.0, 2.0);
                ui.ctx().set_cursor_icon(icon);
            } else {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
        } else if app.ui.world.tool == WorldTool::Fill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        } else if app.ui.world.tool == WorldTool::Line || app.ui.world.tool.is_shape() {
            if let Some(pos) = hover_pos.filter(|_| over_canvas_layer || app.ui.world.line_draft.is_some() || app.ui.world.shape_draft.is_some()) {
                let painter = ui.painter_at(rect);
                let icon = crate::tool_cursor::crosshair(&painter, pos, 6.0, 0.0);
                ui.ctx().set_cursor_icon(icon);
            } else {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
        } else if let Some(pos) = hover_pos.filter(|_| over_canvas_layer) {
            let brush = &app.session.tools.brush;
            let cam = &viewport.camera;
            let stroke_width = if app.ui.world.tools.lock_width {
                app.ui
                    .world
                    .world_locked_width
                    .map_or(f64::from(brush.size) / cam.zoom, |(depth, local)| local * 100.0_f64.powi(i32::from(cam.region.depth) - i32::from(depth)))
            } else {
                f64::from(brush.size) / cam.zoom
            };
            let raw_radius = cam.zoom * stroke_width * 0.5;
            let screen_radius = if raw_radius.is_finite() { (raw_radius as f32).clamp(1.5, 2048.0) } else { 1.5 };
            let cur = app.session.prefs().cursors.clone();
            let painter = ui.painter_at(rect);
            let icon = if app.caps_lock || cur.painting == photocraft_engine::prefs::PaintingCursor::Precise {
                crate::tool_cursor::crosshair(&painter, pos, 6.0, 0.0)
            } else if cur.painting == photocraft_engine::prefs::PaintingCursor::Standard {
                egui::CursorIcon::Default
            } else {
                let xf = crate::canvas::ViewXform {
                    rect,
                    zoom: (screen_radius * 2.0) / brush.size.max(1e-3),
                    center: [0.0, 0.0],
                    flip: false,
                    rotation: 0.0,
                    aspect: 1.0,
                };
                let (dir, init_dir) = crate::brush_cursor::track_pointer_direction(
                    ui.ctx(),
                    egui::Id::unique("komaphone-world-brush-dir"),
                    Some(&xf),
                    pos,
                    app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) || app.ui.world.blender_active,
                );
                let axes = crate::brush_cursor::pen_axes_with_direction(&xf, brush, app.stylus.sample(), dir, init_dir);
                crate::brush_cursor::cursor(
                    &painter,
                    pos,
                    brush,
                    screen_radius,
                    axes,
                    cur.painting == photocraft_engine::prefs::PaintingCursor::NormalTip,
                    cur.show_crosshair_in_brush_tip,
                )
            };
            ui.ctx().set_cursor_icon(icon);
        } else if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
    }
    rect
}
fn paint_shift_chain_preview(app: &PhotocraftApp, ui: &egui::Ui, rect: Rect, response: &egui::Response, view: &Viewport) {
    if !matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser)
        || app.ui.world.tools.pan
        || app.ui.world.unfinished()
        || app.ui.world.pan.is_some()
        || app.ui.world.brush_resize.is_some()
        || reviewing(app)
    {
        return;
    }
    let (shift, space, alt, hover) = ui.input(|i| (i.modifiers.shift, i.key_down(egui::Key::Space), i.modifiers.alt, i.pointer.hover_pos()));
    let Some(to) = hover.filter(|p| shift && !space && !alt && rect.contains(*p) && ui.ctx().layer_id_at(*p) == Some(response.layer_id)) else {
        return;
    };
    let Some(active_layer) = app.session.worlds.active.as_ref().map(|a| a.viewer.active_layer) else {
        return;
    };
    let Some((canvas, layer, world_pt, _)) = app.ui.world.last_stroke_end else {
        return;
    };
    if canvas != view.camera.canvas || layer != active_layer {
        return;
    }
    let Ok([sx, sy]) = scene::coordinates::point_to_screen(view, world_pt) else {
        return;
    };
    if !sx.is_finite() || !sy.is_finite() {
        return;
    }
    let dx = f64::from(to.x - rect.left()) - sx;
    let dy = f64::from(to.y - rect.top()) - sy;
    let len = dx.hypot(dy);
    if !len.is_finite() || len < 2.0 {
        return;
    }
    // Preserve exact line angle at deep zoom by clamping length along the normalized vector
    // rather than clamping `sx`/`sy` independently.
    let clamped_len = len.min(4096.0);
    let from = to - egui::vec2(((dx / len) * clamped_len) as f32, ((dy / len) * clamped_len) as f32);
    let painter = ui.painter_at(rect);
    let [dark, light] = Tokens::cursor_outline();
    painter.line_segment([from, to], egui::Stroke::new(3.0, dark));
    painter.line_segment([from, to], egui::Stroke::new(1.0, light));
}

pub fn shortcuts(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if ctx.egui_wants_keyboard_input() || crate::widgets::dropdown_list_open(ctx) || egui::Popup::is_any_open(ctx) {
        return;
    }
    if (app.ui.world.line_draft.is_some() || app.ui.world.shape_draft.is_some())
        && ctx.input_mut(|input| {
            input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                || input.consume_key(egui::Modifiers::SHIFT, egui::Key::Escape)
                || input.consume_key(egui::Modifiers::ALT, egui::Key::Escape)
                || input.consume_key(egui::Modifiers::SHIFT | egui::Modifiers::ALT, egui::Key::Escape)
        })
    {
        app.ui.world.line_draft = None;
        app.ui.world.shape_draft = None;
        ctx.request_repaint();
        return;
    }
    if app.ui.world.unfinished() || reviewing(app) {
        return;
    }
    let redo_shift = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Z));
    let undo = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Z));
    let redo = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Y));
    if undo {
        run(app, "komaphone.world.undo", json!({}));
    }
    if redo || redo_shift {
        run(app, "komaphone.world.redo", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::B)) {
        select_world_tool_kind(app, WorldTool::Brush);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::E)) {
        select_world_tool_kind(app, WorldTool::Eraser);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::G)) {
        select_world_tool_kind(app, WorldTool::Fill);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::U)) {
        let next = match app.ui.world.tool {
            WorldTool::Line => WorldTool::Rectangle,
            WorldTool::Rectangle => WorldTool::Triangle,
            WorldTool::Triangle => WorldTool::Ellipse,
            WorldTool::Ellipse => WorldTool::Line,
            _ => app.ui.world.last_shape_tool,
        };
        select_world_tool_kind(app, next);
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::U)) {
        let target = if matches!(app.ui.world.last_shape_tool, WorldTool::Line | WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse) {
            app.ui.world.last_shape_tool
        } else {
            WorldTool::Line
        };
        select_world_tool_kind(app, target);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::I)) {
        select_world_tool_kind(app, WorldTool::Eyedropper);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::X)) {
        app.ui.world.message = None;
        let _ = app.run("tools.swapColors", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::D)) {
        app.ui.world.message = None;
        let _ = app.run("tools.defaultColors", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::OpenBracket)) {
        if app.ui.world.tool != WorldTool::Line && !app.ui.world.tool.is_shape() {
            app.ui.world.message = None;
            let _ = app.run("tools.decreaseBrushHardness", json!({}));
        }
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::OpenBracket)) {
        app.ui.world.message = None;
        if app.ui.world.tool == WorldTool::Line {
            app.ui.world.line.weight = line::step_line_weight(app.ui.world.line.weight, false);
            refresh_locked_line_width(app);
        } else if app.ui.world.tool.is_shape() {
            app.ui.world.shape.stroke_width = line::step_line_weight(app.ui.world.shape.stroke_width, false);
            refresh_locked_shape_width(app);
        } else {
            let _ = app.run("tools.decreaseBrushSize", json!({}));
        }
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::CloseBracket)) {
        if app.ui.world.tool != WorldTool::Line && !app.ui.world.tool.is_shape() {
            app.ui.world.message = None;
            let _ = app.run("tools.increaseBrushHardness", json!({}));
        }
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::CloseBracket)) {
        app.ui.world.message = None;
        if app.ui.world.tool == WorldTool::Line {
            app.ui.world.line.weight = line::step_line_weight(app.ui.world.line.weight, true);
            refresh_locked_line_width(app);
        } else if app.ui.world.tool.is_shape() {
            app.ui.world.shape.stroke_width = line::step_line_weight(app.ui.world.shape.stroke_width, true);
            refresh_locked_shape_width(app);
        } else {
            let _ = app.run("tools.increaseBrushSize", json!({}));
        }
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F5)) {
        app.ui.panels.brush_settings = !app.ui.panels.brush_settings;
    }
}
pub(super) fn reviewing(app: &PhotocraftApp) -> bool {
    app.session.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_tool_state_deserializes_legacy_canvas_ui_json_and_records_frames() {
        let legacy = json!({
            "open": true,
            "name": "Legacy",
            "rename": "Old",
            "bookmark_name": "Spot",
            "brush_width": 12.5,
            "color": [0.2, 0.4, 0.6, 1.0],
            "erase": true,
            "pan": false,
            "lock_width": true,
            "render_ms": 4.2,
            "drawn_paths": 10,
            "drawn_points": 200
        });
        let mut tools: WorldToolState = serde_json::from_value(legacy).unwrap();
        assert_eq!(tools.brush_width, 12.5);
        assert_eq!(tools.color, [0.2, 0.4, 0.6, 1.0]);
        assert!(tools.erase);
        assert!(!tools.pan);
        assert!(tools.lock_width);
        tools.record_frame(1, 3.0, 1.0);
        tools.record_frame(2, 4.0, 1.016);
        assert_eq!(tools.frame_samples.len(), 2);
        assert_eq!(tools.frame_samples[0].interval_ms, None);
        assert!((tools.frame_samples[1].interval_ms.unwrap() - 16.0).abs() < 1e-6);
    }

    fn test_account(tag: &str) -> photocraft_engine::worlds::Account {
        photocraft_engine::worlds::Account {
            endpoint: "https://komaphone.example.org".into(),
            profile: scene::OwnerId::new(&tag.repeat(32)).unwrap(),
            device: scene::shared::DeviceId::new(&"9".repeat(32)).unwrap(),
        }
    }

    fn run_prune_or_sync(app: &mut PhotocraftApp, ctx: &egui::Context) {
        #[cfg(not(target_arch = "wasm32"))]
        prune(app, ctx);
        #[cfg(target_arch = "wasm32")]
        {
            let _ = ctx;
            sync_account_transition(app);
        }
    }

    #[test]
    fn prune_account_transitions_preserve_signed_out_deep_link_and_isolate_account_switches() {
        let ctx = egui::Context::default();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.open_komaphone_uri("komaphone://join/ABCD-EFGH?endpoint=https%3A%2F%2Fkomaphone.example.org").unwrap();
        assert_eq!(app.ui.world.account, None);
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));
        assert_eq!(app.ui.world.pending_deep_link.as_ref().map(|j| j.code_or_token.as_str()), Some("ABCD-EFGH"));

        // None -> Some(account_a) must preserve pending deep link so sync_pending_state can preview it.
        let account_a = test_account("a");
        app.session.worlds.account = Some(account_a.clone());
        run_prune_or_sync(&mut app, &ctx);
        assert_eq!(app.ui.world.account, Some(account_a.clone()));
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));
        assert_eq!(app.ui.world.pending_deep_link.as_ref().map(|j| j.code_or_token.as_str()), Some("ABCD-EFGH"));

        // sync_pending_state immediately consumes pending_deep_link once connected.
        sync_pending_state(&mut app);
        assert!(app.ui.world.pending_deep_link.is_none());
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));

        // Some(account_a) -> Some(account_b) must clear all pending invite state (HIC-11 isolation).
        app.ui.world.pending_deep_link =
            Some(crate::file_open::DeepLinkJoin { code_or_token: "STALE-CODE".into(), endpoint: Some("https://komaphone.example.org".into()) });
        app.ui.world.accept_code = "STALE-CODE".into();
        app.ui.world.pending_invite_endpoint = Some("https://komaphone.example.org".into());
        let account_b = test_account("b");
        app.session.worlds.account = Some(account_b.clone());
        run_prune_or_sync(&mut app, &ctx);
        assert_eq!(app.ui.world.account, Some(account_b));
        assert!(app.ui.world.pending_deep_link.is_none());
        assert!(app.ui.world.pending_invite_endpoint.is_none());
        assert!(app.ui.world.accept_code.is_empty());

        // Some(account_b) -> None (sign out) must clear all pending invite state (HIC-11 isolation).
        app.ui.world.pending_deep_link =
            Some(crate::file_open::DeepLinkJoin { code_or_token: "SIGN-OUT1".into(), endpoint: Some("https://komaphone.example.org".into()) });
        app.ui.world.accept_code = "SIGN-OUT1".into();
        app.ui.world.pending_invite_endpoint = Some("https://komaphone.example.org".into());
        app.session.worlds.account = None;
        run_prune_or_sync(&mut app, &ctx);
        assert!(app.ui.world.account.is_none());
        assert!(app.ui.world.pending_deep_link.is_none());
        assert!(app.ui.world.pending_invite_endpoint.is_none());
        assert!(app.ui.world.accept_code.is_empty());
    }

    #[test]
    fn world_header_and_disconnected_fallback_fit_at_1280x720_without_overlap() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.custom_titlebar = true;
        app.ui.world.open = true;

        // Disconnected view across Pro (Krita-matte dark) and light themes.
        for kind in [crate::theme::ThemeKind::Pro, crate::theme::ThemeKind::BreezeDark, crate::theme::ThemeKind::ProLight] {
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            for _ in 0..2 {
                ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                    show(&mut app, ui);
                })
                .textures_delta
                .clear();
            }
            for id in ["world.home", "world.canvasMenu", "world.syncPill", "world.share", "account.pill", "world.disconnected.signIn"] {
                let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing {id} in {kind:?}"));
                assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720 in {kind:?}: {rect:?}");
            }
            for removed in ["komaphone.mode.toggle", "world.disconnected.localCanvases", "world.revision"] {
                assert!(crate::komaphone_workspace::control_rect(&ctx, removed).is_none(), "{removed} should be absent in {kind:?}");
            }
            let sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.signIn").unwrap();
            assert!(sign_in.width() <= 420.0, "disconnected card width must stay within 420px cap: {sign_in:?}");
            let sync_pill = crate::komaphone_workspace::control_rect(&ctx, "world.syncPill").unwrap();
            let share = crate::komaphone_workspace::control_rect(&ctx, "world.share").unwrap();
            let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
            let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
            assert!(sync_pill.right() <= share.left(), "sync pill must sit cleanly left of Share: {sync_pill:?} vs {share:?}");
            assert!(share.right() <= pill.left(), "Share must sit cleanly left of account pill: {share:?} vs {pill:?}");
            assert!(
                pill.right() <= viewport.right() - reserved_right,
                "account pill must stay clear of caption buttons: {pill:?} (reserved_right={reserved_right})"
            );
        }

        // Verify clicking disconnected CTAs routes to the inline sign-in gate and local infinite canvases.
        let click_at = |app: &mut PhotocraftApp, ctx: &egui::Context, pos: egui::Pos2| {
            for pressed in [true, false] {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(viewport),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                        ],
                        ..Default::default()
                    },
                    |ui| show(app, ui),
                )
                .textures_delta
                .clear();
            }
        };
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| show(&mut app, ui)).textures_delta.clear();
        }
        let card_sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.signIn").unwrap().center();
        click_at(&mut app, &ctx, card_sign_in);
        assert!(app.ui.account.modal_open);
        assert_eq!(app.ui.account.post_sign_in, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases));

        app.ui.account.modal_open = false;
        app.ui.account.post_sign_in = None;
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.localCanvases").is_none());

        // Connected empty state (no active canvas).
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        app.session.worlds.account = Some(test_account("1"));
        let empty_ctx = egui::Context::default();
        PhotocraftApp::setup_context(&empty_ctx, crate::theme::ThemeKind::Pro);
        for _ in 0..2 {
            empty_ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| show(&mut app, ui)).textures_delta.clear();
        }
        for id in ["world.empty.gallery", "world.name", "komaphone.world.create"] {
            let rect = crate::komaphone_workspace::control_rect(&empty_ctx, id).unwrap_or_else(|| panic!("missing empty-state {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }
        assert!(crate::komaphone_workspace::control_rect(&empty_ctx, "world.local").is_none());
        assert!(crate::komaphone_workspace::control_rect(&empty_ctx, "world.revision").is_none());

        // Tightest Option B header state: long name + Sync pill + N new badge + 6 remote peers (+N overflow) + Share + Account + captions.
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "Very Long Collaborative Canvas Name".into()).unwrap();
        world.revision = 5;
        world.layers[0].name = "Detailed Foreground Lineart".into();
        world.layers[0].locked = true;
        let world = std::sync::Arc::new(world);
        for idx in 1..=6u8 {
            let profile = scene::OwnerId::new(&format!("b{idx:031x}")).unwrap();
            let device = scene::shared::DeviceId::new(&format!("a{idx:031x}")).unwrap();
            app.session.worlds.people.push(scene::world_protocol::Person { profile, display_name: format!("Artist {idx}") });
            app.session.worlds.peers.push(scene::world_protocol::Peer {
                profile,
                device,
                camera: scene::coordinates::home(canvas),
                preview: vec![],
                cursor: None,
                stroke: None,
                expires_at_ms: 1_900_000_000_000,
                active_layer: 0,
            });
        }
        app.session.worlds.people.sort_by_key(|p| p.profile);
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 5,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: Some(scene::shared::ReviewState { canvas, viewer: owner, baseline_revision: 1, reviewed_revision: 1, interval: None }),
                active_layer: 0,
                hidden_layers: 0b0000_0110,
            },
            notice: None,
        });
        app.ui.world.sidebar_collapsed = true;
        app.session.worlds.invite_preview = Some(photocraft_engine::worlds::InvitePreview {
            canvas,
            invite: scene::shared::OpId::new(&"3".repeat(32)).unwrap(),
            name: "Invited World".into(),
            owner_label: "Alice".into(),
            member_count: 3,
            expires_at_ms: 1_900_000_000_000,
            endpoint: Some("https://komaphone.example.org".into()),
            code_or_token: "ABCD-EFGH".into(),
        });
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let mut last_shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                show(&mut app, ui);
            });
            last_shapes = out.shapes;
            out.textures_delta.clear();
        }
        for id in [
            "world.home",
            "world.canvasMenu",
            "world.activeName",
            "world.syncPill",
            "world.unseenBadge",
            "world.revision",
            "world.peers",
            "world.share",
            "account.pill",
        ] {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing active header {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").is_none());
        let unseen = crate::komaphone_workspace::control_rect(&ctx, "world.unseenBadge").unwrap();
        let rev_rect = crate::komaphone_workspace::control_rect(&ctx, "world.revision").unwrap();
        let peers = crate::komaphone_workspace::control_rect(&ctx, "world.peers").unwrap();
        let share = crate::komaphone_workspace::control_rect(&ctx, "world.share").unwrap();
        let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
        let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
        assert!(unseen.right() <= rev_rect.left(), "Rev N must sit immediately right of unseen badge: {unseen:?} vs {rev_rect:?}");
        assert!(rev_rect.right() <= peers.left(), "Rev N must not collide with peer avatars: {rev_rect:?} vs {peers:?}");
        assert!(peers.right() <= share.left(), "peer avatars must not collide with Share: {peers:?} vs {share:?}");
        assert!(share.right() <= pill.left(), "Share must not collide with account pill: {share:?} vs {pill:?}");
        assert!(pill.right() <= viewport.right() - reserved_right, "account pill must stay clear of caption buttons: {pill:?}");
        assert!(
            last_shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "Rev 5")),
            "expected Rev 5 label in active Shared Canvas header"
        );
        // When unseen == 0, Rev N sits immediately right of world.syncPill.
        app.session.worlds.active.as_mut().unwrap().viewer.review = None;
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                show(&mut app, ui);
            })
            .textures_delta
            .clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.unseenBadge").is_none());
        let sync_pill = crate::komaphone_workspace::control_rect(&ctx, "world.syncPill").unwrap();
        let rev_no_unseen = crate::komaphone_workspace::control_rect(&ctx, "world.revision").unwrap();
        assert!(
            sync_pill.right() <= rev_no_unseen.left() && rev_no_unseen.left() - sync_pill.right() < 24.0,
            "Rev N must sit right of Synced pill: {sync_pill:?} vs {rev_no_unseen:?}"
        );
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.join").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.cancel").is_some());
    }

    #[test]
    fn wave4_option_b_layout_rail_pills_alt_right_drag_and_debug_redacts_accept_code() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let world = std::sync::Arc::new(scene::shared::WorldState::new(canvas, owner, "Parity Test".into()).unwrap());
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        app.session.worlds.account = Some(test_account("1"));
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
            notice: None,
        });

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let run_frame = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                show(app, ui);
            })
            .textures_delta
            .clear();
        };

        // 0. WorldDockTab defaults to Draw (legacy "layers"/"colors" alias to Draw), and WorldTool::Blender maps to Brush.
        assert_eq!(WorldDockTab::default(), WorldDockTab::Draw);
        assert_eq!(serde_json::to_value(WorldDockTab::Draw).unwrap(), json!("draw"));
        assert_eq!(serde_json::from_value::<WorldDockTab>(json!("layers")).unwrap(), WorldDockTab::Draw);
        assert_eq!(serde_json::from_value::<WorldDockTab>(json!("colors")).unwrap(), WorldDockTab::Draw);
        assert_eq!(serde_json::from_value::<WorldDockTab>(json!("world")).unwrap(), WorldDockTab::World);
        assert_eq!(serde_json::from_value::<WorldTool>(json!("Blender")).unwrap(), WorldTool::Brush);
        assert_eq!(serde_json::from_value::<WorldTool>(json!("Pencil")).unwrap(), WorldTool::Pencil);
        assert_eq!(serde_json::from_value::<WorldTool>(json!("Eraser")).unwrap(), WorldTool::Eraser);

        // 1. Komaphone is Studio-only: legacy studio_mode=false resolves to Studio, Blender maps -> Brush,
        //    and right dock defaults open while collapsing cleanly reveals the full canvas & HUD layer badge.
        app.ui.komaphone.studio_mode = false;
        select_world_tool_kind(&mut app, WorldTool::Blender);
        assert_eq!(app.ui.world.tool, WorldTool::Brush);
        run_frame(&mut app, 0.05, vec![]);
        run_frame(&mut app, 0.10, vec![]);
        assert!(app.ui.komaphone.studio_mode);
        assert_eq!(app.ui.world.tool, WorldTool::Brush);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.blender").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.blender.tune").is_none());
        assert!(is_right_dock_visible(&app));
        let expected_top = crate::titlebar::bar_height(&app, &ctx, hud::HEADER_HEIGHT);
        let draw_open = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
        assert!((draw_open.left() - hud::LEFT_RAIL_WIDTH).abs() <= 0.5, "expected 44px left rail: {draw_open:?}");
        assert!((draw_open.top() - expected_top).abs() <= 0.5, "expected 44px header with zero stacked toolbar: {draw_open:?}");
        for id in [
            "world.color",
            "world.color.bg",
            "world.color.swap",
            "komaphone.world.undo",
            "komaphone.world.redo",
            "world.brush.preset",
            "world.brush.lockWidth",
            "world.lockWidth",
            "world.brush.settings",
            "world.revision",
            "world.hud.bookmarks",
            "komaphone.world.home",
            "world.zoom",
            "world.dimensions",
            "world.sidebar.toggle",
        ] {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing studio {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }

        // Collapsing dock widens canvas and shows `world.hud.layer`; restoring re-opens dock.
        set_right_dock_visible(&mut app, false);
        assert!(!is_right_dock_visible(&app));
        run_frame(&mut app, 0.14, vec![]);
        let draw_collapsed = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
        assert!((draw_collapsed.width() - (1280.0 - hud::LEFT_RAIL_WIDTH)).abs() <= 0.5, "collapsed dock should expose full width: {draw_collapsed:?}");
        assert!((draw_collapsed.top() - draw_open.top()).abs() < 0.01);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.hud.layer").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.activeLayerBadge").is_some());
        set_right_dock_visible(&mut app, true);
        assert!(is_right_dock_visible(&app));
        run_frame(&mut app, 0.18, vec![]);
        let draw_blender = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();

        // 3. Alt+Right-drag updates brush size and hardness without opening Quick Wheel and cancels cleanly.
        select_world_tool_kind(&mut app, WorldTool::Brush);
        app.session.tools.brush.size = 20.0;
        app.session.tools.brush.hardness = 0.5;
        app.session.prefs.edit(|p| p.tools.vary_round_brush_hardness_on_hud = true);
        let anchor = draw_blender.center();
        let dragged = anchor + egui::vec2(15.0, 40.0);
        run_frame(&mut app, 0.30, vec![egui::Event::PointerMoved(anchor)]);
        run_frame(
            &mut app,
            0.35,
            vec![
                egui::Event::PointerMoved(anchor),
                egui::Event::PointerButton { pos: anchor, button: egui::PointerButton::Secondary, pressed: true, modifiers: egui::Modifiers::ALT },
            ],
        );
        assert!(app.ui.world.brush_resize.is_some());
        assert!(!crate::komaphone_quick_wheel::should_block_canvas_press(&app), "Alt+Right-drag must not open Quick Wheel");
        run_frame(&mut app, 0.37, vec![egui::Event::PointerMoved(dragged)]);
        assert!((app.session.tools.brush.size - 50.0).abs() < 1e-4, "expected 50.0 px, got {}", app.session.tools.brush.size);
        assert!((app.session.tools.brush.hardness - 0.7).abs() < 1e-4, "expected 0.7, got {}", app.session.tools.brush.hardness);
        assert!((app.ui.world.tools.brush_width - 50.0).abs() < 1e-4);
        assert!(!app.ui.world.unfinished(), "Alt+Right-drag must not start a stroke draft");
        app.ui.world.cancel_gesture_for_switch();
        assert!(app.ui.world.brush_resize.is_none());

        // 4. WorldUi Debug and control::inspect continue to redact accept_code (HIC-09),
        //    while exposing Wave 4 WorldUi fields and registered HUD/dock/modal control IDs.
        app.ui.world.accept_code = "SECRET-INVITE-9999".into();
        let dbg = format!("{:?}", app.ui.world);
        assert!(!dbg.contains("SECRET-INVITE-9999"), "WorldUi Debug leaked accept_code: {dbg}");
        assert!(dbg.contains("<redacted>"), "WorldUi Debug missing redacted marker: {dbg}");
        let inspected = crate::control::inspect(&app, &ctx);
        let inspected_str = inspected.to_string();
        assert!(!inspected_str.contains("SECRET-INVITE-9999"), "inspect leaked accept_code");
        assert_eq!(inspected["world"]["active_drawer"], json!("draw"));
        assert!(inspected["world"].get("simpleDockOpen").is_none());
        assert_eq!(inspected["world"]["canvasGalleryOpen"], json!(false));
        assert_eq!(inspected["world"]["shareModalOpen"], json!(false));
        assert_eq!(inspected["world"]["rightDockVisible"], json!(true));
        for id in ["world.canvasMenu", "world.syncPill", "world.revision", "world.share", "world.dock.tab.draw", "world.hud.bookmarks", "world.layer.7.select"]
        {
            assert!(inspected["roomControls"].get(id).is_some(), "inspect roomControls missing {id}");
        }

        // 5. Leaving Shared Canvas (`world.open = false`) and `forget_controls` clear HUD, dock, layer, and modal hit-rects.
        app.ui.world.canvas_gallery_open = true;
        app.ui.world.share_modal_open = false;
        run_frame(&mut app, 0.40, vec![]);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.canvasGallery.close").is_some());
        app.ui.world.open = false;
        run_frame(&mut app, 0.45, vec![]);
        assert!(!app.ui.world.canvas_gallery_open);
        assert!(!app.ui.world.share_modal_open);
        for id in [
            "world.home",
            "world.canvasMenu",
            "world.syncPill",
            "world.revision",
            "world.share",
            "world.tool.brush",
            "world.hud.bookmarks",
            "world.dock.tab.draw",
            "world.dock.tab.world",
            "world.section.layers",
            "world.layer.0.select",
            "world.canvasGallery.close",
            "world.drawing",
        ] {
            assert!(crate::komaphone_workspace::control_rect(&ctx, id).is_none(), "stale rect {id} remained after leaving Shared Canvas");
        }
    }

    #[test]
    fn ew23_07_outside_canvas_press_dismisses_popup_without_drawing_and_blocks_wheel_and_shortcuts() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let world = std::sync::Arc::new(scene::shared::WorldState::new(canvas, owner, "EW23-07".into()).unwrap());
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        app.ui.world.tool = WorldTool::Brush;
        app.session.worlds.account = Some(test_account("1"));
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
            notice: None,
        });

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let run_frame = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                show(app, ui);
                shortcuts(app, ui.ctx());
            });
            out.textures_delta.clear();
            out
        };

        // 1. Settle layout and open the Brush Blend Mode dropdown.
        run_frame(&mut app, 0.0, vec![]);
        run_frame(&mut app, 0.05, vec![]);
        let mode_rect = crate::komaphone_workspace::control_rect(&ctx, "world.brush.mode").expect("world.brush.mode");
        let draw_rect = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").expect("world.drawing");
        run_frame(
            &mut app,
            0.10,
            vec![
                egui::Event::PointerMoved(mode_rect.center()),
                egui::Event::PointerButton { pos: mode_rect.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: mode_rect.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        let out_open = run_frame(&mut app, 0.15, vec![]);
        assert!(egui::Popup::is_any_open(&ctx), "Brush Blend Mode dropdown popup must be open");

        // 2. Wheel zoom over the canvas and shortcuts (Ctrl+Z / E) MUST NOT fire while popup is open.
        let zoom_before = app.session.worlds.active.as_ref().unwrap().viewer.camera.zoom;
        let canvas_pt = draw_rect.center();
        run_frame(
            &mut app,
            0.20,
            vec![
                egui::Event::PointerMoved(canvas_pt),
                egui::Event::MouseWheel {
                    source: egui::MouseWheelSource::Unknown,
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, 3.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                },
                egui::Event::Key { key: egui::Key::Z, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
                egui::Event::Key { key: egui::Key::E, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.camera.zoom, zoom_before, "wheel zoom must not fire while popup is open");
        assert_eq!(app.ui.world.tool, WorldTool::Brush, "tool shortcut E must not fire while popup is open");
        assert!(egui::Popup::is_any_open(&ctx), "popup must remain open after blocked wheel/shortcuts");

        // 3. Pressing and dragging (> 6 px, 40 px) on the canvas outside the popup closes the popup
        //    and MUST NOT start a brush stroke!
        let drag_end = canvas_pt + egui::vec2(40.0, 20.0);
        run_frame(
            &mut app,
            0.25,
            vec![
                egui::Event::PointerMoved(canvas_pt),
                egui::Event::PointerButton { pos: canvas_pt, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert!(!egui::Popup::is_any_open(&ctx), "outside canvas press must immediately close open popup");
        assert!(app.ui.world.draft.is_none(), "dismissing press must NOT start a brush draft");
        run_frame(&mut app, 0.28, vec![egui::Event::PointerMoved(drag_end)]);
        assert!(app.ui.world.draft.is_none(), "dragging >6 px after dismissing press must NOT start a brush draft");
        run_frame(
            &mut app,
            0.30,
            vec![
                egui::Event::PointerMoved(drag_end),
                egui::Event::PointerButton { pos: drag_end, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert!(app.ui.world.draft.is_none(), "releasing dismissing drag must NOT commit a brush stroke");
        assert!(app.ui.world.dismiss_pointer.is_none(), "dismiss_pointer latch must clear on release");

        // 4. Re-open dropdown and click an option ("Multiply") INSIDE the foreground popup list: selects normally!
        run_frame(
            &mut app,
            0.35,
            vec![
                egui::Event::PointerMoved(mode_rect.center()),
                egui::Event::PointerButton { pos: mode_rect.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: mode_rect.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        let out_reopen = run_frame(&mut app, 0.40, vec![]);
        assert!(egui::Popup::is_any_open(&ctx));
        let find_label_center = |out: &egui::FullOutput, label: &str| -> Option<egui::Pos2> {
            fn walk(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == label => Some(Rect::from_min_size(t.pos, t.galley.size()).center()),
                    egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, label)),
                    _ => None,
                }
            }
            out.shapes.iter().find_map(|cs| walk(&cs.shape, label))
        };
        let multiply_pos = find_label_center(&out_reopen, "Multiply").or_else(|| find_label_center(&out_open, "Multiply")).expect("Multiply option in popup");
        run_frame(
            &mut app,
            0.45,
            vec![
                egui::Event::PointerMoved(multiply_pos),
                egui::Event::PointerButton { pos: multiply_pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: multiply_pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert_eq!(app.session.tools.brush.mode, photocraft_color::BlendMode::Multiply, "clicking inside foreground popup must still select Multiply");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wscf02_opening_canvas_hides_empty_card_and_floating_pills_render_full_opacity_on_frame_0() {
        let tmp = tempfile::tempdir().unwrap();
        let mut session = photocraft_engine::Session::new();
        session.enable_local_worlds(tmp.path().to_path_buf()).unwrap();
        session.worlds.mode = photocraft_engine::worlds::WorldMode::Local;
        let canvas = scene::CanvasId::new(&"7".repeat(32)).unwrap();
        // Dispatch an open request so `worlds.is_opening_canvas()` (`selected.is_some() && active.is_none()`) is true.
        session.world_open(canvas).unwrap();
        assert!(session.worlds.is_opening_canvas());

        let mut app = PhotocraftApp::new(session, crate::Services::default());
        app.ui.world.open = true;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);

        let mut out_opening = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(0.0), ..Default::default() }, |ui| show(&mut app, ui));
        out_opening.textures_delta.clear();
        assert!(
            crate::komaphone_workspace::control_rect(&ctx, "world.empty.gallery").is_none(),
            "WSCF-02: opening canvas in flight must NOT flash empty_canvas_card ('world.empty.gallery')"
        );
        fn has_text(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.text().contains(needle),
                egui::Shape::Vec(v) => v.iter().any(|s| has_text(s, needle)),
                _ => false,
            }
        }
        assert!(
            out_opening.shapes.iter().any(|cs| has_text(&cs.shape, "Opening canvas")),
            "WSCF-02: opening canvas in flight must show calm 'Opening canvas…' indicator"
        );

        // Now attach an active canvas on a fresh egui::Context and verify floating HUD pills
        // render at full alpha (no fade-in wash-out) on Frame 0!
        let owner = app.session.worlds.local_account.as_ref().unwrap().profile;
        let world = std::sync::Arc::new(scene::shared::WorldState::new(canvas, owner, "Canvas B".into()).unwrap());
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: "Canvas B".into(),
                initial_name: "Canvas B".into(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
            notice: None,
        });
        app.ui.world.sidebar_collapsed = true;
        let fresh_ctx = egui::Context::default();
        PhotocraftApp::setup_context(&fresh_ctx, crate::theme::ThemeKind::Pro);
        let tokens = Tokens::get(&fresh_ctx);
        // Frame 0 sizes newly spawned floating areas; Frame 1 at +16 ms (well inside egui's 83 ms
        // default Area fade_in window) must already paint at full opaque `tokens.card` (`alpha == 255`).
        let mut out_sizing = fresh_ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(1.0), ..Default::default() }, |ui| show(&mut app, ui));
        out_sizing.textures_delta.clear();
        let mut out_frame1 = fresh_ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(1.016), ..Default::default() }, |ui| show(&mut app, ui));
        out_frame1.textures_delta.clear();

        // Find the bottom floating undo/zoom/layer pill rect and reopen-dock handle and verify
        // their `tokens.card` fills render at full opacity (`a() == 255`), never faded by `.fade_in(true)`.
        let undo_rect = crate::komaphone_workspace::control_rect(&fresh_ctx, "komaphone.world.undo").expect("floating undo control");
        let reopen_rect = crate::komaphone_workspace::control_rect(&fresh_ctx, "world.sidebar.toggle").expect("reopen dock handle");
        fn collect_rect_fills_covering(shape: &egui::Shape, target: Rect, fills: &mut Vec<egui::Color32>) {
            match shape {
                egui::Shape::Rect(r) if r.rect.intersects(target) && r.fill.a() > 0 => fills.push(r.fill),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect_rect_fills_covering(s, target, fills)),
                _ => {}
            }
        }
        let mut pill_fills = Vec::new();
        let mut handle_fills = Vec::new();
        for cs in &out_frame1.shapes {
            collect_rect_fills_covering(&cs.shape, undo_rect, &mut pill_fills);
            collect_rect_fills_covering(&cs.shape, reopen_rect, &mut handle_fills);
        }
        assert!(
            pill_fills.contains(&tokens.card),
            "WSCF-02: floating HUD pill must render at full opaque tokens.card ({:?}) at +16ms (no fade-in), got {pill_fills:?}",
            tokens.card
        );
        assert!(
            handle_fills.contains(&tokens.card),
            "WSCF-02: reopen dock handle must render at full opaque tokens.card ({:?}) at +16ms (no fade-in), got {handle_fills:?}",
            tokens.card
        );
    }

    #[test]
    fn rev01_review_clock_caps_step_and_catchup_and_drains_smoothly_across_high_speeds() {
        assert_eq!(MAX_REVIEW_STEP_MS, 33);
        assert_eq!(MAX_REVIEW_CATCHUP_MS, 120);

        let cid = CanvasId::new(&"42".repeat(16)).unwrap();
        let viewer = scene::OwnerId::new(&"43".repeat(16)).unwrap();

        // 1. After a simulated 400 ms stall, backlog caps at MAX_REVIEW_CATCHUP_MS (120 ms)
        //    and drains across ready frames with every single frame <= MAX_REVIEW_STEP_MS (33 ms).
        let mut ui = WorldUi::default();
        assert_eq!(ui.tick_review_clock(Some((cid, 10_000, 0, true)), 16, true), 0);
        assert_eq!(ui.tick_review_clock(Some((cid, 10_000, 0, true)), 400, false), 0);
        assert_eq!(ui.review_pending_ms(), MAX_REVIEW_CATCHUP_MS, "400 ms stall must cap backlog at 120 ms");

        let mut drained = Vec::new();
        for _ in 0..8 {
            let step = ui.tick_review_clock(Some((cid, 10_000, 0, true)), 0, true);
            assert!(step <= MAX_REVIEW_STEP_MS, "single-frame drain {step} ms exceeded MAX_REVIEW_STEP_MS");
            drained.push(step);
        }
        assert_eq!(drained, vec![33, 33, 33, 21, 0, 0, 0, 0]);
        assert_eq!(drained.iter().sum::<u64>(), MAX_REVIEW_CATCHUP_MS);
        assert_eq!(ui.review_pending_ms(), 0);

        // 2. Smooth monotonic drain with real ReviewState::advance across 40x, 128x, 256x, 512x
        //    after a 400 ms stall — proves zero 500 ms / 80-rev (or 1024-rev) leaps!
        let total_revs = 10_000u64;
        for speed in [40.0_f64, 128.0, 256.0, 512.0] {
            let mut ui = WorldUi::default();
            let mut review = scene::shared::review::ReviewState::first_visit(cid, viewer, 0).unwrap();
            review.begin(total_revs).unwrap();
            let interval = review.interval.as_mut().unwrap();
            interval.playing = true;
            interval.speed = speed;

            // Anchor at position 0, then simulate a 400 ms stall while tiles rebuild.
            assert_eq!(ui.tick_review_clock(Some((cid, total_revs, 0, true)), 16, true), 0);
            assert_eq!(ui.tick_review_clock(Some((cid, total_revs, 0, true)), 400, false), 0);
            assert_eq!(ui.review_pending_ms(), MAX_REVIEW_CATCHUP_MS);

            let max_expected_step_revs = ((MAX_REVIEW_STEP_MS as f64) * speed / 250.0).ceil() as u64;
            let mut prev_pos = 0u64;
            let mut max_observed_jump = 0u64;
            let mut ready_frames = 0usize;
            while let Some(iv) = review.interval.as_ref()
                && iv.playing
                && ready_frames < 2000
            {
                let key = Some((cid, iv.end_inclusive, iv.position, iv.playing));
                let step_ms = ui.tick_review_clock(key, 16, true);
                assert!(step_ms <= MAX_REVIEW_STEP_MS, "speed {speed}x drained {step_ms} ms > {MAX_REVIEW_STEP_MS}");
                review.advance(step_ms, total_revs).unwrap();
                let iv_after = review.interval.as_ref().unwrap();
                ui.review_clock_pos = if iv_after.playing { Some((cid, iv_after.end_inclusive, iv_after.position)) } else { None };
                assert!(iv_after.position >= prev_pos, "review position must advance monotonically at {speed}x");
                let delta_revs = iv_after.position - prev_pos;
                assert!(delta_revs <= max_expected_step_revs, "speed {speed}x jumped {delta_revs} revs in one frame (max allowed {max_expected_step_revs})");
                max_observed_jump = max_observed_jump.max(delta_revs);
                prev_pos = iv_after.position;
                ready_frames += 1;
            }
            assert!(max_observed_jump > 0, "speed {speed}x must advance smoothly");
            assert!(max_observed_jump <= max_expected_step_revs);
            assert!(prev_pos > 0);
        }
    }

    #[test]
    fn rsup09_world_run_strips_machine_command_id_from_disabled_redo_toast() {
        use photocraft_engine::worlds::{Account, Canvas, Viewer};
        use scene::shared::DeviceId;

        let root = tempfile::tempdir().unwrap();
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let dev = DeviceId::new(&"2".repeat(32)).unwrap();
        let cid = CanvasId::new(&"3".repeat(32)).unwrap();
        let world = std::sync::Arc::new(scene::shared::WorldState::new(cid, owner, "RSUP09".into()).unwrap());

        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_worlds(root.path().join("rsup09.db"), Default::default()).unwrap();
        app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: owner, device: dev });
        app.session.worlds.active = Some(Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas: cid,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: world.clone(),
            display: world,
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(cid), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            notice: None,
        });

        assert!(!run(&mut app, "komaphone.world.redo", json!({})));
        let msg = app.ui.world.message.as_deref().expect("disabled redo must set toast message");
        assert_eq!(msg, "Nothing on this device is ready to redo");
        assert!(!msg.contains("komaphone.world.redo"), "toast must not leak machine command ID: {msg}");
        assert!(!msg.contains('`'), "toast must not contain backticks: {msg}");

        // Direct engine dispatch for CLI/MCP/automation keeps EngineError::Disabled intact.
        let raw_err = app.session.execute("komaphone.world.redo", json!({})).unwrap_err().to_string();
        assert!(raw_err.contains("komaphone.world.redo"), "EngineError::Disabled must remain unchanged for CLI/MCP: {raw_err}");
    }

    #[test]
    fn rsup03_sync_review_history_backfill_skips_empty_zero_of_zero_interval() {
        use photocraft_engine::worlds::{Account, Canvas, Viewer};
        use scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, review::ReviewState};

        let root = tempfile::tempdir().unwrap();
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let dev = DeviceId::new(&"2".repeat(32)).unwrap();
        let cid = CanvasId::new(&"3".repeat(32)).unwrap();
        let mut full = scene::shared::WorldState::new(cid, owner, "RSUP03-UI".into()).unwrap();
        full.apply(&AcceptedOp {
            revision: 1,
            op: WorldOp {
                id: OpId::new(&"4".repeat(32)).unwrap(),
                canvas: cid,
                author: owner,
                device: dev,
                sequence: 1,
                authority_epoch: 1,
                action: Edit::Rename { expected_revision: 0, name: "Renamed".into() },
            },
        })
        .unwrap();
        let ckpt = std::sync::Arc::new(scene::shared::WorldState::from_checkpoint(full.to_checkpoint()).unwrap());
        assert!(!ckpt.has_full_history());

        let mut rev = ReviewState::first_visit(cid, owner, 1).unwrap();
        rev.begin(1).unwrap();
        assert_eq!(rev.interval.as_ref().unwrap().total_revisions(), 0);

        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_worlds(root.path().join("rsup03_ui.db"), Default::default()).unwrap();
        app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: owner, device: dev });
        app.session.worlds.active = Some(Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas: cid,
                owner,
                name: ckpt.name.clone(),
                initial_name: ckpt.name.clone(),
                revision: ckpt.revision,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: ckpt.clone(),
            display: ckpt,
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(cid), bookmarks: vec![], review: Some(rev), active_layer: 0, hidden_layers: 0 },
            notice: None,
        });

        sync_review_history_backfill(&mut app);
        assert!(app.ui.world.history_backfill_key.is_none(), "0/0 interval must not arm history backfill key");
        assert!(!app.session.worlds.world_history_loading(cid), "0/0 interval must trigger 0 history backfill requests");
    }

    #[test]
    fn rsup08_default_and_account_transition_keep_world_name_blank() {
        assert!(WorldUi::default().name.is_empty(), "RSUP-08: WorldUi::default().name must start blank");

        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        assert!(app.ui.world.name.is_empty(), "RSUP-08: new app must start with blank world.name");

        app.session.worlds.account = Some(test_account("a"));
        app.ui.world.name = "Unsaved Draft".into();
        sync_account_transition(&mut app);
        assert!(app.ui.world.name.is_empty(), "RSUP-08: account transition must reset world.name to blank");

        app.ui.world.name = "Another Draft".into();
        app.session.worlds.mode = photocraft_engine::worlds::WorldMode::Local;
        sync_account_transition(&mut app);
        assert!(app.ui.world.name.is_empty(), "RSUP-08: Shared/Local mode transition must reset world.name to blank");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn rsup08_empty_canvas_card_gates_create_on_non_empty_name_and_allows_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let local_dir = tmp.path().join("local-worlds");
        let make_app = || {
            let mut session = photocraft_engine::Session::new();
            session.enable_local_worlds(local_dir.clone()).unwrap();
            session.worlds.mode = photocraft_engine::worlds::WorldMode::Local;
            let mut app = PhotocraftApp::new(session, crate::Services::default());
            app.ui.komaphone.enabled = true;
            app.ui.world.open = true;
            sync_account_transition(&mut app);
            app
        };
        let mut app = make_app();
        assert!(app.ui.world.name.is_empty(), "RSUP-08: initial world.name must be blank");

        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let mut time = 0.0_f64;

        let mut step = |app: &mut PhotocraftApp, events: Vec<egui::Event>| -> egui::FullOutput {
            time += 0.05;
            app.session.poll_worlds();
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                show(app, ui);
            });
            out.textures_delta.clear();
            out
        };

        let click_control = |step: &mut dyn FnMut(&mut PhotocraftApp, Vec<egui::Event>) -> egui::FullOutput, app: &mut PhotocraftApp, id: &str| {
            let pos = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing {id}")).center();
            step(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                ],
            );
            step(
                app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                ],
            );
        };

        fn has_text(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.text().contains(needle),
                egui::Shape::Vec(v) => v.iter().any(|s| has_text(s, needle)),
                _ => false,
            }
        }

        // 1. Blank state: placeholder hint visible, Create click and Enter do NOT trigger creation.
        let out = step(&mut app, vec![]);
        assert!(out.shapes.iter().any(|cs| has_text(&cs.shape, "New canvas name")), "expected placeholder hint in empty canvas card");
        click_control(&mut step, &mut app, "komaphone.world.create");
        step(&mut app, vec![]);
        assert!(app.ui.world.pending_create_canvas.is_none(), "clicking disabled Create on blank name must not create");
        assert!(app.ui.world.message.is_none(), "clicking disabled Create on blank name must not set error");
        assert!(app.session.worlds.items.is_empty());

        click_control(&mut step, &mut app, "world.name");
        step(&mut app, vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
        step(&mut app, vec![]);
        assert!(app.ui.world.pending_create_canvas.is_none(), "pressing Enter on blank name must not create");
        assert!(app.ui.world.message.is_none());

        // 2. Whitespace-only state ("   "): Create click and Enter do NOT trigger creation.
        app.ui.world.name = "   \t  ".into();
        step(&mut app, vec![]);
        click_control(&mut step, &mut app, "komaphone.world.create");
        step(&mut app, vec![]);
        assert!(app.ui.world.pending_create_canvas.is_none(), "clicking disabled Create on whitespace must not create");
        assert!(app.ui.world.message.is_none());

        click_control(&mut step, &mut app, "world.name");
        step(&mut app, vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
        step(&mut app, vec![]);
        assert!(app.ui.world.pending_create_canvas.is_none(), "pressing Enter on whitespace must not create");
        assert!(app.ui.world.message.is_none());

        // 3. Typing a non-empty name enables Create, creates the canvas, and resets world.name back to "".
        app.ui.world.name = "  Evening Study  ".into();
        step(&mut app, vec![]);
        click_control(&mut step, &mut app, "komaphone.world.create");
        let first_cid = app.ui.world.pending_create_canvas.expect("non-empty name must dispatch komaphone.world.create");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline
            && (!app.ui.world.name.is_empty() || app.session.worlds.active.as_ref().is_none_or(|a| a.info.canvas != first_cid))
        {
            step(&mut app, vec![]);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(app.session.worlds.active.as_ref().map(|a| a.info.canvas), Some(first_cid));
        assert_eq!(app.session.worlds.active.as_ref().map(|a| a.info.name.as_str()), Some("Evening Study"));
        assert!(app.ui.world.name.is_empty(), "RSUP-08: world.name must reset back to blank after create confirms");
        assert!(app.ui.world.message.is_none());
        drop(app);

        // 4. Reopen empty-state card against same storage: duplicate name remains allowed (via Enter) and resets back to "".
        let mut app = make_app();
        step(&mut app, vec![]);
        step(&mut app, vec![]);
        click_control(&mut step, &mut app, "world.name");
        step(&mut app, vec![egui::Event::Text("Evening Study".into())]);
        step(&mut app, vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
        let second_cid = app.ui.world.pending_create_canvas.expect("Enter with non-empty duplicate name must create");
        assert_ne!(first_cid, second_cid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline
            && (!app.ui.world.name.is_empty() || app.session.worlds.active.as_ref().is_none_or(|a| a.info.canvas != second_cid))
        {
            step(&mut app, vec![]);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(app.session.worlds.active.as_ref().map(|a| a.info.canvas), Some(second_cid));
        assert_eq!(app.session.worlds.active.as_ref().map(|a| a.info.name.as_str()), Some("Evening Study"));
        assert!(app.ui.world.name.is_empty(), "RSUP-08: world.name must reset back to blank after duplicate create");
        assert!(app.ui.world.message.is_none());
    }
}

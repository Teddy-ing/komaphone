//! The compact Komaphone drawing shell. Every edit uses the existing editor command seam;
//! this module owns only presentation and transient view state.

use egui::{Rect, Response, RichText, Sense};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{PhotocraftApp, Tool, menus, panels, theme::Tokens};

/// Transient text buffer for invite codes or `komaphone://` links whose `Debug` representation
/// is always redacted so secrets never leak to logs or debug output (`HIC-09`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RedactedInput(String);

impl RedactedInput {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_mut_string(&mut self) -> &mut String {
        &mut self.0
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.0 = value.into();
    }
}

impl std::fmt::Debug for RedactedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"<redacted>\"")
    }
}

fn default_studio_mode() -> bool {
    true
}

fn deserialize_studio_mode<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let _legacy = bool::deserialize(deserializer)?;
    Ok(true)
}

/// Serializable view state, embedded in `UiState`. Native Komaphone enables the workspace;
/// reusable editor hosts retain their existing layout until they explicitly select it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceState {
    pub enabled: bool,
    pub drafts_open: bool,
    pub rename_layer: Option<u64>,
    pub rename_document: Option<u64>,
    pub layer_name: String,
    /// On-demand Layer Properties window for adjustment/fill/mask controls opened from the
    /// reused PhotoCraft Layers panel without expanding Komaphone into the full Advanced dock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub properties_open: bool,
    /// Dedicated toolbar-free Home Hub explicitly opened while solo drawings remain open.
    #[serde(default)]
    pub home_open: bool,
    /// Tracks an in-flight Save to gallery request started from the Workroom header so its
    /// confirmation or error surfaces in the Workroom status bar.
    #[serde(skip)]
    pub saving_to_gallery: bool,
    /// Transient invite code / `komaphone://` quick-join field on Home Hub (`HIC-09` redacted).
    #[serde(skip)]
    pub quick_join: RedactedInput,
    /// Inline validation or join feedback shown under Home Hub's quick-join bar (never holds raw codes).
    #[serde(skip)]
    pub quick_join_error: Option<String>,
    /// One-shot flag so Home Hub requests the gallery list automatically once per session.
    #[serde(skip)]
    pub home_gallery_requested: bool,
    /// Active document ID last observed by `sync_home_state`, so creating or opening a new
    /// document while `home_open` is true immediately transitions into Solo Drawing.
    #[serde(skip)]
    pub last_active_doc: Option<photocraft_doc::DocId>,
    /// Legacy adaptive drawing chrome flag. Komaphone is Studio-only; older persisted states
    /// storing `false` deserialize safely and always resolve to `true`.
    #[serde(default = "default_studio_mode", deserialize_with = "deserialize_studio_mode")]
    pub studio_mode: bool,
    /// Active Studio Mode right-sidebar top tab: `false` = Color, `true` = Swatches.
    #[serde(default)]
    pub studio_swatches_tab: bool,
    /// Krita-style right-click Quick Wheel state and persisted recent colors / favorites.
    #[serde(default)]
    pub quick_wheel: crate::komaphone_quick_wheel::QuickWheelState,
    /// Shared stacked right-dock splits, favorites, tags, and per-preset overrides (boxed per `HIC-10`).
    #[serde(default)]
    pub dock: Box<crate::komaphone_presets::KomaphoneDockState>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            enabled: false,
            drafts_open: false,
            rename_layer: None,
            rename_document: None,
            layer_name: String::new(),
            properties_open: false,
            home_open: false,
            saving_to_gallery: false,
            quick_join: RedactedInput::default(),
            quick_join_error: None,
            home_gallery_requested: false,
            last_active_doc: None,
            studio_mode: true,
            studio_swatches_tab: false,
            quick_wheel: crate::komaphone_quick_wheel::QuickWheelState::default(),
            dock: Box::default(),
        }
    }
}

/// Tools deliberately visible without a flyout or a keyboard shortcut.
pub const TOOLS: &[(Tool, &str)] = &[
    (Tool::Brush, "Brush"),
    (Tool::Pencil, "Pencil"),
    (Tool::Eraser, "Eraser"),
    (Tool::PaintBucket, "Fill"),
    (Tool::Eyedropper, "Pick color"),
    (Tool::RectMarquee, "Select"),
    (Tool::Lasso, "Lasso"),
    (Tool::Move, "Move"),
    (Tool::Rectangle, "Rectangle"),
    (Tool::EllipseShape, "Ellipse"),
    (Tool::Line, "Line"),
    (Tool::Type, "Text"),
    (Tool::Hand, "Pan"),
    (Tool::Zoom, "Zoom"),
];

#[derive(Clone, Copy)]
struct ControlRect {
    rect: Rect,
    frame: u64,
}

pub(crate) fn remember(ui: &egui::Ui, name: &str, response: &Response) {
    remember_rect(ui.ctx(), ui.clip_rect(), name, response.rect);
}

pub(crate) fn remember_rect(ctx: &egui::Context, clip: egui::Rect, name: &str, rect: egui::Rect) {
    let key = egui::Id::unique(("komaphone-control", name));
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| {
        if clip.contains(rect.center()) {
            data.insert_temp(key, ControlRect { rect: rect.intersect(clip), frame });
        } else {
            data.remove::<ControlRect>(key);
        }
    });
}

pub(crate) fn forget_rect(ctx: &egui::Context, name: &str) {
    let key = egui::Id::unique(("komaphone-control", name));
    ctx.data_mut(|data| {
        data.remove::<ControlRect>(key);
    });
}

pub(crate) fn forget_rects<'a>(ctx: &egui::Context, names: impl IntoIterator<Item = &'a str>) {
    ctx.data_mut(|data| {
        for name in names {
            data.remove::<ControlRect>(egui::Id::unique(("komaphone-control", name)));
        }
    });
}

/// Current or last completed frame's rectangle, useful for mouse-driven acceptance and
/// automation. Coordinates are points in the current egui viewport, never document pixels.
pub fn control_rect(ctx: &egui::Context, name: &str) -> Option<Rect> {
    let frame = ctx.cumulative_frame_nr();
    ctx.data(|data| data.get_temp::<ControlRect>(egui::Id::unique(("komaphone-control", name))))
        .filter(|control| control.frame == frame || control.frame.checked_add(1) == Some(frame))
        .map(|control| control.rect)
}

fn command(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, id: &str, params: Value) {
    let enabled = menus::is_enabled(app, id);
    let response = ui.add_enabled(enabled, egui::Button::new(label));
    remember(ui, id, &response);
    if response.clicked()
        && let Err(error) = menus::invoke(app, ui.ctx(), id, params)
    {
        app.ui.status = error;
    }
}

fn project_command(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
    }
}

/// Whether the dedicated toolbar-free Komaphone Home Hub currently owns the main window.
pub fn is_home_active(app: &PhotocraftApp) -> bool {
    app.ui.komaphone.enabled
        && !app.ui.world.open
        && !app.ui.canvas.open
        && !app.ui.gallery.open
        && !crate::komaphone_rooms::is_lobby_active(app)
        && !crate::komaphone_game_view::has_reveal(app)
        && (app.session.documents().is_empty() || app.ui.komaphone.home_open)
}

/// Auto-clear `home_open` when a new document becomes active via UI or engine command so opening
/// or creating any drawing immediately reveals Solo Drawing, while keeping existing drawings open
/// when the user explicitly clicked `← Home`.
pub(crate) fn sync_home_state(app: &mut PhotocraftApp) {
    let current = app.session.active().map(|doc| doc.doc.id);
    if app.ui.komaphone.home_open && current.is_some() && current != app.ui.komaphone.last_active_doc {
        app.ui.komaphone.home_open = false;
    }
    if !app.ui.gallery.open && app.session.gallery.opened_document {
        app.session.gallery.opened_document = false;
        app.ui.komaphone.home_open = false;
    }
    app.ui.komaphone.last_active_doc = current;
}

/// Toolbar-free full-window Home Hub; upstream credits remain in the editor's About window.
pub fn home(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    crate::komaphone_home::show(app, ui);
}

const HEADER_ONLY_CONTROL_IDS: &[&str] = &[
    "workspace.home",
    "workspace.workroom",
    "workspace.room",
    "workspace.gallery",
    "workspace.worlds",
    "komaphone.project.new",
    "workspace.saveToGallery",
    "file.placeEmbedded",
    "edit.undo",
    "edit.redo",
    "workspace.advanced",
];

fn forget_studio_and_presets(app: &PhotocraftApp, ctx: &egui::Context) {
    crate::komaphone_studio::forget_all_studio_controls(ctx);
    crate::komaphone_dock::forget_preset_rects(ctx, &app.session.tools.presets);
    forget_rects(ctx, ["studio.guide.row", "studio.guide.visible"]);
}

fn forget_all_drawing_controls(app: &PhotocraftApp, ctx: &egui::Context) {
    crate::komaphone_home::forget_drawing_controls(ctx);
    forget_studio_and_presets(app, ctx);
    forget_rects(ctx, ["workspace.advanced", "workspace.gallery", "file.placeEmbedded"]);
}

fn close_quick_wheel_if_open(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if app.ui.komaphone.quick_wheel.open {
        crate::komaphone_quick_wheel::close(app, ctx);
    } else {
        crate::komaphone_quick_wheel::forget_controls(ctx);
    }
}

fn forget_header_only_controls(ctx: &egui::Context) {
    forget_rects(ctx, HEADER_ONLY_CONTROL_IDS.iter().copied());
}

/// Draws curated chrome around the unmodified document canvas. Call once before the central
/// canvas panel. Shared dialogs, brush pickers and editor overlays still render afterward.
pub fn chrome(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if ui.ctx().data(|data| data.get_temp::<Tokens>(egui::Id::unique("photocraft-theme"))).is_none() {
        PhotocraftApp::setup_context(ui.ctx(), app.ui.theme);
    }
    app.ui.komaphone.studio_mode = true;
    sync_home_state(app);
    if crate::komaphone_rooms::is_lobby_active(app) {
        crate::komaphone_home::forget_home_controls(ui.ctx());
        forget_all_drawing_controls(app, ui.ctx());
        close_quick_wheel_if_open(app, ui.ctx());
        crate::komaphone_game_view::forget_party_controls(ui.ctx());
        crate::komaphone_reveal::forget_controls(ui.ctx());
        crate::komaphone_rooms::top_bar(app, ui);
        drafts_window(app, ui.ctx());
        if !crate::komaphone_rooms::is_lobby_active(app) {
            crate::komaphone_rooms::forget_lobby_controls(ui.ctx());
            ui.ctx().request_repaint();
        }
        return;
    }
    crate::komaphone_rooms::forget_lobby_controls(ui.ctx());
    if crate::komaphone_game_view::has_reveal(app) && !app.ui.gallery.open {
        crate::komaphone_home::forget_home_controls(ui.ctx());
        forget_all_drawing_controls(app, ui.ctx());
        close_quick_wheel_if_open(app, ui.ctx());
        crate::komaphone_game_view::forget_party_controls(ui.ctx());
        crate::komaphone_reveal::top_bar(app, ui);
        drafts_window(app, ui.ctx());
        if !crate::komaphone_game_view::has_reveal(app) || app.ui.gallery.open {
            crate::komaphone_reveal::forget_controls(ui.ctx());
            ui.ctx().request_repaint();
        }
        return;
    }
    crate::komaphone_reveal::forget_controls(ui.ctx());
    if is_home_active(app) {
        crate::komaphone_home::forget_drawing_controls(ui.ctx());
        forget_studio_and_presets(app, ui.ctx());
        close_quick_wheel_if_open(app, ui.ctx());
        crate::komaphone_game_view::forget_party_controls(ui.ctx());
        crate::komaphone_home::top_bar(app, ui);
        drafts_window(app, ui.ctx());
        if !is_home_active(app) {
            crate::komaphone_home::forget_home_controls(ui.ctx());
            ui.ctx().request_repaint();
        }
        return;
    }
    crate::komaphone_home::forget_home_controls(ui.ctx());
    if crate::komaphone_game_view::is_active_party_drawing(app) && !app.ui.gallery.open {
        forget_header_only_controls(ui.ctx());
        crate::komaphone_game_view::party_banner(app, ui);
        if crate::komaphone_rooms::is_lobby_active(app) {
            forget_all_drawing_controls(app, ui.ctx());
            close_quick_wheel_if_open(app, ui.ctx());
            crate::komaphone_game_view::forget_party_controls(ui.ctx());
            ui.ctx().request_repaint();
            return;
        }
    } else {
        crate::komaphone_game_view::forget_party_controls(ui.ctx());
        header(app, ui);
        if is_home_active(app) {
            crate::komaphone_home::forget_drawing_controls(ui.ctx());
            forget_studio_and_presets(app, ui.ctx());
            close_quick_wheel_if_open(app, ui.ctx());
            crate::komaphone_game_view::forget_party_controls(ui.ctx());
            ui.ctx().request_repaint();
            return;
        }
        if crate::komaphone_rooms::is_lobby_active(app) {
            forget_all_drawing_controls(app, ui.ctx());
            close_quick_wheel_if_open(app, ui.ctx());
            crate::komaphone_game_view::forget_party_controls(ui.ctx());
            ui.ctx().request_repaint();
            return;
        }
        if app.ui.gallery.open {
            forget_studio_and_presets(app, ui.ctx());
            close_quick_wheel_if_open(app, ui.ctx());
            return;
        }
        if !app.ui.komaphone.enabled {
            forget_studio_and_presets(app, ui.ctx());
            close_quick_wheel_if_open(app, ui.ctx());
        }
    }
    if !editing_in_progress(app) {
        sanitize_komaphone_brush(app);
    }
    if matches!(app.ui.tool, Tool::Brush | Tool::Pencil | Tool::Eraser | Tool::Line) && app.ui.transform.is_none() {
        crate::komaphone_studio::studio_options_bar(app, ui);
    } else {
        panels::options_bar(app, ui);
    }
    footer(app, ui);
    crate::komaphone_studio::studio_tools_rail(app, ui);
    crate::komaphone_studio::studio_sidebar(app, ui);
    drafts_window(app, ui.ctx());
    properties_window(app, ui.ctx());
}

/// Returns `true` when `preset` belongs to the hidden `Blenders` group or enables Color Smudge.
pub(crate) fn is_blender_preset(preset: &photocraft_paint::BrushPreset) -> bool {
    preset.group.eq_ignore_ascii_case("Blenders") || preset.brush.smudge.is_some()
}

/// Returns `true` when Komaphone is currently presenting its drawing shell (Solo, Party, or
/// Shared Canvas) rather than the upstream `Advanced` workspace.
pub(crate) fn hides_blender_ui(app: &PhotocraftApp) -> bool {
    app.ui.komaphone.enabled || app.ui.world.open
}

/// Maps any saved or active Color Smudge / Blender tool or preset cleanly back to `Brush` while
/// inside Komaphone. Leaves the `Advanced` workspace untouched.
pub(crate) fn sanitize_komaphone_brush(app: &mut PhotocraftApp) {
    if !hides_blender_ui(app) {
        return;
    }
    if app.ui.tool == Tool::Smudge {
        crate::tool_memory::select(app, Tool::Brush);
        crate::paint_mouse::sync_tool_brush(app);
    }
    let has_blender_preset = app
        .session
        .tools
        .current_preset
        .as_deref()
        .is_some_and(|name| app.session.tools.presets.iter().any(|p| p.name.eq_ignore_ascii_case(name) && is_blender_preset(p)));
    if app.session.tools.brush.smudge.is_some() || has_blender_preset {
        if has_blender_preset
            && let Some(fallback) =
                app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case("Hard Round") && !is_blender_preset(p)).map(|p| p.name.clone())
            && app.run("tools.setBrush", json!({ "preset": fallback })).is_ok()
        {
            crate::komaphone_presets::acknowledge_brush_state(app);
            return;
        }
        let before = app.session.tools.brush.clone();
        let mut after = before.clone();
        after.smudge = None;
        if before != after {
            crate::brush_panel::commit(app, &before, &after);
        }
        if has_blender_preset {
            app.session.tools.current_preset = None;
        }
    }
}

/// Ensure `app.ui.tool` is represented in the Studio Workroom rail (`TOOLS`) and carries no
/// Blender/smudge state, so returning from `Advanced` never leaves an unsupported tool active.
pub(crate) fn ensure_workroom_tool(app: &mut PhotocraftApp) {
    app.ui.komaphone.studio_mode = true;
    let valid = TOOLS.iter().any(|(tool, _)| *tool == app.ui.tool);
    if !valid {
        crate::tool_memory::select(app, Tool::Brush);
    }
    crate::paint_mouse::sync_tool_brush(app);
    sanitize_komaphone_brush(app);
}

/// A discoverable route back from the unchanged Advanced editor.
pub fn advanced_return(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    egui::Panel::top("komaphone-return").exact_size(28.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(10, 2))).show(
        ui,
        |ui| {
            ui.horizontal(|ui| {
                let response = ui.button("Return to Komaphone drawing");
                remember(ui, "workspace.drawing", &response);
                if response.clicked() {
                    app.ui.komaphone.enabled = true;
                    ensure_workroom_tool(app);
                }
                ui.label(RichText::new("Advanced workspace").color(tokens.text_dim));
            });
        },
    );
}

/// Explicit dimension label for deep-zoom continuous canvases that have no fixed pixel bounds.
pub(crate) const UNBOUNDED_CANVAS_LABEL: &str = "Unbounded canvas";

fn format_si_zoom(scaled: f64, suffix: &str) -> String {
    let rounded = (scaled * 10.0).round() / 10.0;
    let formatted = format!("{rounded:.1}");
    let trimmed = formatted.strip_suffix(".0").unwrap_or(&formatted);
    format!("Zoom {trimmed}{suffix}×")
}

/// Format a non-negative finite number `< 10_000` with two decimals and thousands grouping
/// (e.g. `1234.5` -> `"1,234.50"`, `9999.99` -> `"9,999.99"`).
fn format_grouped_f64_2(cents: u64) -> String {
    let whole = cents / 100;
    let frac = cents % 100;
    if whole >= 1_000 { format!("{},{:03}.{:02}", whole / 1_000, whole % 1_000, frac) } else { format!("{whole}.{frac:02}") }
}

/// Accurate scale readout for deep-zoom continuous canvases, retaining exact depth semantics
/// (`100^depth * zoom`) without inventing finite full-world dimensions or misleading percentages.
pub(crate) fn deep_canvas_scale_label(camera: &photocraft_engine::scene::Camera) -> String {
    let scale = camera.zoom * 100.0_f64.powi(i32::from(camera.region.depth));
    if !scale.is_finite() || scale <= 0.0 {
        return "Scale unavailable".into();
    }
    if scale < 10_000.0 {
        let cents = (scale * 100.0).round() as u64;
        if cents < 1_000_000 { format!("Zoom {}×", format_grouped_f64_2(cents)) } else { "Zoom 10k×".into() }
    } else if scale < 1_000_000.0 {
        let k = scale / 1_000.0;
        if (k * 10.0).round() < 10_000.0 { format_si_zoom(k, "k") } else { "Zoom 1M×".into() }
    } else if scale < 1_000_000_000.0 {
        let m = scale / 1_000_000.0;
        if (m * 10.0).round() < 10_000.0 { format_si_zoom(m, "M") } else { "Zoom 1B×".into() }
    } else if scale < 1_000_000_000_000.0 {
        let b = scale / 1_000_000_000.0;
        if (b * 10.0).round() < 10_000.0 { format_si_zoom(b, "B") } else { "Zoom 1T×".into() }
    } else if scale < 1_000_000_000_000_000.0 {
        let t = scale / 1_000_000_000_000.0;
        if (t * 10.0).round() < 10_000.0 { format_si_zoom(t, "T") } else { format!("Zoom {scale:.1e}×") }
    } else {
        format!("Zoom {scale:.1e}×")
    }
}

/// Return directly to the toolbar-free Komaphone Home Hub without closing open solo drawings or
/// altering unsaved work. Refuses cleanly while a continuous-canvas stroke is still uncommitted.
pub fn open_home(app: &mut PhotocraftApp) -> bool {
    if app.ui.world.open && app.ui.world.unfinished() {
        app.ui.world.message = Some("Save or retry the unfinished stroke before returning to Home.".into());
        return false;
    }
    if app.ui.canvas.open && app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before returning to Home.".into());
        return false;
    }
    if app.ui.canvas.open && app.session.canvases.flight.is_some() {
        let _ = app.run("komaphone.canvas.flight", json!({"state":"cancel"}));
    }
    app.ui.world.open = false;
    app.ui.canvas.open = false;
    app.ui.gallery.open = false;
    app.ui.gallery.reset_viewer();
    app.ui.rooms.open = false;
    app.ui.rooms.view_reveal = false;
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = true;
    app.ui.komaphone.quick_join_error = None;
    app.ui.komaphone.last_active_doc = app.session.active().map(|doc| doc.doc.id);
    true
}

/// Return directly to the Komaphone drawing workroom from Home Hub, Gallery, Canvases, Shared
/// canvases, Party/Private room, or Reveal without creating a new draft, altering open
/// tabs/selection/unsaved work, or changing phase/assignment restrictions. Refuses cleanly while
/// a continuous-canvas stroke is still uncommitted.
pub fn open_workroom(app: &mut PhotocraftApp) -> bool {
    if app.ui.world.open && app.ui.world.unfinished() {
        app.ui.world.message = Some("Save or retry the unfinished stroke before returning to Solo Drawing.".into());
        return false;
    }
    if app.ui.canvas.open && app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before returning to Solo Drawing.".into());
        return false;
    }
    if app.ui.canvas.open && app.session.canvases.flight.is_some() {
        let _ = app.run("komaphone.canvas.flight", json!({"state":"cancel"}));
    }
    app.ui.world.open = false;
    app.ui.canvas.open = false;
    app.ui.gallery.open = false;
    app.ui.gallery.reset_viewer();
    app.ui.rooms.open = false;
    app.ui.rooms.view_reveal = false;
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.last_active_doc = app.session.active().map(|doc| doc.doc.id);
    ensure_workroom_tool(app);
    true
}

/// Readiness check for the Workroom header's explicit Save to gallery action.
pub fn workroom_save_to_gallery_state(app: &PhotocraftApp) -> Result<&'static str, &'static str> {
    if !app.session.gallery.available() {
        return Err("Gallery storage is unavailable");
    }
    if app.session.gallery.busy() {
        return Err("Gallery is busy; wait a moment");
    }
    let Some(doc) = app.session.active() else {
        return Err("Open or create a drawing first");
    };
    if app.session.local_replay.excluded_reason(doc.doc.id).is_some() {
        return Err("External documents use File > Save instead of Gallery");
    }
    if app.session.is_active_party_document(doc.doc.id) {
        return Err("Party room drawings save together when the game reveals");
    }
    if editing_in_progress(app) || !app.session.local_document_saved(doc.doc.id) {
        return Err("Wait for local saving to finish before saving to gallery");
    }
    let has_saved = app
        .session
        .local_projects
        .status(doc.doc.id)
        .project
        .is_some_and(|project| app.session.gallery.items.iter().any(|item| item.id == project && !item.draft && !item.trashed));
    if has_saved { Ok("Update the saved copy of this drawing in Gallery > Saved") } else { Ok("Save this drawing to Gallery > Saved") }
}

/// Crisp matte `"Home"` back button with a vector left-arrow painted directly via `ui.painter()`,
/// avoiding Unicode arrow glyphs (`U+2190`) absent from default test fonts (`Ubuntu-Light`).
pub(crate) fn home_back_button(ui: &mut egui::Ui, enabled: bool) -> Response {
    let tokens = Tokens::get(ui.ctx());
    let pad = ui.spacing().button_padding;
    let arrow_w = 10.0;
    let gap = 4.0;
    let galley = ui.painter().layout_no_wrap("Home".into(), egui::TextStyle::Button.resolve(ui.style()), if enabled { tokens.text } else { tokens.text_dim });
    let size = egui::vec2(pad.x * 2.0 + arrow_w + gap + galley.size().x, (pad.y * 2.0 + galley.size().y).max(ui.spacing().interact_size.y));
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let visuals = if enabled { ui.style().interact(&resp) } else { &ui.style().visuals.widgets.noninteractive };
        ui.painter().rect(rect, visuals.corner_radius, visuals.weak_bg_fill, visuals.bg_stroke, egui::StrokeKind::Inside);
        let ink = if enabled { visuals.text_color() } else { tokens.text_dim };
        let cy = rect.center().y;
        let x0 = rect.left() + pad.x + 1.5;
        let x1 = x0 + arrow_w - 2.0;
        let stroke = egui::Stroke::new(1.3, ink);
        ui.painter().line_segment([egui::pos2(x1, cy), egui::pos2(x0, cy)], stroke);
        ui.painter().line(vec![egui::pos2(x0 + 3.2, cy - 3.2), egui::pos2(x0, cy), egui::pos2(x0 + 3.2, cy + 3.2)], stroke);
        let text_pos = egui::pos2(rect.left() + pad.x + arrow_w + gap, cy - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Home"));
    resp
}

fn header(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if app.ui.komaphone.saving_to_gallery && !app.session.gallery.busy() {
        app.ui.komaphone.saving_to_gallery = false;
        if let Some(error) = &app.session.gallery.error {
            app.ui.status = error.clone();
            app.ui.status_error = true;
        } else if let Some(notice) = &app.session.gallery.notice {
            app.ui.status = notice.clone();
            app.ui.status_error = false;
        }
    }
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    egui::Panel::top("komaphone-header")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), 42.0))
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(6, 0)))
        .show(ui, |ui| {
            let full = ui.max_rect();
            let compact = full.width() < 1380.0;
            crate::zoom_field::set_title_bar_rect(ui.ctx(), full);
            ui.painter().hline(full.x_range(), full.bottom() - 0.5, egui::Stroke::new(1.0, tokens.separator));
            let left_end = ui
                .horizontal_centered(|ui| {
                    if compact {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.spacing_mut().button_padding = egui::vec2(3.5, 2.5);
                        ui.style_mut().text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(11.5));
                    } else {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
                    }
                    ui.add_space(caption_left);
                    let home_btn = home_back_button(ui, true).on_hover_text("Return to Komaphone Home without closing open drawings");
                    remember(ui, "workspace.home", &home_btn);
                    if home_btn.clicked() {
                        open_home(app);
                    }
                    ui.separator();
                    let in_workroom = !app.ui.gallery.open && !crate::komaphone_game_view::has_reveal(app);
                    let response = ui.add(egui::Button::new("Solo Drawing").selected(in_workroom)).on_hover_text("Return to Solo Drawing with open drawings");
                    remember(ui, "workspace.workroom", &response);
                    if response.clicked() {
                        open_workroom(app);
                    }
                    let response = ui.add(egui::Button::new("Party Game").selected(app.ui.rooms.open));
                    remember(ui, "workspace.room", &response);
                    if response.clicked() {
                        if crate::komaphone_account::is_signed_in_or_paired(app) || app.session.rooms.status.room.is_some() {
                            app.ui.gallery.open = false;
                            app.ui.gallery.reset_viewer();
                            app.ui.komaphone.home_open = false;
                            app.ui.rooms.open = true;
                        } else {
                            crate::komaphone_account::open_sign_in_gate(
                                app,
                                Some(crate::komaphone_account::PostSignInTarget::PartyGame { join_code: false }),
                                None,
                            );
                        }
                    }
                    let response = ui.add(egui::Button::new("Gallery").selected(app.ui.gallery.open));
                    remember(ui, "workspace.gallery", &response);
                    if response.clicked() {
                        crate::komaphone_gallery::open(app);
                    }
                    let response = ui.button("Shared Canvases");
                    remember(ui, "workspace.worlds", &response);
                    if response.clicked() {
                        if app.session.worlds.connected() {
                            app.ui.komaphone.home_open = false;
                            crate::komaphone_world::open(app);
                        } else {
                            crate::komaphone_account::open_sign_in_gate(app, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases), None);
                        }
                    }
                    ui.separator();
                    let response = ui.button("New").on_hover_text("Create a new solo drawing");
                    remember(ui, "komaphone.project.new", &response);
                    if response.clicked() {
                        match app.run("komaphone.project.new", json!({})) {
                            Ok(_) => {
                                open_workroom(app);
                            }
                            Err(error) => app.ui.status = error,
                        }
                    }
                    if in_workroom {
                        let save_state = workroom_save_to_gallery_state(app);
                        let (enabled, tooltip) = match save_state {
                            Ok(tip) => (true, tip),
                            Err(reason) => (false, reason),
                        };
                        let response = ui.add_enabled(enabled, egui::Button::new("Save")).on_hover_text(tooltip).on_disabled_hover_text(tooltip);
                        remember(ui, "workspace.saveToGallery", &response);
                        if response.clicked() {
                            match app.run("komaphone.gallery.save", json!({})) {
                                Ok(_) => {
                                    app.ui.komaphone.saving_to_gallery = true;
                                    app.ui.status = "Saving to gallery…".into();
                                    app.ui.status_error = false;
                                }
                                Err(error) => {
                                    app.ui.status = error;
                                    app.ui.status_error = true;
                                }
                            }
                        }
                    } else {
                        forget_rect(ui.ctx(), "workspace.saveToGallery");
                    }
                    let import_enabled = menus::is_enabled(app, "file.placeEmbedded");
                    let import_btn = ui.add_enabled(import_enabled, egui::Button::new("Import")).on_hover_text("Import image");
                    remember(ui, "file.placeEmbedded", &import_btn);
                    if import_btn.clicked()
                        && let Err(error) = menus::invoke(app, ui.ctx(), "file.placeEmbedded", json!({}))
                    {
                        app.ui.status = error;
                    }
                    ui.separator();
                    command(app, ui, "Undo", "edit.undo", json!({}));
                    command(app, ui, "Redo", "edit.redo", json!({}));
                    let response = ui.button("Advanced").on_hover_text("Open the full editor without changing your drawing");
                    remember(ui, "workspace.advanced", &response);
                    if response.clicked() {
                        app.ui.komaphone.enabled = false;
                    }
                    ui.cursor().left()
                })
                .inner;
            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 6.0 } else { full.right() };
            let right_rect = egui::Rect::from_min_max(egui::pos2(left_end.min(right_edge), full.top()), egui::pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(egui::Layout::right_to_left(egui::Align::Center)));
            right_ui.spacing_mut().item_spacing.x = if compact { 4.0 } else { 6.0 };
            crate::komaphone_account::pill(app, &mut right_ui);
            let right_start = right_ui.cursor().right();
            let drag_l = (left_end + 4.0).min(right_start);
            let drag_r = (right_start - 4.0).max(drag_l);
            let drag_rect = egui::Rect::from_x_y_ranges(drag_l..=drag_r, full.y_range());
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), drag_rect));
            if drag_rect.width() > 4.0 {
                let response = ui.interact(drag_rect, egui::Id::unique("komaphone-header-drag"), Sense::click_and_drag());
                if response.drag_started() && app.custom_titlebar {
                    crate::titlebar::start_os_move(ui.ctx());
                }
                if response.double_clicked() && app.custom_titlebar {
                    let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
            }
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
}

pub(crate) fn layers(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    let guide_editing = app.session.animation_guide_editing();
    ui.horizontal(|ui| {
        ui.strong(tl!("Layers"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let menu_btn = ui.add_enabled_ui(!guide_editing, crate::widgets::panel_menu_button).inner;
            remember(ui, "layers.menu", &menu_btn);
            if !guide_editing {
                egui::Popup::menu(&menu_btn).show(|ui| {
                    crate::widgets::style_spectrum_popup_menu(ui);
                    ui.set_min_width(190.0);
                    panels::layer_row_ui::panel_menu(app, ui);
                });
            }
        });
    });
    if let Some(reason) = app.session.room_active_edit_refusal() {
        egui::Frame::NONE.fill(tokens.field).corner_radius(tokens.radius_sm).inner_margin(egui::Margin::symmetric(8, 5)).show(ui, |ui| {
            ui.label(RichText::new(reason).small().color(tokens.text_dim));
        });
        ui.add_space(4.0);
    }
    if app.session.active().is_none() {
        forget_rects(ui.ctx(), ["studio.guide.row", "studio.guide.visible"]);
        ui.label(RichText::new("Create or reopen a drawing to begin.").color(tokens.text_dim));
        return;
    }
    if app.session.animation_guide_eligible() || app.session.animation_guide_editing() {
        let editing = app.session.animation_guide_editing();
        let visible = app.session.animation_guide_visible();
        let row_w = ui.available_width().max(1.0);
        let (row_rect, row_resp) = ui.allocate_exact_size(egui::vec2(row_w, 26.0), Sense::click());
        let (fill, border, text_color) = if editing {
            crate::komaphone_game_view::guide_surface_colors(&tokens, tokens.card, 0.16)
        } else if row_resp.hovered() {
            (tokens.hover, tokens.card_border, tokens.text)
        } else {
            (tokens.field, tokens.card_border, tokens.text)
        };
        if ui.is_rect_visible(row_rect) {
            ui.painter().rect(row_rect, egui::CornerRadius::same(4), fill, egui::Stroke::new(1.0, border), egui::StrokeKind::Inside);
        }
        let mut toggle_visible = false;
        let mut eye_clicked = false;
        let mut child =
            ui.new_child(egui::UiBuilder::new().max_rect(row_rect.shrink2(egui::vec2(4.0, 2.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
        child.spacing_mut().item_spacing.x = 6.0;
        let (eye_rect, eye_resp) = child.allocate_exact_size(egui::vec2(20.0, 20.0), Sense::click());
        let eye_tint = if visible { text_color } else { tokens.text_dim };
        crate::icons::paint(&child, eye_rect, if visible { "eye" } else { "eye-off" }, 13.5, eye_tint);
        let eye_resp = eye_resp.on_hover_text("Show/hide outgoing Guide layer");
        eye_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, visible, "Show/hide outgoing Guide layer"));
        remember(&child, "studio.guide.visible", &eye_resp);
        if eye_resp.clicked() {
            toggle_visible = true;
            eye_clicked = true;
        }
        child.add(egui::Label::new(RichText::new("Guide").strong().size(12.0).color(text_color)).selectable(false));
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let chip_galley = ui.painter().layout_no_wrap("GUIDE".to_owned(), egui::FontId::proportional(9.5), tokens.text);
            let chip_size = egui::vec2(chip_galley.size().x + 8.0, 16.0);
            let (chip_rect, _) = ui.allocate_exact_size(chip_size, Sense::hover());
            if ui.is_rect_visible(chip_rect) {
                ui.painter().rect(chip_rect, egui::CornerRadius::same(3), tokens.card, egui::Stroke::new(1.0, tokens.warning), egui::StrokeKind::Inside);
                ui.painter().galley(chip_rect.center() - chip_galley.size() * 0.5, chip_galley, tokens.text);
            }
        });
        let row_resp = row_resp.on_hover_text("Outgoing handoff guide — not exported or submitted");
        row_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, editing, "Guide"));
        remember(ui, "studio.guide.row", &row_resp);
        if toggle_visible {
            if let Err(err) = app.run("komaphone.animation.setGuideVisible", json!({"visible": !visible})) {
                app.ui.status = err;
            }
        } else if row_resp.clicked()
            && !eye_clicked
            && let Err(err) = app.run("komaphone.animation.setGuideMode", json!({}))
        {
            app.ui.status = err;
        }
        if app.session.animation_guide_editing() {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new("Switch back to art to edit layers").small().color(tokens.text_dim)).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Return to art").clicked()
                        && let Err(err) = app.run("komaphone.animation.setGuideMode", json!({"enabled": false}))
                    {
                        app.ui.status = err;
                    }
                });
            });
        }
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
    } else {
        forget_rects(ui.ctx(), ["studio.guide.row", "studio.guide.visible"]);
    }
    ui.scope(|ui| {
        if app.session.animation_guide_editing() {
            ui.disable();
        }
        // Match PhotoCraft's dock body spacing so layer rows, Blend/Opacity/Fill and the footer
        // lay out identically in both Pro and Studio themes.
        ui.spacing_mut().item_spacing.y = if tokens.pro { 0.0 } else { 6.0 };
        panels::layers(app, ui);
    });
}

fn properties_window(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if !app.ui.komaphone.properties_open {
        return;
    }
    if app.session.active().is_none() {
        app.ui.komaphone.properties_open = false;
        return;
    }
    let mut open = true;
    let content = ctx.content_rect();
    let default_pos = egui::pos2((content.right() - 600.0).max(120.0), (content.top() + 92.0).max(56.0));
    egui::Window::new(tl!("Layer Properties"))
        .id(egui::Id::unique("komaphone-layer-properties"))
        .open(&mut open)
        .default_pos(default_pos)
        .default_width(280.0)
        .min_width(240.0)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                panels::properties_body(app, ui);
            });
        });
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        open = false;
    }
    app.ui.komaphone.properties_open = open;
}

/// A local acknowledgment describes completed edits, never an in-progress preview. Keeping
/// this presentation predicate separate also lets input tests assert the visible guarantee.
pub fn local_save_label(app: &PhotocraftApp) -> String {
    let Some(document) = app.session.active() else { return "Your local drawings stay on this computer.".into() };
    if let Some(reason) = app.session.local_replay.excluded_reason(document.doc.id) {
        return format!("External document · use File > Save: {reason}");
    }
    if app.session.local_projects.status(document.doc.id).error.is_some() || app.session.local_projects.error.is_some() {
        return app.session.local_projects.status_text(document.doc.id);
    }
    if editing_in_progress(app) {
        "Drawing · Unsaved".into()
    } else if app.session.local_replay.pending_for(document.doc.id) > 0 {
        "Unsaved · waiting for local storage".into()
    } else {
        app.session.local_projects.status_text(document.doc.id)
    }
}

/// Previews have not necessarily entered the engine yet, so a preceding save acknowledgment
/// cannot certify them. The close guard uses the same rule as the visible save status.
pub(crate) fn editing_in_progress(app: &PhotocraftApp) -> bool {
    app.drag.as_ref().is_some_and(|drag| !matches!(drag.tool, Tool::Hand | Tool::Zoom | Tool::RotateView | Tool::Eyedropper | Tool::ColorSampler | Tool::Ruler))
        || app.live_stroke.is_some()
        || app.ui.text_edit.is_some()
        || app.ui.transform.is_some()
        || app.ui.pen.is_some()
        || app.ui.rooms.corpse_view.height_drag.is_some()
        || crate::tools::gradient_ui::editing(app)
}

fn footer(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    egui::Panel::bottom("komaphone-status").exact_size(46.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(10, 2))).show(
        ui,
        |ui| {
            ui.horizontal(|ui| {
                let show_doc_metrics = !crate::komaphone_game_view::has_reveal(app);
                if let Some((id, dims)) = app
                    .session
                    .active()
                    .map(|document| (document.doc.id, crate::chrome_ui::document_dimensions_text(&document.doc, &app.session.prefs().units_and_rulers)))
                {
                    if show_doc_metrics {
                        if let Some(field) = crate::chrome_ui::active_zoom_field(app, ui, 64.0) {
                            remember(ui, "workspace.zoom", &field);
                        }
                        ui.add_space(6.0);
                        let dim_text = tl!(&dims);
                        let dim_resp = ui.add(egui::Label::new(RichText::new(dim_text).color(tokens.text_dim).size(12.0)).truncate()).on_hover_text(dim_text);
                        remember(ui, "workspace.dimensions", &dim_resp);
                        ui.separator();
                    }
                    let status = local_save_label(app);
                    let sync_label = app.session.room_sync_label(id);
                    let has_retry = app.session.local_projects.status(id).error.is_some() || app.session.local_projects.error.is_some();
                    let hint = "Wheel: zoom · Space + drag: pan";
                    let hint_reserve = 220.0;
                    // Keep narrow layouts and high DPI free of overlap by bounding left status text
                    // before placing the right-aligned navigation hint.
                    let show_hint = ui.available_width() >= hint_reserve + 180.0;
                    let left_budget = if show_hint { (ui.available_width() - hint_reserve).max(60.0) } else { ui.available_width().max(60.0) };
                    ui.allocate_ui_with_layout(egui::vec2(left_budget, ui.spacing().interact_size.y), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(&status).truncate()).on_hover_text(&status);
                        if has_retry && ui.button("Retry save").clicked() {
                            project_command(app, "komaphone.project.retry", json!({}));
                        }
                        if ui.available_width() >= 70.0 {
                            ui.separator();
                            ui.add(egui::Label::new(RichText::new(sync_label).color(tokens.text_dim)).truncate()).on_hover_text(sync_label);
                        }
                    });
                    if show_hint {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(hint).color(tokens.text_dim));
                        });
                    }
                } else {
                    ui.add(egui::Label::new("Your local drawings stay on this computer.").truncate());
                    if ui.available_width() >= 220.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new("Wheel: zoom · Space + drag: pan").color(tokens.text_dim));
                        });
                    }
                }
            });
            if !app.ui.status.is_empty() {
                let status_color =
                    if app.ui.status_error && crate::theme::contrast_ratio(tokens.danger, tokens.chrome) >= 4.5 { tokens.danger } else { tokens.text_dim };
                ui.add(egui::Label::new(RichText::new(&app.ui.status).small().color(status_color)).truncate()).on_hover_text(&app.ui.status);
            }
        },
    );
}

fn drafts_window(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if !app.ui.komaphone.drafts_open {
        return;
    }
    let mut open = true;
    egui::Window::new("Local drafts").id(egui::Id::unique("komaphone-drafts")).open(&mut open).default_width(500.0).show(ctx, |ui| {
        ui.label("Reopen the last confirmed local revision. Originals and replay history are retained.");
        if let Some(usage) = &app.session.local_projects.usage {
            ui.label(format!("Storage: {:.1} MiB of {:.0} MiB", usage.stored_bytes as f64 / 1_048_576.0, usage.quota_bytes as f64 / 1_048_576.0));
        }
        ui.small("Drafts and unsynced edits are never deleted automatically.");
        if !app.session.local_projects.available() {
            ui.label("Local storage is unavailable. Your drawing is not yet saved locally.");
        }
        if let Some(error) = &app.session.local_projects.error {
            ui.label(error);
        }
        if let Some(notice) = &app.session.local_projects.notice {
            ui.label(notice);
        }
        if ui.button("Refresh drafts").clicked() {
            project_command(app, "komaphone.project.list", json!({}));
        }
        if app.session.local_projects.loading() {
            ui.spinner();
        }
        let drafts: Vec<_> = app
            .session
            .local_projects
            .drafts
            .iter()
            .map(|draft| (draft.project.as_str().to_owned(), draft.title.clone(), draft.revision, draft.updated_at.clone()))
            .collect();
        if drafts.is_empty() && !app.session.local_projects.loading() {
            ui.label("No saved drafts yet. Start a new drawing to create one.");
        }
        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for (project, title, revision, date) in drafts {
                ui.push_id(&project, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("Open").clicked() {
                            project_command(app, "komaphone.project.open", json!({"project":project}));
                        }
                        ui.vertical(|ui| {
                            ui.strong(title);
                            let formatted = crate::komaphone_time::format_compact(&date);
                            let response = ui.small(format!("Revision {revision} · {}", formatted.display));
                            if let Some(tooltip) = &formatted.tooltip {
                                response.on_hover_text(tooltip);
                            }
                        });
                    });
                    ui.separator();
                });
            }
        });
    });
    app.ui.komaphone.drafts_open = open;
}

#[cfg(test)]
mod tests {
    use super::{HEADER_ONLY_CONTROL_IDS, chrome, control_rect, deep_canvas_scale_label, ensure_workroom_tool};
    use crate::{PhotocraftApp, Services, Tool};
    use photocraft_engine::Session;
    use photocraft_engine::party::{DeviceId, Participant, ParticipantId};
    use photocraft_engine::scene::{Camera, CanvasId, RegionKey, Wide};
    use serde_json::json;

    fn cam(depth: u8, zoom: f64) -> Camera {
        Camera {
            canvas: CanvasId::new("00000000000000000000000000000001").unwrap(),
            region: RegionKey { depth, ..RegionKey::default() },
            offset: [Wide(0), Wide(0)],
            zoom,
        }
    }

    #[test]
    fn deep_canvas_scale_label_formats_grouped_and_si_suffixes_k_m_b_t_before_scientific() {
        assert_eq!(deep_canvas_scale_label(&cam(0, 1.0)), "Zoom 1.00×");
        assert_eq!(deep_canvas_scale_label(&cam(0, 999.99)), "Zoom 999.99×");
        assert_eq!(deep_canvas_scale_label(&cam(1, 10.0)), "Zoom 1,000.00×");
        assert_eq!(deep_canvas_scale_label(&cam(1, 12.345)), "Zoom 1,234.50×");
        assert_eq!(deep_canvas_scale_label(&cam(1, 99.9999)), "Zoom 9,999.99×");
        assert_eq!(deep_canvas_scale_label(&cam(2, 1.0)), "Zoom 10k×");
        assert_eq!(deep_canvas_scale_label(&cam(1, 999.99)), "Zoom 100k×");
        assert_eq!(deep_canvas_scale_label(&cam(2, 10.0)), "Zoom 100k×");
        assert_eq!(deep_canvas_scale_label(&cam(2, 15.0)), "Zoom 150k×");
        assert_eq!(deep_canvas_scale_label(&cam(2, 15.24)), "Zoom 152.4k×");
        assert_eq!(deep_canvas_scale_label(&cam(3, 1.0)), "Zoom 1M×");
        assert_eq!(deep_canvas_scale_label(&cam(3, 1.5)), "Zoom 1.5M×");
        assert_eq!(deep_canvas_scale_label(&cam(4, 1.0)), "Zoom 100M×");
        assert_eq!(deep_canvas_scale_label(&cam(4, 12.0)), "Zoom 1.2B×");
        assert_eq!(deep_canvas_scale_label(&cam(6, 1.0)), "Zoom 1T×");
        assert_eq!(deep_canvas_scale_label(&cam(6, 12.5)), "Zoom 12.5T×");
        assert_eq!(deep_canvas_scale_label(&cam(7, 10.0)), "Zoom 1.0e15×");
        assert_eq!(deep_canvas_scale_label(&cam(0, 0.0)), "Scale unavailable");
        assert_eq!(deep_canvas_scale_label(&cam(0, -1.0)), "Scale unavailable");
        assert_eq!(deep_canvas_scale_label(&cam(0, f64::NAN)), "Scale unavailable");
        assert_eq!(deep_canvas_scale_label(&cam(200, 1.0)), "Scale unavailable");
    }

    #[test]
    fn solo_header_fits_1280x720_with_account_pill_and_captions() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let caption_left_edge = 1280.0 - crate::titlebar::BUTTON_WIDTH * 3.0 - 6.0;
        for signed_in in [false, true] {
            let mut app = PhotocraftApp::new(Session::new(), Services::default());
            app.ui.komaphone.enabled = true;
            app.custom_titlebar = true;
            app.run("file.new", json!({"width": 512, "height": 512})).unwrap();
            if signed_in {
                app.session.rooms.status.paired = true;
                app.session.rooms.status.profile = Some(Participant {
                    id: ParticipantId::new("00000000000000000000000000000007").unwrap(),
                    device: DeviceId::new("00000000000000000000000000000017").unwrap(),
                    display_name: "BartholomewTheThirdLong".into(),
                });
            }
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, app.ui.theme);
            for _ in 0..2 {
                ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                    chrome(&mut app, ui);
                })
                .textures_delta
                .clear();
            }
            assert!(control_rect(&ctx, "komaphone.mode.toggle").is_none(), "Simple/Studio toggle must be removed");
            assert!(control_rect(&ctx, "workspace.canvases").is_none(), "Local Canvases header button must be removed");
            let mut ids: Vec<&str> = HEADER_ONLY_CONTROL_IDS.to_vec();
            ids.push("account.pill");
            let rects: Vec<(&str, egui::Rect)> =
                ids.iter().map(|id| (*id, control_rect(&ctx, id).unwrap_or_else(|| panic!("missing header rect {id} (signed_in={signed_in})")))).collect();
            for (id, rect) in &rects {
                assert!(rect.width() > 16.0, "{id} too narrow: {rect:?} (signed_in={signed_in})");
                assert!(rect.height() >= 18.0, "{id} too short: {rect:?} (signed_in={signed_in})");
                assert!(rect.left() >= 0.0 && rect.right() <= caption_left_edge + 0.05, "{id} overlaps captions ({caption_left_edge}): {rect:?}");
            }
            for pair in rects.windows(2) {
                let (la, ra) = pair[0];
                let (lb, rb) = pair[1];
                assert!(ra.right() <= rb.left() + 0.05, "header overlap between {la} ({ra:?}) and {lb} ({rb:?}) (signed_in={signed_in})");
            }
        }
    }

    #[test]
    fn studio_only_deserializes_legacy_studio_mode_false_and_sanitizes_blender() {
        let legacy: super::WorkspaceState = serde_json::from_value(json!({"enabled": true, "studio_mode": false})).unwrap();
        assert!(legacy.studio_mode, "legacy studio_mode=false must resolve to Studio");
        let missing: super::WorkspaceState = serde_json::from_value(json!({"enabled": true})).unwrap();
        assert!(missing.studio_mode, "missing studio_mode must default to Studio");

        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.studio_mode = false;
        app.ui.tool = Tool::Lasso;
        ensure_workroom_tool(&mut app);
        assert!(app.ui.komaphone.studio_mode, "Komaphone is always Studio-only");
        assert_eq!(app.ui.tool, Tool::Lasso, "Studio rail retains Lasso");

        app.ui.tool = Tool::MagicWand;
        ensure_workroom_tool(&mut app);
        assert_eq!(app.ui.tool, Tool::Brush);

        app.ui.tool = Tool::Smudge;
        ensure_workroom_tool(&mut app);
        assert_eq!(app.ui.tool, Tool::Brush, "Smudge must map cleanly back to Brush in Komaphone");

        app.run("tools.setBrush", json!({"preset": "Blender Basic"})).unwrap();
        assert!(app.session.tools.brush.smudge.is_some());
        ensure_workroom_tool(&mut app);
        assert_eq!(app.ui.tool, Tool::Brush);
        assert!(app.session.tools.brush.smudge.is_none(), "Blender preset smudge must be cleared in Komaphone");
        assert_eq!(app.session.tools.current_preset.as_deref(), Some("Hard Round"));

        // Advanced workspace retains Blender presets untouched.
        app.ui.komaphone.enabled = false;
        app.run("tools.setBrush", json!({"preset": "Blender Basic"})).unwrap();
        super::sanitize_komaphone_brush(&mut app);
        assert!(app.session.tools.brush.smudge.is_some(), "Advanced workspace must keep Blender brush untouched");
    }
}

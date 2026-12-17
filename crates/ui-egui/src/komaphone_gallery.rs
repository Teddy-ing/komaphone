//! Gallery view over the engine command seam. Drawing replay and animation are separate clocks.
use crate::komaphone_account::PostSignInTarget;
use crate::komaphone_workspace::{forget_rect, forget_rects};
use crate::{PhotocraftApp, theme::Tokens};
use egui::{Align, Color32, CornerRadius, CursorIcon, Layout, Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, pos2, vec2};
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::party::ProjectId;
use photocraft_engine::party::gallery::{GalleryContent, GalleryManifest};
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::CanvasId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CARD_THUMB: f32 = 160.0;
const CARD_PAD: f32 = 6.0;
const CARD_W: f32 = 172.0;
const CARD_GAP: f32 = 10.0;
const CARD_THUMB_FOOTER_GAP: f32 = 5.0;
const CARD_FOOTER_H: f32 = 46.0;
const CARD_H: f32 = CARD_PAD + CARD_THUMB + CARD_THUMB_FOOTER_GAP + CARD_FOOTER_H + CARD_PAD;
const CARD_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const INSPECTOR_MIN_W: f32 = 340.0;
const INSPECTOR_MAX_W: f32 = 410.0;
const INSPECTOR_RATIO: f32 = 0.34;
const PANE_GAP: f32 = 12.0;
const STORAGE_MODAL_ID: &str = "gallery-storage-modal";
const WORLD_PICKER_POPUP_ID: &str = "gallery-world-picker";
const WORLD_STILL_PICKER_POPUP_ID: &str = "gallery-world-still-picker";

const STORAGE_CONTROL_IDS: [&str; 6] = [
    "gallery.storage.close",
    "gallery.storagePath",
    "gallery.restoreDestination",
    "komaphone.gallery.import",
    "komaphone.gallery.backup",
    "komaphone.gallery.restore",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GallerySection {
    #[default]
    Saved,
    Completed,
    Temp,
    Trash,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletedFilter {
    #[default]
    All,
    Animation,
    Creature,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GalleryUi {
    pub open: bool,
    pub filter: String,
    pub section: GallerySection,
    pub completed_filter: CompletedFilter,
    pub chain: u8,
    pub frame: u8,
    pub replay_step: usize,
    pub replay_mode: bool,
    pub fps: u8,
    pub looping: bool,
    pub replay_speed: f32,
    pub name: String,
    pub export_name: String,
    pub path: String,
    pub restore_destination: String,
    pub storage_open: bool,
    pub gif_preview: bool,
    pub show_notes: bool,
    #[serde(skip)]
    export_name_source_title: Option<String>,
    #[serde(skip)]
    pub playing_animation: bool,
    #[serde(skip)]
    pub playing_replay: bool,
    #[serde(skip)]
    pub confirm_empty_trash: bool,
    #[serde(skip)]
    pub confirm_delete: Option<(ProjectId, bool)>,
    #[serde(skip)]
    last_time: f64,
    #[serde(skip)]
    accumulator: f64,
    #[serde(skip)]
    selected: Option<(ProjectId, bool)>,
    #[serde(skip)]
    requested: Option<(u8, u8, Option<usize>, bool, bool)>,
    #[serde(skip)]
    pending_playback: bool,
}
impl Default for GalleryUi {
    fn default() -> Self {
        Self {
            open: false,
            filter: String::new(),
            section: GallerySection::Saved,
            completed_filter: CompletedFilter::All,
            chain: 0,
            frame: 0,
            replay_step: 0,
            replay_mode: false,
            fps: 6,
            looping: true,
            replay_speed: 1.0,
            name: String::new(),
            export_name: String::new(),
            path: String::new(),
            restore_destination: String::new(),
            storage_open: false,
            gif_preview: false,
            show_notes: false,
            export_name_source_title: None,
            playing_animation: false,
            playing_replay: false,
            confirm_empty_trash: false,
            confirm_delete: None,
            last_time: 0.0,
            accumulator: 0.0,
            selected: None,
            requested: None,
            pending_playback: false,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SectionCounts {
    saved: usize,
    completed: usize,
    temp: usize,
    trash: usize,
}

#[derive(Clone, Copy)]
struct WorldPickerSpec {
    label: &'static str,
    control_id: &'static str,
    popup_salt: &'static str,
    other_popup_salt: &'static str,
    still: bool,
}

#[derive(Clone, Copy)]
struct DetailKind {
    is_game: bool,
    chains: usize,
    frames: u8,
    creature: bool,
    is_animation: bool,
}

fn inspector_width(available_width: f32) -> f32 {
    if !available_width.is_finite() || available_width <= 0.0 {
        return INSPECTOR_MIN_W;
    }
    (available_width * INSPECTOR_RATIO).clamp(INSPECTOR_MIN_W, INSPECTOR_MAX_W)
}

fn grid_columns(available_width: f32) -> usize {
    if !available_width.is_finite() || available_width <= 0.0 {
        return 1;
    }
    let cols = ((available_width + CARD_GAP) / (CARD_W + CARD_GAP)).floor();
    if !cols.is_finite() || cols < 1.0 { 1 } else { cols as usize }
}

/// Which Gallery section an item belongs to, or `None` when it should be hidden from the
/// Gallery list (active-game privacy guard, untouched blank canvas, completed-game round draft,
/// or a Temp copy already matching its Saved version).
pub fn item_section(app: &PhotocraftApp, item: &GalleryItem) -> Option<GallerySection> {
    if !app.session.gallery_item_allowed(item) {
        return None;
    }
    if item.trashed {
        return Some(GallerySection::Trash);
    }
    if item.draft {
        if item.untouched_blank || item.covered_by_game || item.saved_matches_head {
            return None;
        }
        return Some(GallerySection::Temp);
    }
    match item.kind.as_str() {
        "animation" | "creature" => Some(GallerySection::Completed),
        _ => Some(GallerySection::Saved),
    }
}

fn section_counts(app: &PhotocraftApp) -> SectionCounts {
    let mut counts = SectionCounts::default();
    for item in &app.session.gallery.items {
        match item_section(app, item) {
            Some(GallerySection::Saved) => counts.saved = counts.saved.saturating_add(1),
            Some(GallerySection::Completed) => counts.completed = counts.completed.saturating_add(1),
            Some(GallerySection::Temp) => counts.temp = counts.temp.saturating_add(1),
            Some(GallerySection::Trash) => counts.trash = counts.trash.saturating_add(1),
            None => {}
        }
    }
    counts
}

fn trash_origin_label(item: &GalleryItem) -> &'static str {
    if item.draft {
        "From Temp"
    } else if matches!(item.kind.as_str(), "animation" | "creature") {
        "From Completed"
    } else {
        "From Saved"
    }
}

fn item_kind_label(item: &GalleryItem) -> &'static str {
    if item.draft {
        if item.has_unsaved_edits { "Unsaved changes" } else { "Temporary draft" }
    } else {
        match item.kind.as_str() {
            "animation" => {
                if item.complete {
                    "Animation"
                } else {
                    "Animation · incomplete"
                }
            }
            "creature" => {
                if item.complete {
                    "Exquisite Corpse"
                } else {
                    "Exquisite Corpse · incomplete"
                }
            }
            _ => "Saved drawing",
        }
    }
}

fn display_title(raw: &str) -> &str {
    if raw.trim().is_empty() { "Untitled drawing" } else { raw }
}

fn is_valid_room_image(image: &RoomImage) -> bool {
    usize::try_from(image.width)
        .ok()
        .and_then(|w| usize::try_from(image.height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .is_some_and(|expected| image.width > 0 && image.height > 0 && image.rgba.len() == expected)
}

fn run(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
    }
}

fn remember(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}

fn forget_storage_controls(ctx: &egui::Context) {
    forget_rects(ctx, STORAGE_CONTROL_IDS);
}

fn close_world_pickers(ctx: &egui::Context) {
    egui::Popup::close_id(ctx, egui::Id::unique(WORLD_PICKER_POPUP_ID));
    egui::Popup::close_id(ctx, egui::Id::unique(WORLD_STILL_PICKER_POPUP_ID));
    forget_rects(ctx, ["gallery.world.signIn", "gallery.world.openEmpty", "gallery.worldStill.openEmpty"]);
}

#[derive(Clone, Copy)]
enum MatteButtonTone {
    Primary,
    Secondary,
    Danger,
}

fn matte_button_colors(tokens: &Tokens, tone: MatteButtonTone, enabled: bool) -> (Color32, Color32, Color32) {
    if !enabled {
        return (tokens.field, tokens.field_border, tokens.text_dim);
    }
    match tone {
        MatteButtonTone::Primary => (tokens.primary_bg, tokens.accent_border, tokens.primary_text),
        MatteButtonTone::Secondary => (tokens.field, tokens.field_border, tokens.text),
        MatteButtonTone::Danger => (tokens.field, tokens.danger, tokens.danger),
    }
}

fn matte_button<'a>(tokens: &Tokens, label: &'a str, tone: MatteButtonTone, enabled: bool) -> egui::Button<'a> {
    let (fill, border, text_color) = matte_button_colors(tokens, tone, enabled);
    egui::Button::new(RichText::new(label).size(11.5).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .min_size(vec2(0.0, 22.0))
}

fn matte_primary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    matte_button(tokens, label, MatteButtonTone::Primary, true)
}

fn matte_secondary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    matte_button(tokens, label, MatteButtonTone::Secondary, true)
}

fn matte_danger_button<'a>(tokens: &Tokens, label: &'a str, enabled: bool) -> egui::Button<'a> {
    matte_button(tokens, label, MatteButtonTone::Danger, enabled)
}

fn matte_toggle_button<'a>(tokens: &Tokens, label: &'a str, selected: bool) -> egui::Button<'a> {
    if selected { matte_primary_button(tokens, label) } else { matte_secondary_button(tokens, label) }
}

fn cmd_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, label: &str, id: &str, params: Value) -> bool {
    let response = ui.add_enabled(app.session.is_enabled(id), matte_secondary_button(tokens, label));
    remember(ui, id, &response);
    if response.clicked() {
        run(app, id, params);
        true
    } else {
        false
    }
}

fn dropdown_button(ui: &mut egui::Ui, tokens: &Tokens, label: &str, open: bool) -> egui::Response {
    let font = egui::FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let pad_x = 8.0;
    let gap = 6.0;
    let chevron_w = 7.0;
    let width = (pad_x + galley.size().x + gap + chevron_w + pad_x).max(60.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));

    let fill = if response.is_pointer_button_down_on() {
        tokens.pressed
    } else if response.hovered() || open {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if open || response.has_focus() { tokens.accent_border } else { tokens.field_border };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);

    let text_pos = pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5);
    painter.galley(text_pos, galley, tokens.text);

    let c = pos2(rect.right() - pad_x - chevron_w * 0.5, rect.center().y);
    let s = 2.8;
    let stroke = Stroke::new(1.25, tokens.text_dim);
    painter.line_segment([c + vec2(-s, -s * 0.45), c + vec2(0.0, s * 0.55)], stroke);
    painter.line_segment([c + vec2(0.0, s * 0.55), c + vec2(s, -s * 0.45)], stroke);
    response
}

fn inspector_group(ui: &mut egui::Ui, tokens: &Tokens, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            ui.label(RichText::new(title).size(10.5).strong().color(tokens.text_dim));
            add_contents(ui);
        });
}

pub fn open(app: &mut PhotocraftApp) {
    app.ui.gallery.open = true;
    app.ui.komaphone.home_open = false;
    app.ui.rooms.open = false;
    app.ui.rooms.view_reveal = false;
    app.ui.gallery.storage_open = false;
    app.ui.gallery.confirm_empty_trash = false;
    app.ui.gallery.confirm_delete = None;
    if !app.session.gallery.busy() {
        run(app, "komaphone.gallery.list", json!({}));
    }
}

#[derive(Clone)]
struct Texture {
    revision: u64,
    handle: TextureHandle,
}
#[derive(Clone, Default)]
struct TextureKeys(Vec<egui::Id>);

/// Drop private or evicted image handles, including while the gallery is closed.
pub(crate) fn prune_textures(app: &PhotocraftApp, ctx: &egui::Context) {
    let mut allowed = Vec::new();
    if app.ui.gallery.open {
        allowed.extend(app.session.gallery.thumbnails.keys().map(|(id, draft)| egui::Id::unique(("gallery-thumb", id.as_str(), *draft))));
    }
    let keep_preview = app.ui.gallery.open || (crate::komaphone_game_view::has_reveal(app) && app.ui.rooms.reveal_timelapse_active);
    if keep_preview && app.session.gallery.active.is_some() && app.session.gallery.image.is_some() {
        allowed.push(egui::Id::unique("gallery-preview"));
    }
    let mut home_allowed = Vec::new();
    if crate::komaphone_workspace::is_home_active(app) {
        home_allowed.extend(app.session.gallery.thumbnails.keys().map(|(id, draft)| egui::Id::unique(("home-thumb", id.as_str(), *draft))));
    }
    ctx.data_mut(|data| {
        for (cache_name, keep) in [("gallery-texture-keys", &allowed), ("home-gallery-texture-keys", &home_allowed)] {
            let cache = egui::Id::unique(cache_name);
            let mut keys = data.get_temp::<TextureKeys>(cache).unwrap_or_default();
            keys.0.retain(|key| {
                if keep.contains(key) {
                    true
                } else {
                    data.remove::<Texture>(*key);
                    false
                }
            });
            data.insert_temp(cache, keys);
        }
    });
}
fn texture_in_ctx(ctx: &egui::Context, cache_name: &str, key: egui::Id, revision: u64, image: &RoomImage) -> TextureHandle {
    ctx.data_mut(|data| {
        let keys = data.get_temp_mut_or_default::<TextureKeys>(egui::Id::unique(cache_name));
        if !keys.0.contains(&key) {
            keys.0.push(key);
        }
    });
    if let Some(texture) = ctx.data(|data| data.get_temp::<Texture>(key))
        && texture.revision == revision
    {
        return texture.handle;
    }
    let handle = ctx.load_texture(
        format!("gallery-{key:?}"),
        egui::ColorImage::from_rgba_unmultiplied([image.width as usize, image.height as usize], &image.rgba),
        egui::TextureOptions::LINEAR,
    );
    ctx.data_mut(|data| data.insert_temp(key, Texture { revision, handle: handle.clone() }));
    handle
}
fn texture(ui: &egui::Ui, key: egui::Id, revision: u64, image: &RoomImage) -> TextureHandle {
    texture_in_ctx(ui.ctx(), "gallery-texture-keys", key, revision, image)
}
/// Cached thumbnail texture handle for Home Hub's Recent Artwork strip, pruned automatically
/// by [`prune_textures`] whenever Home Hub closes or the engine evicts a private thumbnail.
pub(crate) fn thumbnail_texture(app: &PhotocraftApp, ctx: &egui::Context, id: &ProjectId, draft: bool) -> Option<TextureHandle> {
    let image = app.session.gallery.thumbnails.get(&(*id, draft))?;
    let revision = app.session.gallery.items.iter().find(|item| item.id == *id && item.draft == draft).map_or(0, |item| item.revision);
    Some(texture_in_ctx(ctx, "home-gallery-texture-keys", egui::Id::unique(("home-thumb", id.as_str(), draft)), revision, image))
}
/// Cached preview texture handle for the active gallery entry, shared with inline party reveal
/// timelapse and pruned automatically by [`prune_textures`] once both views close or evict it.
pub(crate) fn preview_texture(app: &PhotocraftApp, ctx: &egui::Context) -> Option<TextureHandle> {
    app.session.gallery.active.as_ref()?;
    let image = app.session.gallery.image.as_ref()?;
    if !is_valid_room_image(image) {
        return None;
    }
    Some(texture_in_ctx(ctx, "gallery-texture-keys", egui::Id::unique("gallery-preview"), app.session.gallery.image_revision, image))
}
/// Find the saved (non-draft, non-trashed) gallery entry matching a revealed party game, if any.
pub(crate) fn find_saved_game(app: &PhotocraftApp, game: photocraft_engine::party::GameId) -> Option<ProjectId> {
    let expected = ProjectId::new(game.as_str()).ok()?;
    if app.session.gallery.items.iter().any(|item| item.id == expected && !item.draft && !item.trashed && app.session.gallery_item_allowed(item)) {
        return Some(expected);
    }
    app.session
        .gallery
        .active
        .as_ref()
        .filter(|active| {
            !app.session.gallery.active_draft
                && active.game() == Some(game)
                && !app.session.gallery.items.iter().any(|item| item.id == active.id && !item.draft && item.trashed)
        })
        .map(|active| active.id)
}

pub fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    if app.session.gallery.opened_document {
        app.session.gallery.opened_document = false;
        app.ui.gallery.open = false;
        app.ui.komaphone.home_open = false;
        app.ui.gallery.storage_open = false;
        app.ui.gallery.confirm_empty_trash = false;
        app.ui.gallery.confirm_delete = None;
        app.ui.rooms.view_reveal = false;
        forget_storage_controls(ui.ctx());
        close_world_pickers(ui.ctx());
        return;
    }

    let counts = section_counts(app);
    let was_storage_open = app.ui.gallery.storage_open;
    let mut thumbnail = None;

    egui::Frame::NONE.inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        top_bar(app, ui, counts, &tokens);
        status_banners(app, ui, &tokens);

        let (line_rect, _) = ui.allocate_exact_size(vec2(ui.available_width().max(1.0), 1.0), Sense::hover());
        ui.painter()
            .line_segment([pos2(line_rect.left(), line_rect.center().y), pos2(line_rect.right(), line_rect.center().y)], Stroke::new(1.0, tokens.separator));
        ui.add_space(2.0);

        let height = ui.available_height().max(120.0);
        let total_w = ui.available_width();
        let inspector_w = inspector_width(total_w).min((total_w - 180.0).max(180.0));
        let left_w = (total_w - inspector_w - PANE_GAP).max(180.0);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.allocate_ui_with_layout(vec2(left_w, height), Layout::top_down(Align::Min), |ui| {
                ui.set_min_width(left_w);
                thumbnail = grid_pane(app, ui, counts, &tokens);
            });
            let (sep_rect, _) = ui.allocate_exact_size(vec2(PANE_GAP, height), Sense::hover());
            ui.painter()
                .line_segment([pos2(sep_rect.center().x, sep_rect.top()), pos2(sep_rect.center().x, sep_rect.bottom())], Stroke::new(1.0, tokens.separator));
            ui.allocate_ui_with_layout(vec2(inspector_w, height), Layout::top_down(Align::Min), |ui| {
                ui.set_min_width(inspector_w);
                ui.set_min_height(height);
                detail_pane(app, ui, height, &tokens);
            });
        });

        tick(app, ui);
        if let Some((entry, draft)) = thumbnail
            && !app.session.gallery.busy()
        {
            run(app, "komaphone.gallery.thumbnail", json!({"entry": entry, "draft": draft}));
        }
    });

    storage_modal(app, ui.ctx(), &tokens, was_storage_open);
}

fn top_bar(app: &mut PhotocraftApp, ui: &mut egui::Ui, counts: SectionCounts, tokens: &Tokens) {
    let total_w = ui.available_width();
    if total_w >= 960.0 {
        let (bar_rect, _) = ui.allocate_exact_size(vec2(total_w, 32.0), Sense::hover());
        let mut left_ui = ui.new_child(egui::UiBuilder::new().max_rect(bar_rect).layout(Layout::left_to_right(Align::Center)));
        left_ui.spacing_mut().item_spacing.x = 8.0;
        left_ui.label(RichText::new("Gallery").strong().size(16.0).color(tokens.text));
        section_tab_strip(app, &mut left_ui, counts, tokens);
        if app.session.gallery.busy() {
            left_ui.spinner();
            left_ui.label(RichText::new("Working…").small().color(tokens.text_dim));
        }
        let left_end = left_ui.cursor().left();

        let right_rect = Rect::from_min_max(pos2((left_end + 8.0).min(bar_rect.right()), bar_rect.top()), bar_rect.max);
        let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
        right_ui.spacing_mut().item_spacing.x = 6.0;
        storage_toggle_button(app, &mut right_ui, tokens);
        let refresh =
            right_ui.add_enabled(app.session.is_enabled("komaphone.gallery.list"), matte_secondary_button(tokens, "Refresh").min_size(vec2(0.0, 26.0)));
        remember(&right_ui, "komaphone.gallery.list", &refresh);
        if refresh.clicked() {
            run(app, "komaphone.gallery.list", json!({}));
        }
        let search_w = right_ui.available_width().clamp(140.0, 220.0);
        right_ui.allocate_ui_with_layout(vec2(search_w, 26.0), Layout::left_to_right(Align::Center), |ui| {
            let filter_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.filter).desired_width(search_w).hint_text("Search titles or authors"));
            remember(ui, "gallery.filter", &filter_resp);
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            ui.label(RichText::new("Gallery").strong().size(16.0).color(tokens.text));
            section_tab_strip(app, ui, counts, tokens);
            let filter_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.filter).desired_width(200.0).hint_text("Search titles or authors"));
            remember(ui, "gallery.filter", &filter_resp);
            let refresh = ui.add_enabled(app.session.is_enabled("komaphone.gallery.list"), matte_secondary_button(tokens, "Refresh").min_size(vec2(0.0, 26.0)));
            remember(ui, "komaphone.gallery.list", &refresh);
            if refresh.clicked() {
                run(app, "komaphone.gallery.list", json!({}));
            }
            storage_toggle_button(app, ui, tokens);
            if app.session.gallery.busy() {
                ui.spinner();
                ui.label(RichText::new("Working…").small().color(tokens.text_dim));
            }
        });
    }
}

fn storage_toggle_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let response = ui.add(matte_toggle_button(tokens, "Import & Backups", app.ui.gallery.storage_open).min_size(vec2(0.0, 26.0)));
    remember(ui, "gallery.storage", &response);
    if response.clicked() {
        app.ui.gallery.storage_open = !app.ui.gallery.storage_open;
    }
}

fn section_tab_strip(app: &mut PhotocraftApp, ui: &mut egui::Ui, counts: SectionCounts, tokens: &Tokens) {
    let tabs = [
        (GallerySection::Saved, "Saved", counts.saved, "gallery.section.saved", "Drawings you explicitly saved to Gallery"),
        (GallerySection::Completed, "Completed", counts.completed, "gallery.section.completed", "Finished Animation and Exquisite Corpse games"),
        (GallerySection::Temp, "Temp", counts.temp, "gallery.section.temp", "Automatic local recovery drafts of unsaved work"),
        (GallerySection::Trash, "Trash", counts.trash, "gallery.section.trash", "Trashed drawings and games you can restore or delete permanently"),
    ];
    let font = egui::FontId::proportional(12.0);
    let pad_x = 9.0;
    let tab_h = 24.0;
    let inner_pad = 2.0;
    let tab_gap = 2.0;
    let labels: Vec<String> = tabs.iter().map(|(_, label, count, _, _)| if *count > 0 { format!("{label} ({count})") } else { (*label).to_owned() }).collect();
    let widths: Vec<f32> =
        labels.iter().map(|text| (ui.painter().layout_no_wrap(text.clone(), font.clone(), tokens.text).size().x + pad_x * 2.0).max(52.0)).collect();
    let total_w: f32 = widths.iter().sum::<f32>() + tab_gap * (tabs.len().saturating_sub(1) as f32) + inner_pad * 2.0;
    let (strip_rect, _) = ui.allocate_exact_size(vec2(total_w, tab_h + inner_pad * 2.0), Sense::hover());
    ui.painter().rect(strip_rect, CornerRadius::same(CARD_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    let mut x = strip_rect.left() + inner_pad;
    let y = strip_rect.top() + inner_pad;
    for (((section, _, _, control_id, tooltip), text), width) in tabs.into_iter().zip(labels).zip(widths) {
        let rect = Rect::from_min_size(pos2(x, y), vec2(width, tab_h));
        x += width + tab_gap;
        let active = app.ui.gallery.section == section;
        let resp =
            ui.interact(rect, egui::Id::unique(("gallery-tab", control_id)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tooltip);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &text));
        remember(ui, control_id, &resp);
        if active {
            ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.primary_bg, Stroke::new(1.0, tokens.accent_border), StrokeKind::Inside);
        } else if resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.pressed);
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let color = if active { tokens.primary_text } else { tokens.text };
        let galley = ui.painter().layout_no_wrap(text, font.clone(), color);
        let text_pos = pos2(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, color);
        if resp.clicked() && !active {
            app.ui.gallery.section = section;
            app.ui.gallery.confirm_empty_trash = false;
            app.ui.gallery.confirm_delete = None;
        }
    }
}

fn status_banners(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    if let Some(error) = &app.session.gallery.error {
        ui.label(RichText::new(error).size(11.5).color(tokens.danger));
    }
    if let Some(notice) = &app.session.gallery.notice {
        ui.label(RichText::new(notice).size(11.5).color(tokens.text_dim));
    }
    if app.session.gallery.downloading {
        let ratio = if app.session.gallery.download_bytes == 0 {
            0.0
        } else {
            (app.session.gallery.downloaded_bytes as f64 / app.session.gallery.download_bytes as f64).clamp(0.0, 1.0) as f32
        };
        let label = if app.session.gallery.waiting { "Waiting for service · not yet saved" } else { "Downloading originals · not yet saved" };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let bar_w = (ui.available_width() - 128.0).max(120.0);
            ui.allocate_ui_with_layout(vec2(bar_w, 22.0), Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::ProgressBar::new(ratio).text(label));
            });
            cmd_button(app, ui, tokens, "Cancel download", "komaphone.gallery.cancelDownload", json!({}));
        });
    }
}

fn section_sub_bar(app: &mut PhotocraftApp, ui: &mut egui::Ui, counts: SectionCounts, tokens: &Tokens) {
    match app.ui.gallery.section {
        GallerySection::Saved => {}
        GallerySection::Completed => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (filter, label, control_id) in [
                    (CompletedFilter::All, "All", "gallery.completed.all"),
                    (CompletedFilter::Animation, "Animations", "gallery.completed.animation"),
                    (CompletedFilter::Creature, "Creatures", "gallery.completed.creature"),
                ] {
                    let selected = app.ui.gallery.completed_filter == filter;
                    let response = ui.add(matte_toggle_button(tokens, label, selected));
                    remember(ui, control_id, &response);
                    if response.clicked() {
                        app.ui.gallery.completed_filter = filter;
                    }
                }
            });
            ui.add_space(4.0);
        }
        GallerySection::Temp => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let enabled = counts.temp > 0 && app.session.is_enabled("komaphone.gallery.clearTemp");
                let response = ui
                    .add_enabled(enabled, matte_secondary_button(tokens, "Clear temp"))
                    .on_hover_text("Moves closed temporary drafts to Trash so you can restore or delete them permanently");
                remember(ui, "komaphone.gallery.clearTemp", &response);
                if response.clicked() {
                    run(app, "komaphone.gallery.clearTemp", json!({}));
                }
                ui.label(RichText::new("Automatic local copies of unsaved drawings. Save to keep, or clear temp.").size(11.0).color(tokens.text_dim));
            });
            ui.add_space(4.0);
        }
        GallerySection::Trash => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if app.ui.gallery.confirm_empty_trash && counts.trash > 0 {
                    let enabled = app.session.is_enabled("komaphone.gallery.emptyTrash");
                    let confirm = ui.add_enabled(enabled, matte_danger_button(tokens, "Confirm empty", enabled));
                    remember(ui, "komaphone.gallery.emptyTrash", &confirm);
                    if confirm.clicked() {
                        app.ui.gallery.confirm_empty_trash = false;
                        run(app, "komaphone.gallery.emptyTrash", json!({}));
                    }
                    let cancel = ui.add(matte_secondary_button(tokens, "Cancel"));
                    remember(ui, "gallery.emptyTrash.cancel", &cancel);
                    if cancel.clicked() {
                        app.ui.gallery.confirm_empty_trash = false;
                    }
                    ui.label(RichText::new("Delete all trashed items permanently?").size(11.0).color(tokens.text));
                } else {
                    app.ui.gallery.confirm_empty_trash = false;
                    let enabled = counts.trash > 0 && app.session.is_enabled("komaphone.gallery.emptyTrash");
                    let response =
                        ui.add_enabled(enabled, matte_secondary_button(tokens, "Empty trash")).on_hover_text("Permanently remove all closed items in Trash");
                    remember(ui, "gallery.emptyTrash", &response);
                    if response.clicked() {
                        app.ui.gallery.confirm_empty_trash = true;
                    }
                    ui.label(RichText::new("Restore items anytime, or delete them permanently to free storage.").size(11.0).color(tokens.text_dim));
                }
            });
            ui.add_space(4.0);
        }
    }
}

fn grid_pane(app: &mut PhotocraftApp, ui: &mut egui::Ui, counts: SectionCounts, tokens: &Tokens) -> Option<(ProjectId, bool)> {
    section_sub_bar(app, ui, counts, tokens);

    let filter = app.ui.gallery.filter.to_lowercase();
    let section = app.ui.gallery.section;
    let completed_filter = app.ui.gallery.completed_filter;
    let items: Vec<GalleryItem> = app
        .session
        .gallery
        .items
        .iter()
        .filter(|item| {
            item_section(app, item) == Some(section)
                && (section != GallerySection::Completed
                    || match completed_filter {
                        CompletedFilter::All => true,
                        CompletedFilter::Animation => item.kind == "animation",
                        CompletedFilter::Creature => item.kind == "creature",
                    })
                && (filter.is_empty() || item.title.to_lowercase().contains(&filter) || item.authors.iter().any(|a| a.to_lowercase().contains(&filter)))
        })
        .cloned()
        .collect();

    let show_room_history = section == GallerySection::Completed && app.session.rooms.status.room.is_some();
    let footer_reserve = if show_room_history { 104.0 } else { 4.0 };
    let mut thumbnail: Option<(ProjectId, bool)> = None;
    let mut clicked: Option<(ProjectId, bool, bool)> = None;

    egui::ScrollArea::vertical().id_salt("gallery-list").auto_shrink([false, false]).max_height((ui.available_height() - footer_reserve).max(80.0)).show(
        ui,
        |ui| {
            if items.is_empty() {
                grid_empty_state(ui, section, !filter.is_empty(), tokens);
                return;
            }
            let cols = grid_columns(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(CARD_GAP, CARD_GAP);
            for row_items in items.chunks(cols) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = CARD_GAP;
                    for item in row_items {
                        let selected =
                            app.session.gallery.active.as_ref().is_some_and(|active| active.id == item.id) && app.session.gallery.active_draft == item.draft;
                        let (rect, is_clicked) = thumbnail_card(app, ui, item, section, selected, tokens);
                        if is_clicked {
                            clicked = Some((item.id, item.draft, selected));
                        }
                        if thumbnail.is_none() && ui.is_rect_visible(rect) && !app.session.gallery.thumbnails.contains_key(&(item.id, item.draft)) {
                            thumbnail = Some((item.id, item.draft));
                        }
                    }
                });
            }
        },
    );

    if let Some((entry, draft, selected)) = clicked
        && !app.session.gallery.busy()
    {
        if !selected {
            app.ui.gallery.playing_animation = false;
            app.ui.gallery.playing_replay = false;
            app.ui.gallery.accumulator = 0.0;
            app.ui.gallery.confirm_delete = None;
            close_world_pickers(ui.ctx());
        }
        run(app, "komaphone.gallery.open", json!({"entry": entry, "draft": draft}));
    }

    if show_room_history {
        room_history_strip(app, ui, tokens);
    }
    thumbnail
}

fn grid_empty_state(ui: &mut egui::Ui, section: GallerySection, filtered: bool, tokens: &Tokens) {
    let empty_text = if filtered {
        "No items match your search in this section."
    } else {
        match section {
            GallerySection::Saved => "No saved drawings yet. Click Save to gallery in Solo Drawing, or save a draft from Temp.",
            GallerySection::Completed => "No completed games yet. Finish a Party Game and click Save to gallery at reveal.",
            GallerySection::Temp => "No temporary drafts. Unsaved Solo Drawing work appears here automatically.",
            GallerySection::Trash => "Trash is empty.",
        }
    };
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(14, 16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.label(RichText::new(empty_text).size(12.0).color(tokens.text_dim));
        });
}

fn thumbnail_card(app: &PhotocraftApp, ui: &mut egui::Ui, item: &GalleryItem, section: GallerySection, selected: bool, tokens: &Tokens) -> (Rect, bool) {
    let (rect, resp) = ui.allocate_exact_size(vec2(CARD_W, CARD_H), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    remember(ui, &format!("gallery.item.{}.{}", item.id.as_str(), if item.draft { "draft" } else { "original" }), &resp);
    if !item.draft {
        remember(ui, &format!("gallery.item.{}", item.id.as_str()), &resp);
    }

    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(CARD_RADIUS), tokens.card);
        painter.rect(rect, CornerRadius::same(CARD_RADIUS), tokens.accent_soft, Stroke::new(1.5, tokens.accent), StrokeKind::Inside);
    } else {
        let fill = if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() {
            tokens.hover
        } else {
            tokens.card
        };
        let border = if resp.hovered() || resp.has_focus() { tokens.accent_border } else { tokens.card_border };
        painter.rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
    }

    let thumb_rect = Rect::from_min_size(rect.min + vec2(CARD_PAD, CARD_PAD), vec2(CARD_THUMB, CARD_THUMB));
    painter.rect(thumb_rect, CornerRadius::same(CHIP_RADIUS), tokens.canvas, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    if let Some(image) = app.session.gallery.thumbnails.get(&(item.id, item.draft))
        && is_valid_room_image(image)
    {
        let handle = texture(ui, egui::Id::unique(("gallery-thumb", item.id.as_str(), item.draft)), item.revision, image);
        let inner = thumb_rect.shrink(1.0);
        let sz = handle.size_vec2();
        let draw_rect = if sz.x > 0.0 && sz.y > 0.0 {
            let scale = (inner.width() / sz.x).min(inner.height() / sz.y);
            Rect::from_center_size(inner.center(), sz * scale)
        } else {
            inner
        };
        ui.painter().image(handle.id(), draw_rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
    } else {
        paint_thumb_placeholder(ui.painter(), thumb_rect, item.kind.as_str(), tokens);
    }

    let updated = crate::komaphone_time::format_compact(&item.updated_at);
    let title = display_title(&item.title);
    let (title_color, meta_color) = if selected { tokens.accent_soft_text_pair(tokens.card) } else { (tokens.text, tokens.text_dim) };
    let footer_rect = Rect::from_min_size(pos2(rect.left() + CARD_PAD, thumb_rect.bottom() + CARD_THUMB_FOOTER_GAP), vec2(CARD_THUMB, CARD_FOOTER_H));
    let mut footer_ui = ui.new_child(egui::UiBuilder::new().max_rect(footer_rect).layout(Layout::top_down(Align::Min)));
    footer_ui.set_clip_rect(footer_rect.intersect(ui.clip_rect()));
    footer_ui.spacing_mut().item_spacing.y = 1.0;
    footer_ui.add(egui::Label::new(RichText::new(title).strong().size(12.0).color(title_color)).selectable(false).truncate());
    let kind_line =
        if section == GallerySection::Trash { format!("{} · {}", item_kind_label(item), trash_origin_label(item)) } else { item_kind_label(item).to_owned() };
    footer_ui.add(egui::Label::new(RichText::new(kind_line).size(10.5).color(meta_color)).selectable(false).truncate());
    footer_ui.add(egui::Label::new(RichText::new(&updated.display).size(10.0).color(meta_color)).selectable(false).truncate());

    let tooltip = card_tooltip(item, section, &updated);
    let resp = resp.on_hover_text(tooltip);
    (rect, resp.clicked())
}

fn card_tooltip(item: &GalleryItem, section: GallerySection, updated: &crate::komaphone_time::FormattedTimestamp) -> String {
    let authors = if item.authors.is_empty() { "You".to_owned() } else { item.authors.join(", ") };
    let mut lines = vec![display_title(&item.title).to_owned()];
    if section == GallerySection::Trash {
        lines.push(format!("{} · {}", item_kind_label(item), trash_origin_label(item)));
    } else {
        lines.push(item_kind_label(item).to_owned());
    }
    lines.push(format!("By {authors}"));
    lines.push(updated.tooltip.as_deref().unwrap_or(&updated.display).to_owned());
    if item.has_unsaved_edits && !item.draft {
        lines.push("Newer unsaved draft in Temp".to_owned());
    }
    lines.join("\n")
}

fn paint_thumb_placeholder(painter: &egui::Painter, rect: Rect, kind: &str, tokens: &Tokens) {
    let sheet = Rect::from_center_size(rect.center(), vec2(52.0, 40.0));
    painter.rect(sheet, CornerRadius::same(CHIP_RADIUS), tokens.card, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let c = sheet.center();
    match kind {
        "animation" => {
            painter.line(
                vec![pos2(c.x - 5.0, c.y - 6.0), pos2(c.x + 7.0, c.y), pos2(c.x - 5.0, c.y + 6.0), pos2(c.x - 5.0, c.y - 6.0)],
                Stroke::new(1.4, tokens.accent),
            );
        }
        "creature" => {
            painter.line_segment([pos2(sheet.left() + 6.0, c.y - 5.0), pos2(sheet.right() - 6.0, c.y - 5.0)], Stroke::new(1.2, tokens.accent));
            painter.line_segment([pos2(sheet.left() + 6.0, c.y + 5.0), pos2(sheet.right() - 6.0, c.y + 5.0)], Stroke::new(1.2, tokens.accent));
        }
        _ => {
            painter.line(
                vec![pos2(sheet.left() + 8.0, c.y + 6.0), pos2(c.x - 2.0, c.y - 5.0), pos2(sheet.right() - 8.0, c.y + 2.0)],
                Stroke::new(1.4, tokens.text_dim),
            );
        }
    }
}

fn room_history_strip(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    ui.add_space(4.0);
    let (line_rect, _) = ui.allocate_exact_size(vec2(ui.available_width().max(1.0), 1.0), Sense::hover());
    ui.painter()
        .line_segment([pos2(line_rect.left(), line_rect.center().y), pos2(line_rect.right(), line_rect.center().y)], Stroke::new(1.0, tokens.separator));
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        cmd_button(app, ui, tokens, "Previous room games", "komaphone.gallery.history", json!({}));
        for game in app.session.gallery.remote.clone() {
            let label = format!(
                "{} · {}",
                match game.mode {
                    photocraft_engine::party::Mode::Animation { .. } => "Animation",
                    _ => "Creature",
                },
                if game.complete { "finished" } else { "incomplete" }
            );
            let response = ui.add_enabled(!app.session.gallery.downloading, matte_secondary_button(tokens, &label));
            remember(ui, &format!("gallery.remote.{}", game.game.as_str()), &response);
            if response.clicked() {
                run(app, "komaphone.gallery.download", json!({"game": game.game}));
            }
        }
        if let Some(after_revision) = app.session.gallery.remote_cursor {
            cmd_button(app, ui, tokens, "More games", "komaphone.gallery.history", json!({"after_revision": after_revision}));
        }
    });
}

fn detail_pane(app: &mut PhotocraftApp, ui: &mut egui::Ui, height: f32, tokens: &Tokens) {
    egui::Frame::NONE
        .fill(tokens.dock)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let inner_h = (height - 12.0).max(80.0);
            ui.set_min_width(ui.available_width().max(1.0));
            ui.set_min_height(inner_h);
            detail(app, ui, inner_h, tokens);
        });
}

fn sync_selected_manifest(app: &mut PhotocraftApp, manifest: &GalleryManifest) {
    if app.ui.gallery.selected != Some((manifest.id, app.session.gallery.active_draft)) {
        app.ui.gallery.selected = Some((manifest.id, app.session.gallery.active_draft));
        app.ui.gallery.chain = 0;
        app.ui.gallery.frame = 0;
        app.ui.gallery.replay_step = 0;
        app.ui.gallery.replay_mode = false;
        app.ui.gallery.playing_animation = false;
        app.ui.gallery.playing_replay = false;
        app.ui.gallery.accumulator = 0.0;
        app.ui.gallery.show_notes = false;
        app.ui.gallery.gif_preview = false;
        app.ui.gallery.pending_playback = false;
        app.ui.gallery.confirm_delete = None;
        app.ui.gallery.fps = manifest.fps;
        app.ui.gallery.looping = manifest.looping;
        app.ui.gallery.name = manifest.title.clone();
        let suggested = photocraft_engine::gallery_exports::sanitize_default_export_name(&manifest.title);
        app.ui.gallery.export_name = suggested.clone();
        app.ui.gallery.export_name_source_title = Some(suggested);
        let is_creature_cover = matches!(
            &manifest.content,
            GalleryContent::Game { room } if room.mode == photocraft_engine::party::Mode::ExquisiteCorpse
        );
        app.ui.gallery.requested = Some((0, 0, None, is_creature_cover, false));
    } else {
        let suggested = photocraft_engine::gallery_exports::sanitize_default_export_name(&manifest.title);
        if app.ui.gallery.export_name_source_title.as_deref() == Some(app.ui.gallery.export_name.as_str()) && app.ui.gallery.export_name != suggested {
            app.ui.gallery.export_name = suggested.clone();
            app.ui.gallery.export_name_source_title = Some(suggested);
        }
    }
}

fn detail(app: &mut PhotocraftApp, ui: &mut egui::Ui, inner_h: f32, tokens: &Tokens) {
    let Some(manifest) = app.session.gallery.active.clone() else {
        close_world_pickers(ui.ctx());
        detail_empty_state(app, ui, inner_h, tokens);
        return;
    };
    sync_selected_manifest(app, &manifest);

    let is_game = matches!(manifest.content, GalleryContent::Game { .. });
    let (chains, frames, creature) = match &manifest.content {
        GalleryContent::Game { room } => {
            (room.members.len(), room.mode.rounds(room.members.len()).unwrap_or(1), room.mode == photocraft_engine::party::Mode::ExquisiteCorpse)
        }
        GalleryContent::Project { .. } => (1, app.session.gallery.frame_count.clamp(1, 36) as u8, false),
    };
    let kind = DetailKind { is_game, chains, frames, creature, is_animation: !creature && frames > 1 };
    if usize::from(app.ui.gallery.chain) >= kind.chains {
        app.ui.gallery.chain = 0;
        app.ui.gallery.frame = 0;
        app.ui.gallery.replay_step = 0;
        app.ui.gallery.playing_animation = false;
        app.ui.gallery.playing_replay = false;
        app.ui.gallery.accumulator = 0.0;
    }

    let item = app.session.gallery.items.iter().find(|entry| entry.id == manifest.id && entry.draft == app.session.gallery.active_draft).cloned();

    egui::ScrollArea::vertical().id_salt("gallery-detail").auto_shrink([false, false]).max_height(inner_h).show(ui, |ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
        ui.spacing_mut().button_padding = vec2(6.0, 2.0);
        detail_header(app, ui, &manifest, tokens);
        preview_frame(app, ui, kind, tokens);
        mode_and_chain_row(app, ui, kind, tokens);
        if app.ui.gallery.replay_mode {
            forget_rects(ui.ctx(), ["gallery.animationPlay", "gallery.fps", "gallery.loop", "gallery.gifPreview"]);
            replay_controls(app, ui, &manifest, kind, tokens);
        } else if kind.is_animation {
            forget_rects(ui.ctx(), ["gallery.replayPlay", "gallery.replaySpeed", "gallery.replayStep"]);
            animation_controls(app, ui, kind.frames, tokens);
        } else {
            forget_rects(
                ui.ctx(),
                [
                    "gallery.animationPlay",
                    "gallery.fps",
                    "gallery.loop",
                    "gallery.gifPreview",
                    "gallery.replayPlay",
                    "gallery.replaySpeed",
                    "gallery.replayStep",
                ],
            );
        }
        primary_actions_group(app, ui, &manifest, item.as_ref(), kind.is_game, tokens);
        creative_reuse_group(app, ui, kind, tokens);
        exports_group(app, ui, &manifest, kind, tokens);
    });
}

fn detail_empty_state(app: &PhotocraftApp, ui: &mut egui::Ui, inner_h: f32, tokens: &Tokens) {
    let hint = match app.ui.gallery.section {
        GallerySection::Saved => "Use Save to gallery in Solo Drawing to keep drawings here.",
        GallerySection::Completed => "Finish a Party Game and click Save to gallery at reveal to store it offline.",
        GallerySection::Temp => "Automatic local copies of unsaved Solo Drawing work appear here.",
        GallerySection::Trash => "Restore trashed items to their original section or delete them permanently.",
    };
    let box_h = inner_h.max(120.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width().max(1.0), box_h), Sense::hover());
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink(16.0)).layout(Layout::top_down(Align::Center)));
    child.add_space(((box_h - 90.0) * 0.42).max(12.0));
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(14, 14))
        .show(&mut child, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.label(RichText::new("Select an artwork to preview, replay, remix, or export.").size(12.5).strong().color(tokens.text));
            ui.add_space(4.0);
            ui.label(RichText::new(hint).size(11.0).color(tokens.text_dim));
        });
}

fn detail_header(app: &mut PhotocraftApp, ui: &mut egui::Ui, manifest: &GalleryManifest, tokens: &Tokens) {
    let title = display_title(&manifest.title);
    ui.add(egui::Label::new(RichText::new(title).size(14.5).strong().color(tokens.text)).truncate()).on_hover_text(title);

    let authors =
        if manifest.authors.is_empty() { "You".to_owned() } else { manifest.authors.iter().map(|a| a.display_name.as_str()).collect::<Vec<_>>().join(" · ") };
    let updated = crate::komaphone_time::format_compact(&manifest.updated_at);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(&authors).size(10.5).color(tokens.text_dim));
        ui.label(RichText::new("·").size(10.5).color(tokens.text_dim));
        let detail_time = ui.label(RichText::new(format!("Updated {}", updated.display)).size(10.5).color(tokens.text_dim));
        if let Some(tooltip) = &updated.tooltip {
            detail_time.on_hover_text(tooltip);
        }
    });

    if let Some(source) = &manifest.provenance {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                RichText::new(format!(
                    "Remixed from revision {} · {}",
                    source.source_revision,
                    source.authors.iter().map(|a| a.display_name.as_str()).collect::<Vec<_>>().join(", ")
                ))
                .size(10.5)
                .color(tokens.text_dim),
            );
            let response = ui.link(RichText::new("Open original history").size(10.5));
            remember(ui, "gallery.source", &response);
            if response.clicked() {
                run(app, "komaphone.gallery.open", json!({"entry": source.source_entry}));
            }
        });
    }

    ui.horizontal(|ui| {
        let input_w = (ui.available_width() - 68.0).max(120.0);
        let name_resp =
            ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.name).desired_width(input_w).hint_text("Artwork title")).accessible_name("Artwork title");
        remember(ui, "gallery.name", &name_resp);
        let rename_resp = ui.add_enabled(!app.session.gallery.busy(), matte_secondary_button(tokens, "Rename"));
        remember(ui, "gallery.rename", &rename_resp);
        if rename_resp.clicked() {
            run(app, "komaphone.gallery.update", json!({"entry": manifest.id, "draft": app.session.gallery.active_draft, "title": app.ui.gallery.name}));
        }
    });
}

fn preview_frame(app: &PhotocraftApp, ui: &mut egui::Ui, kind: DetailKind, tokens: &Tokens) {
    let Some(image) = &app.session.gallery.image else {
        return;
    };
    if !is_valid_room_image(image) {
        return;
    }
    let handle = texture(ui, egui::Id::unique("gallery-preview"), app.session.gallery.image_revision, image);
    let viewport_h = ui.ctx().content_rect().height();
    let preview_max_h = if kind.is_game {
        (viewport_h - 580.0).clamp(120.0, 280.0)
    } else if kind.is_animation {
        (viewport_h - 510.0).clamp(140.0, 300.0)
    } else {
        (viewport_h - 500.0).clamp(140.0, 320.0)
    };
    let frame_w = ui.available_width().max(120.0);
    let inner_w = (frame_w - 8.0).max(80.0);
    let sz = handle.size_vec2();
    let draw_size = if sz.x > 0.0 && sz.y > 0.0 {
        let scale = (inner_w / sz.x).min(preview_max_h / sz.y).min(1.0);
        sz * scale
    } else {
        vec2(inner_w.min(160.0), preview_max_h.min(120.0))
    };
    let box_h = (draw_size.y + 8.0).max(92.0);
    let (box_rect, _) = ui.allocate_exact_size(vec2(frame_w, box_h), Sense::hover());
    ui.painter().rect(box_rect, CornerRadius::same(CARD_RADIUS), tokens.canvas, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let draw_rect = Rect::from_center_size(box_rect.center(), draw_size);
    ui.painter().image(handle.id(), draw_rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
}

fn mode_and_chain_row(app: &mut PhotocraftApp, ui: &mut egui::Ui, kind: DetailKind, tokens: &Tokens) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
        ui.spacing_mut().button_padding = vec2(5.0, 2.0);
        if kind.chains > 1 || kind.is_game {
            for chain in 0..kind.chains {
                let label = format!("{} {}", if kind.creature { "Creature" } else { "Animation" }, chain + 1);
                let active = usize::from(app.ui.gallery.chain) == chain;
                let response = ui.add(matte_toggle_button(tokens, &label, active));
                remember(ui, &format!("gallery.chain.{chain}"), &response);
                if response.clicked() && !active {
                    app.ui.gallery.chain = chain as u8;
                    app.ui.gallery.frame = 0;
                    app.ui.gallery.replay_step = 0;
                    app.ui.gallery.playing_animation = false;
                    app.ui.gallery.playing_replay = false;
                    app.ui.gallery.accumulator = 0.0;
                }
            }
        }
        let finished_label = if kind.creature {
            "Full creature"
        } else if kind.frames > 1 {
            "Finished animation"
        } else {
            "Finished drawing"
        };
        let finished = ui.add(matte_toggle_button(tokens, finished_label, !app.ui.gallery.replay_mode));
        remember(ui, "gallery.finishedMode", &finished);
        let replay = ui.add(matte_toggle_button(tokens, "Drawing replay", app.ui.gallery.replay_mode));
        remember(ui, "gallery.replayMode", &replay);
        if finished.clicked() && app.ui.gallery.replay_mode {
            app.ui.gallery.replay_mode = false;
            reset_playback(app);
        } else if replay.clicked() && !app.ui.gallery.replay_mode {
            app.ui.gallery.replay_mode = true;
            reset_playback(app);
        }
    });
}

fn reset_playback(app: &mut PhotocraftApp) {
    app.ui.gallery.playing_animation = false;
    app.ui.gallery.playing_replay = false;
    app.ui.gallery.replay_step = 0;
    app.ui.gallery.accumulator = 0.0;
}

fn replay_controls(app: &mut PhotocraftApp, ui: &mut egui::Ui, manifest: &GalleryManifest, kind: DetailKind, tokens: &Tokens) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
        if kind.frames > 1 || kind.is_game {
            let frame_label = ui.label(RichText::new(if kind.creature { "Part" } else { "Frame" }).size(11.0).color(tokens.text_dim));
            let response = ui.add(egui::DragValue::new(&mut app.ui.gallery.frame).range(0..=kind.frames.saturating_sub(1))).labelled_by(frame_label.id);
            remember(ui, "gallery.frame", &response);
            if response.changed() {
                app.ui.gallery.replay_step = 0;
                app.ui.gallery.playing_replay = false;
                app.ui.gallery.accumulator = 0.0;
            }
        }
        let missing = selected_missing(manifest, app.ui.gallery.chain, app.ui.gallery.frame);
        let moment_count = app.session.gallery.replay.as_ref().map_or(0, |replay| replay.moments.len());
        let can_play = !missing && moment_count > 1;
        let play_label = if app.ui.gallery.playing_replay { "Pause drawing" } else { "Play drawing" };
        let disabled_tip = if missing {
            "Missing submission — no drawing history"
        } else if app.session.gallery.replay.is_none() {
            "Loading drawing history…"
        } else {
            "Only one captured step — nothing to play back"
        };
        let response = ui.add_enabled(can_play, matte_secondary_button(tokens, play_label)).on_disabled_hover_text(disabled_tip);
        remember(ui, "gallery.replayPlay", &response);
        if response.clicked() {
            if !app.ui.gallery.playing_replay && app.ui.gallery.replay_step.saturating_add(1) >= moment_count {
                app.ui.gallery.replay_step = 0;
            }
            app.ui.gallery.playing_replay = !app.ui.gallery.playing_replay;
            app.ui.gallery.accumulator = 0.0;
            app.ui.gallery.last_time = ui.input(|input| input.time);
            if app.ui.gallery.playing_replay {
                ui.ctx().request_repaint();
            }
        }
        let speed_label = ui.label(RichText::new("Speed").size(11.0).color(tokens.text_dim));
        let response = ui.add(egui::DragValue::new(&mut app.ui.gallery.replay_speed).range(0.25..=8.0).speed(0.25).suffix("×")).labelled_by(speed_label.id);
        remember(ui, "gallery.replaySpeed", &response);
    });
    if let Some(replay) = &app.session.gallery.replay {
        if replay.missing {
            ui.label(RichText::new("Missing submission · no drawing history").size(10.5).color(tokens.text_dim));
        } else if replay.baseline_only {
            ui.label(RichText::new("Current-state baseline · no earlier drawing history").size(10.5).color(tokens.text_dim));
        }
        let count = replay.moments.len();
        app.ui.gallery.replay_step = app.ui.gallery.replay_step.min(count.saturating_sub(1));
        let response = ui.add_enabled(
            !selected_missing(manifest, app.ui.gallery.chain, app.ui.gallery.frame) && count > 1,
            egui::Slider::new(&mut app.ui.gallery.replay_step, 0..=count.saturating_sub(1)).text("Edit"),
        );
        remember(ui, "gallery.replayStep", &response);
        if response.changed() {
            app.ui.gallery.playing_replay = false;
            app.ui.gallery.accumulator = 0.0;
        }
        if let Some(moment) = replay.moments.get(app.ui.gallery.replay_step) {
            ui.label(
                RichText::new(format!("{:.2}s · {} · {}", moment.elapsed_ms as f64 / 1000.0, moment.kind, moment.command)).size(10.0).color(tokens.text_dim),
            );
        }
    }
}

fn animation_controls(app: &mut PhotocraftApp, ui: &mut egui::Ui, frames: u8, tokens: &Tokens) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
        let play_label = if app.ui.gallery.playing_animation { "Pause animation" } else { "Play animation" };
        let response = ui.add_enabled(frames > 1, matte_secondary_button(tokens, play_label));
        remember(ui, "gallery.animationPlay", &response);
        if response.clicked() {
            if !app.ui.gallery.playing_animation && app.ui.gallery.frame.saturating_add(1) >= frames {
                app.ui.gallery.frame = 0;
            }
            app.ui.gallery.playing_animation = !app.ui.gallery.playing_animation;
            app.ui.gallery.accumulator = 0.0;
            app.ui.gallery.last_time = ui.input(|input| input.time);
            if app.ui.gallery.playing_animation {
                ui.ctx().request_repaint();
            }
        }
        let response =
            ui.add(egui::DragValue::new(&mut app.ui.gallery.frame).range(0..=frames.saturating_sub(1)).prefix("Frame ")).accessible_name("Animation frame");
        remember(ui, "gallery.frame", &response);
        if response.changed() {
            app.ui.gallery.playing_animation = false;
            app.ui.gallery.accumulator = 0.0;
        }
        let fps = ui.add(egui::DragValue::new(&mut app.ui.gallery.fps).range(1..=24).suffix(" fps")).accessible_name("Animation frame rate");
        remember(ui, "gallery.fps", &fps);
        let looping = ui.checkbox(&mut app.ui.gallery.looping, RichText::new("Loop").size(11.0));
        remember(ui, "gallery.loop", &looping);
        if fps.changed() || looping.changed() {
            app.ui.gallery.pending_playback = true;
        }
        let response = ui.checkbox(&mut app.ui.gallery.gif_preview, RichText::new("Preview GIF colors").size(11.0));
        remember(ui, "gallery.gifPreview", &response);
    });
}

fn primary_actions_group(app: &mut PhotocraftApp, ui: &mut egui::Ui, manifest: &GalleryManifest, item: Option<&GalleryItem>, is_game: bool, tokens: &Tokens) {
    if !app.session.gallery.active_draft && is_game && item.is_none() {
        return;
    }
    inspector_group(ui, tokens, "Primary", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            if app.session.gallery.active_draft {
                let response = ui.add(matte_primary_button(tokens, "Continue drawing"));
                remember(ui, "gallery.continue", &response);
                if response.clicked() {
                    run(app, "komaphone.project.open", json!({"project": manifest.id}));
                    app.ui.gallery.open = false;
                    app.ui.komaphone.home_open = false;
                    app.ui.rooms.view_reveal = false;
                }
                let save_enabled = app.session.is_enabled("komaphone.gallery.save");
                let response =
                    ui.add_enabled(save_enabled, matte_secondary_button(tokens, "Save to gallery")).on_hover_text("Keep this drawing in Gallery > Saved");
                remember(ui, "gallery.saveToGallery", &response);
                if response.clicked() {
                    run(app, "komaphone.gallery.save", json!({"entry": manifest.id}));
                }
            } else if !is_game {
                let edit_enabled = app.session.is_enabled("komaphone.gallery.openEditable");
                let response = ui
                    .add_enabled(edit_enabled, matte_button(tokens, "Edit in Solo Drawing", MatteButtonTone::Primary, edit_enabled))
                    .on_hover_text("Open this saved drawing in Solo Drawing to continue editing");
                remember(ui, "gallery.editInWorkroom", &response);
                if response.clicked() {
                    run(app, "komaphone.gallery.openEditable", json!({"entry": manifest.id}));
                }
            }
            if let Some(entry) = item {
                trash_action_buttons(app, ui, entry, tokens);
            }
        });
    });
}

fn trash_action_buttons(app: &mut PhotocraftApp, ui: &mut egui::Ui, item: &GalleryItem, tokens: &Tokens) {
    if item.trashed {
        let restore_enabled = !app.session.gallery.busy();
        let response = ui.add_enabled(restore_enabled, matte_button(tokens, "Restore", MatteButtonTone::Primary, restore_enabled));
        remember(ui, "gallery.trash", &response);
        if response.clicked() {
            app.ui.gallery.confirm_delete = None;
            run(app, "komaphone.gallery.update", json!({"entry": item.id, "draft": item.draft, "trashed": false}));
        }
        let blocked_open = item.draft && app.session.active_protected_projects().contains(&item.id);
        if app.ui.gallery.confirm_delete == Some((item.id, item.draft)) && !blocked_open {
            let delete_enabled = app.session.is_enabled("komaphone.gallery.delete");
            let confirm = ui.add_enabled(delete_enabled, matte_danger_button(tokens, "Confirm delete", delete_enabled));
            remember(ui, "komaphone.gallery.delete", &confirm);
            if confirm.clicked() {
                app.ui.gallery.confirm_delete = None;
                run(app, "komaphone.gallery.delete", json!({"entry": item.id, "draft": item.draft}));
            }
            let cancel = ui.add(matte_secondary_button(tokens, "Cancel"));
            remember(ui, "gallery.delete.cancel", &cancel);
            if cancel.clicked() {
                app.ui.gallery.confirm_delete = None;
            }
        } else {
            let delete_enabled = !blocked_open && app.session.is_enabled("komaphone.gallery.delete");
            let tip = if blocked_open {
                "Close this drawing in Solo Drawing before deleting it permanently"
            } else {
                "Permanently delete this item and reclaim its local storage"
            };
            let response = ui.add_enabled(delete_enabled, matte_secondary_button(tokens, "Delete permanently")).on_hover_text(tip).on_disabled_hover_text(tip);
            remember(ui, "gallery.delete", &response);
            if response.clicked() {
                app.ui.gallery.confirm_delete = Some((item.id, item.draft));
            }
        }
    } else {
        let response = ui.add_enabled(!app.session.gallery.busy(), matte_secondary_button(tokens, "Move to trash"));
        remember(ui, "gallery.trash", &response);
        if response.clicked() {
            run(app, "komaphone.gallery.update", json!({"entry": item.id, "draft": item.draft, "trashed": true}));
        }
    }
}

fn creative_reuse_group(app: &mut PhotocraftApp, ui: &mut egui::Ui, kind: DetailKind, tokens: &Tokens) {
    inspector_group(ui, tokens, "Creative reuse", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
            let remix_tip = if kind.creature {
                "Remix full creature into a new drawing"
            } else if kind.frames > 1 {
                "Remix full animation into a new drawing"
            } else {
                "Remix as a new drawing"
            };
            let remix = ui.add_enabled(app.session.is_enabled("komaphone.gallery.remix"), matte_secondary_button(tokens, "Remix")).on_hover_text(remix_tip);
            remember(ui, "komaphone.gallery.remix", &remix);
            if remix.clicked() {
                run(app, "komaphone.gallery.remix", json!({"chain": app.ui.gallery.chain}));
            }
            if kind.frames > 1 || kind.creature {
                let response = ui
                    .add_enabled(!app.session.gallery.busy(), matte_secondary_button(tokens, "Remix still"))
                    .on_hover_text("Remix the selected frame into a new drawing");
                remember(ui, "gallery.remixStill", &response);
                if response.clicked() {
                    run(app, "komaphone.gallery.remix", json!({"chain": app.ui.gallery.chain, "frame": app.ui.gallery.frame}));
                }
            } else {
                forget_rect(ui.ctx(), "gallery.remixStill");
            }
        });

        if kind.is_game {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
                place_in_world_button(
                    app,
                    ui,
                    tokens,
                    WorldPickerSpec {
                        label: "Place in Shared Canvas",
                        control_id: "gallery.world",
                        popup_salt: WORLD_PICKER_POPUP_ID,
                        other_popup_salt: WORLD_STILL_PICKER_POPUP_ID,
                        still: false,
                    },
                );
                if kind.frames > 1 || kind.creature {
                    place_in_world_button(
                        app,
                        ui,
                        tokens,
                        WorldPickerSpec {
                            label: "Place still",
                            control_id: "gallery.worldStill",
                            popup_salt: WORLD_STILL_PICKER_POPUP_ID,
                            other_popup_salt: WORLD_PICKER_POPUP_ID,
                            still: true,
                        },
                    );
                } else {
                    forget_rect(ui.ctx(), "gallery.worldStill");
                    egui::Popup::close_id(ui.ctx(), egui::Id::unique(WORLD_STILL_PICKER_POPUP_ID));
                }
            });
        } else {
            forget_rects(ui.ctx(), ["gallery.world", "gallery.worldStill"]);
            close_world_pickers(ui.ctx());
        }

        ui.label(
            RichText::new("Remix creates an independent copy. Source artwork, credits, and original history stay intact.").size(10.0).color(tokens.text_dim),
        );
    });
}

enum WorldPickerAction {
    SignIn,
    Refresh,
    Choose(Option<CanvasId>),
}

fn place_in_world_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, spec: WorldPickerSpec) {
    let popup_id = egui::Id::unique(spec.popup_salt);
    let was_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let response = dropdown_button(ui, tokens, spec.label, was_open);
    remember(ui, spec.control_id, &response);

    let popup_frame = egui::Frame::popup(ui.style())
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(10));

    let mut action: Option<WorldPickerAction> = None;
    egui::Popup::from_toggle_button_response(&response)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_END)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame)
        .show(|ui| {
            ui.set_min_width(240.0);
            ui.set_max_width(280.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            action = world_picker_body(app, ui, tokens, spec);
        });

    let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    if !is_open && !egui::Popup::is_id_open(ui.ctx(), egui::Id::unique(spec.other_popup_salt)) {
        forget_rect(ui.ctx(), "gallery.world.signIn");
    }
    if action.is_none() && !was_open && is_open && app.session.worlds.connected() && app.session.worlds.items.is_empty() && !app.session.worlds.busy() {
        action = Some(WorldPickerAction::Refresh);
    }

    match action {
        Some(WorldPickerAction::SignIn) => {
            crate::komaphone_account::open_sign_in_gate(app, Some(PostSignInTarget::SharedCanvases), None);
        }
        Some(WorldPickerAction::Choose(target)) => {
            crate::komaphone_world::source_from_gallery_into(app, spec.still, target);
        }
        Some(WorldPickerAction::Refresh) => {
            run(app, "komaphone.world.list", json!({}));
        }
        None => {}
    }
}

fn world_picker_body(app: &PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, spec: WorldPickerSpec) -> Option<WorldPickerAction> {
    if !app.session.worlds.connected() {
        ui.label(RichText::new("Sign in to place artwork in a Shared Canvas.").size(11.5).color(tokens.text_dim));
        let sign_in = ui.add(matte_primary_button(tokens, "Sign in with Google"));
        remember(ui, "gallery.world.signIn", &sign_in);
        if sign_in.clicked() {
            ui.close();
            return Some(WorldPickerAction::SignIn);
        }
        return None;
    }

    let mut refresh_clicked = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Choose target canvas").strong().size(12.0).color(tokens.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let refresh = ui.add_enabled(app.session.is_enabled("komaphone.world.list"), matte_secondary_button(tokens, "Refresh"));
            remember(ui, "komaphone.world.list", &refresh);
            if refresh.clicked() {
                refresh_clicked = true;
            }
        });
    });
    if refresh_clicked {
        return Some(WorldPickerAction::Refresh);
    }

    if app.session.worlds.items.is_empty() {
        if app.session.worlds.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading shared canvases…").size(11.0).color(tokens.text_dim));
            });
        } else {
            ui.label(RichText::new("No shared canvases yet.").size(11.0).color(tokens.text_dim));
        }
        let open_btn = ui.add(matte_primary_button(tokens, "Open Shared Canvases"));
        remember(ui, &format!("{}.openEmpty", spec.control_id), &open_btn);
        if open_btn.clicked() {
            ui.close();
            return Some(WorldPickerAction::Choose(None));
        }
        return None;
    }

    canvas_pick_list(app, ui, tokens, spec).map(|canvas| WorldPickerAction::Choose(Some(canvas)))
}

fn canvas_pick_list(app: &PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, spec: WorldPickerSpec) -> Option<CanvasId> {
    let pick_prefix = if spec.still { "gallery.worldStill.pick" } else { "gallery.world.pick" };
    let canvases: Vec<(CanvasId, String)> = app.session.worlds.items.iter().map(|item| (item.canvas, item.name.clone())).collect();
    let mut selected = None;
    egui::ScrollArea::vertical().id_salt((spec.popup_salt, "scroll")).max_height(200.0).auto_shrink([false, true]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        for (canvas, name) in canvases {
            let title = if name.trim().is_empty() { "Untitled canvas" } else { name.as_str() };
            let btn = ui
                .add(
                    egui::Button::new(RichText::new(title).size(11.5).color(tokens.text))
                        .fill(tokens.field)
                        .stroke(Stroke::new(1.0, tokens.field_border))
                        .corner_radius(CornerRadius::same(CHIP_RADIUS))
                        .min_size(vec2(ui.available_width(), 24.0))
                        .truncate(),
                )
                .on_hover_text(title);
            remember(ui, &format!("{pick_prefix}.{}", canvas.as_str()), &btn);
            if btn.clicked() {
                selected = Some(canvas);
                ui.close();
            }
        }
    });
    selected
}

fn exports_group(app: &mut PhotocraftApp, ui: &mut egui::Ui, manifest: &GalleryManifest, kind: DetailKind, tokens: &Tokens) {
    inspector_group(ui, tokens, "Exports", |ui| {
        let hint = if kind.is_animation {
            "Animation name"
        } else if kind.creature {
            "Creature name"
        } else {
            "Drawing name"
        };
        let response = ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.export_name).desired_width(f32::INFINITY).hint_text(hint));
        remember(ui, "gallery.exportName", &response);
        let location = ui.label(RichText::new("Saves automatically to your Komaphone Exports folder").size(10.0).color(tokens.text_dim));
        if let Some(dir) = app.session.gallery.exports_dir.as_deref() {
            location.on_hover_text(dir);
        }
        let validation = photocraft_engine::gallery_exports::validate_export_basename(&app.ui.gallery.export_name);
        if let Err(reason) = &validation
            && !app.ui.gallery.export_name.trim().is_empty()
        {
            ui.label(RichText::new(reason.to_string()).size(10.5).color(tokens.danger));
        }
        let disabled_tip = if app.session.gallery.busy() {
            "Gallery is working".to_owned()
        } else if let Err(reason) = &validation {
            reason.to_string()
        } else {
            String::new()
        };
        let can_export = !app.session.gallery.busy() && validation.is_ok();
        export_format_buttons(app, ui, kind, can_export, &disabled_tip, tokens);
        last_export_row(app, ui, tokens);
        if kind.is_animation {
            ui.label(RichText::new(photocraft_engine::gallery_media::GIF_NOTICE).size(10.0).color(tokens.text_dim));
        }
        if kind.is_game {
            handoff_notes(app, ui, manifest, tokens);
        }
    });
}

fn export_format_buttons(app: &mut PhotocraftApp, ui: &mut egui::Ui, kind: DetailKind, can_export: bool, disabled_tip: &str, tokens: &Tokens) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
        let mut formats: Vec<(&str, &str, &str)> = Vec::with_capacity(4);
        if kind.is_animation {
            formats.push(("GIF", "gif", "Export animated GIF"));
        }
        formats.push(("PNG", "png", "Export PNG image"));
        if kind.creature || kind.frames > 1 {
            formats.push(("Sequence", "sequence", "Export PNG frame sequence"));
        }
        formats.push(("Archive", "archive", "Export editable archive"));
        for (label, format, tip) in formats {
            let mut response = ui.add_enabled(can_export, matte_secondary_button(tokens, label)).on_hover_text(tip);
            if !can_export && !disabled_tip.is_empty() {
                response = response.on_disabled_hover_text(disabled_tip);
            }
            remember(ui, &format!("gallery.export.{format}"), &response);
            if response.clicked() {
                run(
                    app,
                    "komaphone.gallery.exportManaged",
                    json!({
                        "format": format,
                        "name": app.ui.gallery.export_name,
                        "chain": app.ui.gallery.chain,
                        "frame": if kind.creature { None } else { Some(app.ui.gallery.frame) },
                        "fps": app.ui.gallery.fps,
                        "looping": app.ui.gallery.looping
                    }),
                );
            }
        }
        if app.session.gallery.exporting() {
            let cancel = ui.add(matte_secondary_button(tokens, "Cancel"));
            remember(ui, "gallery.export.cancel", &cancel);
            if cancel.clicked() {
                run(app, "komaphone.gallery.cancelExport", json!({}));
            }
        }
    });
}

fn last_export_row(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let Some(last) = app.session.gallery.last_export.clone() else {
        return;
    };
    let row_w = ui.available_width();
    let button_label = if last.is_directory { "Open folder" } else { "Show in folder" };
    let path_w = (row_w - 102.0).max(80.0);
    let path_text = format!("Saved to {}", last.path);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.allocate_ui_with_layout(vec2(path_w, 22.0), Layout::left_to_right(Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(&path_text).size(10.5).color(tokens.text_dim)).truncate()).on_hover_text(&last.path);
        });
        let reveal = ui.add(matte_secondary_button(tokens, button_label));
        remember(ui, "gallery.export.reveal", &reveal);
        if reveal.clicked() {
            match app.services.reveal_in_folder.as_ref() {
                Some(service) => {
                    if let Err(err) = service(&last.path, last.is_directory) {
                        app.session.gallery.error = Some(err);
                    }
                }
                None => {
                    app.session.gallery.error = Some("Opening folders is unavailable in this environment.".into());
                }
            }
        }
    });
}

fn handoff_notes(app: &mut PhotocraftApp, ui: &mut egui::Ui, manifest: &GalleryManifest, tokens: &Tokens) {
    let response = ui.checkbox(&mut app.ui.gallery.show_notes, RichText::new("Archived handoff notes").size(11.0).color(tokens.text));
    remember(ui, "gallery.notes", &response);
    if response.clicked() && app.ui.gallery.show_notes && manifest.notes.is_empty() {
        run(app, "komaphone.gallery.notes", json!({}));
    }
    if app.ui.gallery.show_notes {
        for (assignment, note) in &manifest.notes {
            if assignment.chain == app.ui.gallery.chain && !note.is_empty() {
                ui.label(RichText::new(format!("Frame {}: {note}", assignment.round + 1)).size(10.5).color(tokens.text_dim));
            }
        }
    }
}

fn storage_modal(app: &mut PhotocraftApp, ctx: &egui::Context, tokens: &Tokens, allow_backdrop_close: bool) {
    if !app.ui.gallery.storage_open {
        forget_storage_controls(ctx);
        return;
    }
    let modal_frame = egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(18))
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: tokens.shadow });
    let max_w = (ctx.content_rect().width() - 48.0).clamp(320.0, 500.0);
    let mut dismiss = false;
    let modal_resp = egui::Modal::new(egui::Id::unique(STORAGE_MODAL_ID)).frame(modal_frame).backdrop_color(tokens.scrim).show(ctx, |ui| {
        ui.set_min_width(max_w.min(400.0));
        ui.set_max_width(max_w);
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.label(RichText::new("Import & Backups").size(16.0).strong().color(tokens.text));

        if app.session.gallery.quota_bytes > 0 {
            quota_card(app, ui, tokens);
        }
        storage(app, ui, tokens);

        ui.separator();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let close_btn = ui.add(matte_secondary_button(tokens, "Close").min_size(vec2(64.0, 26.0)));
            remember(ui, "gallery.storage.close", &close_btn);
            if close_btn.clicked() {
                dismiss = true;
            }
        });
    });

    let should_close = allow_backdrop_close && modal_resp.should_close();
    if dismiss || should_close || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        app.ui.gallery.storage_open = false;
    }
}

fn quota_card(app: &PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let used_mib = app.session.gallery.usage_bytes as f64 / 1_048_576.0;
    let quota_mib = app.session.gallery.quota_bytes as f64 / 1_048_576.0;
    let ratio = (used_mib / quota_mib).clamp(0.0, 1.0) as f32;
    egui::Frame::NONE
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new("Local storage").size(12.0).strong().color(tokens.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("{used_mib:.1} MiB / {quota_mib:.0} MiB")).size(11.5).color(tokens.text_dim));
                });
            });
            let (track, _) = ui.allocate_exact_size(vec2(ui.available_width().max(1.0), 6.0), Sense::hover());
            ui.painter().rect(track, CornerRadius::same(2), tokens.canvas, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
            let fill_w = (track.width() * ratio).clamp(0.0, track.width());
            if fill_w > 0.5 {
                let fill_rect = Rect::from_min_size(track.min, vec2(fill_w, track.height()));
                ui.painter().rect_filled(fill_rect, CornerRadius::same(2), tokens.accent);
            }
        });
}

fn storage(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let path_label = ui.label(RichText::new("Archive file or new backup folder").size(12.0).color(tokens.text));
    let response = ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.path).desired_width(f32::INFINITY)).labelled_by(path_label.id);
    remember(ui, "gallery.storagePath", &response);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        cmd_button(app, ui, tokens, "Import editable archive", "komaphone.gallery.import", json!({"path": app.ui.gallery.path}));
        cmd_button(app, ui, tokens, "Back up all local originals", "komaphone.gallery.backup", json!({"path": app.ui.gallery.path}));
    });
    ui.separator();
    let dest_label = ui.label(RichText::new("Restore into a new data folder").size(12.0).color(tokens.text));
    let response = ui.add(egui::TextEdit::singleline(&mut app.ui.gallery.restore_destination).desired_width(f32::INFINITY)).labelled_by(dest_label.id);
    remember(ui, "gallery.restoreDestination", &response);
    cmd_button(
        app,
        ui,
        tokens,
        "Restore backup to new folder",
        "komaphone.gallery.restore",
        json!({"path": app.ui.gallery.path, "destination": app.ui.gallery.restore_destination}),
    );
    ui.label(
        RichText::new("Includes every local draft, retained replay, gallery original and trash entry. Room credentials are excluded; reconnect privately after restoration.")
            .size(10.5)
            .color(tokens.text_dim),
    );
}

fn tick(app: &mut PhotocraftApp, ui: &egui::Ui) {
    let now = ui.input(|input| input.time);
    let elapsed = now - app.ui.gallery.last_time;
    let delta = if elapsed.is_finite() { elapsed.clamp(0.0, 1.0) } else { 0.0 };
    app.ui.gallery.last_time = now;
    let Some(manifest) = &app.session.gallery.active else {
        return;
    };
    if app.ui.gallery.pending_playback && !app.session.gallery.busy() {
        run(app, "komaphone.gallery.playback", json!({"fps": app.ui.gallery.fps, "looping": app.ui.gallery.looping}));
        app.ui.gallery.pending_playback = false;
        app.ui.gallery.requested = None;
        return;
    }
    let (frames, creature, project) = match &manifest.content {
        GalleryContent::Game { room } => {
            (usize::from(room.mode.rounds(room.members.len()).unwrap_or(1)), room.mode == photocraft_engine::party::Mode::ExquisiteCorpse, false)
        }
        GalleryContent::Project { .. } => (app.session.gallery.frame_count.max(1), false, true),
    };
    // Rendering is asynchronous. Advance the clocks during worker time and keep the
    // fractional remainder so decode latency never permanently slows playback.
    if app.ui.gallery.playing_animation {
        app.ui.gallery.accumulator += delta * f64::from(app.ui.gallery.fps.clamp(1, 24));
        let steps = app.ui.gallery.accumulator.floor() as u64;
        app.ui.gallery.accumulator -= steps as f64;
        let next = u64::from(app.ui.gallery.frame).saturating_add(steps);
        if app.ui.gallery.looping {
            app.ui.gallery.frame = (next % frames.max(1) as u64) as u8;
        } else {
            app.ui.gallery.frame = next.min(frames.saturating_sub(1) as u64) as u8;
            if next >= frames.saturating_sub(1) as u64 {
                app.ui.gallery.playing_animation = false;
            }
        }
    }
    if app.ui.gallery.playing_replay
        && let Some(replay) = &app.session.gallery.replay
    {
        app.ui.gallery.accumulator += delta * f64::from(app.ui.gallery.replay_speed.clamp(0.25, 8.0)) * 1000.0;
        let current = replay.moments.get(app.ui.gallery.replay_step).map_or(0, |step| step.elapsed_ms);
        let target = current as f64 + app.ui.gallery.accumulator;
        let index = replay.moments.partition_point(|step| step.elapsed_ms as f64 <= target).saturating_sub(1);
        app.ui.gallery.replay_step = index;
        app.ui.gallery.accumulator = target - replay.moments.get(index).map_or(0, |step| step.elapsed_ms) as f64;
        if index.saturating_add(1) >= replay.moments.len() {
            app.ui.gallery.playing_replay = false;
        }
    }
    let step = (app.ui.gallery.replay_mode && !selected_missing(manifest, app.ui.gallery.chain, app.ui.gallery.frame)).then_some(app.ui.gallery.replay_step);
    let frame = if project && step.is_some() { 0 } else { app.ui.gallery.frame };
    let key = (
        app.ui.gallery.chain,
        frame,
        step,
        creature && !app.ui.gallery.replay_mode,
        app.ui.gallery.gif_preview && !app.ui.gallery.replay_mode && !creature && frames > 1,
    );
    if !app.session.gallery.busy() && app.ui.gallery.requested != Some(key) {
        if key.4 {
            run(app, "komaphone.gallery.previewGif", json!({"chain": key.0, "frame": key.1, "fps": app.ui.gallery.fps, "looping": app.ui.gallery.looping}));
        } else {
            run(app, "komaphone.gallery.render", json!({"chain": key.0, "frame": key.1, "step": key.2, "creature": key.3}));
        }
        app.ui.gallery.requested = Some(key);
    }
    if app.ui.gallery.playing_animation || app.ui.gallery.playing_replay {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
}

fn selected_missing(manifest: &GalleryManifest, chain: u8, frame: u8) -> bool {
    matches!(&manifest.content, GalleryContent::Game { room } if room.reveal.iter().any(|entry| matches!(entry, photocraft_engine::party::room::RevealedEntry::Missing { assignment, .. } if assignment.id.chain == chain && assignment.id.round == frame)))
}

#[cfg(test)]
#[path = "komaphone_gallery_tests.rs"]
mod tests;

#[cfg(test)]
mod grid_tests {
    use super::{CARD_GAP, CARD_H, CARD_THUMB, CARD_W, GallerySection, PANE_GAP, grid_columns, inspector_width, show};
    use crate::{PhotocraftApp, Services, komaphone_workspace};
    use egui::{Event, Key, Modifiers, Pos2, Rect, Vec2, vec2};
    use photocraft_engine::Session;
    use photocraft_engine::gallery::GalleryItem;
    use photocraft_engine::party::ProjectId;
    use photocraft_engine::rooms::media::RoomImage;
    use std::sync::Arc;

    fn saved_item(seed: u64) -> GalleryItem {
        let id = ProjectId::new(&format!("{seed:032x}")).unwrap();
        GalleryItem {
            id,
            title: format!("Artwork {seed}"),
            kind: "project".into(),
            authors: vec!["You".into()],
            updated_at: "2026-12-15T12:00:00Z".into(),
            favorite: false,
            trashed: false,
            complete: true,
            draft: false,
            revision: 1,
            state: "Saved drawing".into(),
            source_projects: vec![id],
            saved_matches_head: false,
            has_saved_copy: false,
            has_unsaved_edits: false,
            untouched_blank: false,
            covered_by_game: false,
        }
    }

    fn run_frame(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, time: f64, events: Vec<Event>) {
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, ..Default::default() }, |ui| {
            egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| show(app, ui));
        })
        .textures_delta
        .clear();
    }

    #[test]
    fn grid_columns_scale_across_viewports() {
        let left_1280 = 1256.0 - inspector_width(1256.0) - PANE_GAP;
        let left_1600 = 1576.0 - inspector_width(1576.0) - PANE_GAP;
        assert_eq!(inspector_width(1256.0), 410.0);
        assert_eq!(inspector_width(900.0), 340.0);
        assert!(grid_columns(left_1280) >= 3, "expected >= 3 cols at 1280x720, got {}", grid_columns(left_1280));
        assert!(grid_columns(left_1600) >= 4, "expected >= 4 cols at 1600x900, got {}", grid_columns(left_1600));
        assert_eq!(grid_columns(120.0), 1);
        assert_eq!(grid_columns(0.0), 1);
        assert_eq!(grid_columns(-40.0), 1);
        assert_eq!(grid_columns(f32::NAN), 1);
    }

    #[test]
    fn thumbnail_cards_are_160_and_never_overlap() {
        assert_eq!(CARD_THUMB, 160.0);
        assert!(CARD_W >= CARD_THUMB);
        for (size, min_first_row) in [(vec2(1280.0, 720.0), 3usize), (vec2(1600.0, 900.0), 4usize)] {
            let mut app = PhotocraftApp::new(Session::new(), Services::default());
            app.ui.komaphone.enabled = true;
            app.ui.gallery.open = true;
            app.ui.gallery.section = GallerySection::Saved;
            app.session.gallery.items = (1..=10).map(saved_item).collect();
            let thumb = Arc::new(RoomImage { width: 4, height: 4, rgba: vec![200; 64] });
            for entry in &app.session.gallery.items {
                app.session.gallery.thumbnails.insert((entry.id, entry.draft), thumb.clone());
            }
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, app.ui.theme);
            run_frame(&mut app, &ctx, size, 0.0, Vec::new());
            run_frame(&mut app, &ctx, size, 0.1, Vec::new());

            let rects: Vec<Rect> = app
                .session
                .gallery
                .items
                .iter()
                .filter_map(|entry| komaphone_workspace::control_rect(&ctx, &format!("gallery.item.{}.original", entry.id.as_str())))
                .collect();
            assert!(rects.len() >= min_first_row * 2, "{size:?}: expected at least 2 rows visible, got {}", rects.len());
            let first_top = rects[0].top();
            let first_row: Vec<Rect> = rects.iter().copied().filter(|r| (r.top() - first_top).abs() <= 0.5).collect();
            assert!(first_row.len() >= min_first_row, "{size:?}: first row has {} cards", first_row.len());
            for r in &first_row {
                assert!(r.width() >= CARD_W - 0.5, "{size:?}: card width {r:?}");
                assert!(r.height() >= CARD_H - 0.5, "{size:?}: card height {r:?}");
            }
            for (i, a) in rects.iter().enumerate() {
                for b in &rects[i + 1..] {
                    let separated = a.right() <= b.left() + 0.5 || b.right() <= a.left() + 0.5 || a.bottom() <= b.top() + 0.5 || b.bottom() <= a.top() + 0.5;
                    assert!(separated, "{size:?}: overlapping cards {a:?} and {b:?}");
                }
            }
            if let Some(second_row) = rects.iter().find(|r| r.top() > first_top + 1.0) {
                assert!(second_row.top() >= rects[0].bottom() + CARD_GAP - 0.5, "{size:?}: row gap too small");
            }
        }
    }

    #[test]
    fn storage_modal_opens_and_dismisses_on_escape() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.gallery.open = true;
        app.ui.gallery.storage_open = true;
        app.session.gallery.usage_bytes = 5 * 1_048_576;
        app.session.gallery.quota_bytes = 100 * 1_048_576;
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        run_frame(&mut app, &ctx, vec2(1280.0, 720.0), 0.0, Vec::new());
        run_frame(&mut app, &ctx, vec2(1280.0, 720.0), 0.1, Vec::new());
        assert!(komaphone_workspace::control_rect(&ctx, "gallery.storage.close").is_some());
        assert!(komaphone_workspace::control_rect(&ctx, "gallery.storagePath").is_some());

        run_frame(
            &mut app,
            &ctx,
            vec2(1280.0, 720.0),
            0.2,
            vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }],
        );
        assert!(!app.ui.gallery.storage_open);
    }

    #[test]
    fn disabled_primary_and_danger_buttons_use_recessed_tokens() {
        use super::{MatteButtonTone, matte_button, matte_button_colors};
        use crate::theme::{ThemeKind, Tokens};

        fn has_rect_fill(shape: &egui::Shape, target: egui::Color32) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.fill == target,
                egui::Shape::Vec(shapes) => shapes.iter().any(|child| has_rect_fill(child, target)),
                _ => false,
            }
        }

        for kind in ThemeKind::ALL {
            let tokens = Tokens::for_kind(kind);
            assert_eq!(
                matte_button_colors(&tokens, MatteButtonTone::Primary, false),
                (tokens.field, tokens.field_border, tokens.text_dim),
                "{kind:?}: disabled primary button should use recessed field tokens"
            );
            assert_eq!(
                matte_button_colors(&tokens, MatteButtonTone::Danger, false),
                (tokens.field, tokens.field_border, tokens.text_dim),
                "{kind:?}: disabled danger button should use recessed field tokens"
            );
            assert_ne!(tokens.field, tokens.primary_bg, "{kind:?}: recessed fill must differ from primary_bg");
            assert_eq!(
                matte_button_colors(&tokens, MatteButtonTone::Primary, true),
                (tokens.primary_bg, tokens.accent_border, tokens.primary_text),
                "{kind:?}: enabled primary button should keep primary tokens"
            );

            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            let mut resp_enabled = true;
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 120.0))), ..Default::default() }, |ui| {
                let resp = ui.add_enabled(false, matte_button(&tokens, "Edit in Solo Drawing", MatteButtonTone::Primary, false));
                resp_enabled = resp.enabled();
            });
            out.textures_delta.clear();
            assert!(!resp_enabled, "{kind:?}: disabled button must remain non-interactive");
            assert!(
                !out.shapes.iter().any(|clipped| has_rect_fill(&clipped.shape, tokens.primary_bg)),
                "{kind:?}: disabled primary button must not paint tokens.primary_bg"
            );
        }
    }
}

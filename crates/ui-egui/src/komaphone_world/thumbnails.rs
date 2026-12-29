use super::{PhotocraftApp, Tokens, remember, scene};
use photocraft_engine::{world_thumbnails::Thumbnail, worlds::Account};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

#[derive(Clone)]
struct Texture {
    image: Arc<Thumbnail>,
    handle: egui::TextureHandle,
}
#[derive(Clone, Default)]
struct Cache {
    account: Option<Account>,
    images: BTreeMap<scene::CanvasId, Texture>,
    recent: VecDeque<scene::CanvasId>,
}
fn cache_id() -> egui::Id {
    egui::Id::unique("shared-canvas-thumbnail-textures")
}

pub(super) fn prune(app: &PhotocraftApp, ctx: &egui::Context) {
    let active_account = app.session.worlds.active_account().cloned();
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<Cache>(cache_id());
        if !app.ui.world.open || cache.account != active_account {
            *cache = Cache { account: active_account, ..Default::default() };
        } else {
            cache.images.retain(|canvas, _| app.session.worlds.thumbnails.contains(*canvas));
            cache.recent.retain(|canvas| cache.images.contains_key(canvas));
        }
    });
}

fn resolve_texture(app: &mut PhotocraftApp, ctx: &egui::Context, canvas: scene::CanvasId) -> Option<egui::TextureHandle> {
    let image = app.session.world_thumbnail(canvas).ok().flatten()?;
    if image.width != 160 || image.height != 100 || image.rgba.len() != 64_000 {
        return None;
    }
    let cached = ctx.data(|data| data.get_temp::<Cache>(cache_id()).and_then(|cache| cache.images.get(&canvas).cloned()));
    let handle = match cached {
        Some(cached) if Arc::ptr_eq(&cached.image, &image) => cached.handle,
        _ => ctx.load_texture(
            format!("shared-canvas-preview-{}", canvas.as_str()),
            egui::ColorImage::from_rgba_unmultiplied([160, 100], &image.rgba),
            egui::TextureOptions::LINEAR,
        ),
    };
    ctx.data_mut(|data| {
        let cache = data.get_temp_mut_or_default::<Cache>(cache_id());
        cache.images.insert(canvas, Texture { image, handle: handle.clone() });
        cache.recent.retain(|id| *id != canvas);
        cache.recent.push_back(canvas);
        while cache.recent.len() > 32 {
            if let Some(old) = cache.recent.pop_front() {
                cache.images.remove(&old);
            }
        }
    });
    Some(handle)
}

pub(super) fn show_sized(app: &mut PhotocraftApp, ui: &mut egui::Ui, canvas: scene::CanvasId, size: egui::Vec2) {
    let size = egui::vec2(if size.x.is_finite() { size.x.clamp(1.0, 160.0) } else { 64.0 }, if size.y.is_finite() { size.y.clamp(1.0, 100.0) } else { 40.0 });
    let response = if let Some(handle) = resolve_texture(app, ui.ctx(), canvas) {
        ui.add(egui::Image::new(&handle).fit_to_exact_size(size))
    } else {
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        let tokens = Tokens::get(ui.ctx());
        let text = if app.session.worlds.thumbnails.error(canvas).is_some() { "Unavailable" } else { "Loading…" };
        let font_size = if size.y >= 70.0 { 11.5 } else { 10.0 };
        ui.painter().rect_filled(rect, tokens.radius_sm, tokens.card);
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(font_size), tokens.text_dim);
        response
    };
    remember(ui, &format!("world.thumbnail.{}", canvas.as_str()), &response);
}

/// Paints a compact thumbnail tile inside a Folder card's 2×2 preview mosaic without registering
/// a `world.thumbnail.<canvas>` hit-rect. Uses center-cover UV cropping to preserve the 16:10
/// thumbnail aspect ratio without distortion at any modal width.
pub(super) fn paint_mini(app: &mut PhotocraftApp, ui: &egui::Ui, canvas: scene::CanvasId, rect: egui::Rect, tokens: &Tokens) {
    let radius = egui::CornerRadius::same(2);
    ui.painter().rect_filled(rect, radius, tokens.card);
    if let Some(handle) = resolve_texture(app, ui.ctx(), canvas) {
        let inner = rect.shrink(0.5);
        let uv = if inner.width() > 0.0 && inner.height() > 0.0 {
            let dst_aspect = inner.width() / inner.height();
            let src_aspect = 160.0_f32 / 100.0_f32;
            if dst_aspect > src_aspect {
                let v_span = (src_aspect / dst_aspect).clamp(0.1, 1.0);
                let v_pad = (1.0 - v_span) * 0.5;
                egui::Rect::from_min_max(egui::pos2(0.0, v_pad), egui::pos2(1.0, 1.0 - v_pad))
            } else {
                let u_span = (dst_aspect / src_aspect).clamp(0.1, 1.0);
                let u_pad = (1.0 - u_span) * 0.5;
                egui::Rect::from_min_max(egui::pos2(u_pad, 0.0), egui::pos2(1.0 - u_pad, 1.0))
            }
        } else {
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
        };
        ui.painter().image(handle.id(), inner, uv, egui::Color32::WHITE);
    } else {
        crate::icons::paint(ui, rect, "layers", (rect.height() * 0.42).clamp(10.0, 14.0), tokens.text_dim.gamma_multiply(0.55));
    }
    ui.painter().rect_stroke(rect, radius, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_textures_are_removed_on_account_change_and_missing_grant() {
        let ctx = egui::Context::default();
        let canvas = scene::CanvasId::new("11111111111111111111111111111111").unwrap();
        let account = Account {
            endpoint: "https://example.invalid".into(),
            profile: scene::OwnerId::new("22222222222222222222222222222222").unwrap(),
            device: scene::shared::DeviceId::new("33333333333333333333333333333333").unwrap(),
        };
        let image = Arc::new(Thumbnail { width: 160, height: 100, rgba: vec![255; 64_000], revision: 1 });
        let handle = ctx.load_texture("private-synthetic-preview", egui::ColorImage::from_rgba_unmultiplied([160, 100], &image.rgba), Default::default());
        let cached = Cache { account: Some(account.clone()), images: BTreeMap::from([(canvas, Texture { image, handle })]), recent: VecDeque::from([canvas]) };
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.world.open = true;
        for same_account in [false, true] {
            ctx.data_mut(|data| data.insert_temp(cache_id(), cached.clone()));
            app.session.worlds.account = Some(account.clone());
            if !same_account {
                app.session.worlds.account.as_mut().unwrap().profile = scene::OwnerId::new("44444444444444444444444444444444").unwrap();
            }
            prune(&app, &ctx);
            let remaining = ctx.data(|data| data.get_temp::<Cache>(cache_id())).unwrap();
            assert!(remaining.images.is_empty() && remaining.recent.is_empty());
        }
    }
}

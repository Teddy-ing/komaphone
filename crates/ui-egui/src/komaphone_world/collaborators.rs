//! Collaborator cursor overlays, off-screen directional edge indicators (`EW-26`),
//! brief `"away"` grace-period pills (`SK-D11` `#14A`), and active/idle peer layer dots (`S-03b`).
//!
//! Kept isolated from `render.rs` so collaborator overlay styling and state never bloat or
//! conflict with the tile/stroke renderer.
use super::{Camera, CanvasId, PhotocraftApp, Rect, Tokens, Viewport, hud, panels, reviewing, scene};
use crate::theme::{contrast_ratio, mix_color};
use egui::{Color32, FontId, Vec2, vec2};
#[cfg(any(not(target_arch = "wasm32"), test))]
use egui::{Pos2, pos2};
#[cfg(not(target_arch = "wasm32"))]
use egui::{Shape, Stroke, StrokeKind};
use photocraft_engine::scene::{OwnerId, shared::DeviceId};

/// Active dwell debounce (seconds) before a peer whose cursor briefly became `None`
/// (e.g. moving to the dock/tools) transitions from active to dimmed `"· away"` (`S-03a`).
pub(super) const PEER_AWAY_ENTER_SECS: f64 = 2.0;
/// Grace period (seconds) a dimmed `"away"` pill stays visible after entering `"· away"`
/// before hiding (`SK-D11` `#14A`).
pub(super) const PEER_AWAY_GRACE_SECS: f64 = 4.0;
const MAX_PEER_TRACK_ENTRIES: usize = 32;
/// Inset (logical pt) used to treat a cursor touching the viewport edge as off-screen so
/// the directional pill takes over cleanly before the cursor clips against chrome (`EW-26`).
pub(super) const NEAR_EDGE_INSET: f32 = 8.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PeerAwayTrack {
    pub device: DeviceId,
    pub canvas: CanvasId,
    pub last_cursor: Option<scene::Point>,
    pub away_since: Option<f64>,
}

#[derive(Clone, Debug)]
pub(super) struct OffscreenPeerIndicator {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) device: DeviceId,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) name: String,
    pub(super) camera: Camera,
    pub(super) pill_rect: Rect,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) dir: Vec2,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) away: bool,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) color: Color32,
}

/// Inner rectangle inside which a peer cursor is considered comfortably on-screen.
pub(super) fn inner_onscreen_rect(rect: Rect) -> Rect {
    let ix = if rect.width() > NEAR_EDGE_INSET * 3.0 { NEAR_EDGE_INSET } else { 0.0 };
    let iy = if rect.height() > NEAR_EDGE_INSET * 3.0 { NEAR_EDGE_INSET } else { 0.0 };
    rect.shrink2(vec2(ix, iy))
}

/// Normalize a screen-space offset in `f64::hypot` so extreme deep-zoom coordinates never
/// overflow `f32` or collapse to `NaN` (`EW-26`).
pub(super) fn normalize_delta_f64(dx: f64, dy: f64) -> Option<Vec2> {
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }
    let len = dx.hypot(dy);
    if !len.is_finite() || len < 1.0 {
        return None;
    }
    let ux = dx / len;
    let uy = dy / len;
    (ux.is_finite() && uy.is_finite()).then_some(vec2(ux as f32, uy as f32))
}

/// Whether the directional dart sits on the leading (left) edge of an off-screen pill (`EW-26`).
#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn pill_arrow_on_left(dir: Vec2) -> bool {
    dir.x < 0.0
}

/// Two convex triangles forming a crisp concave dart/chevron pointing along unit vector `dir`.
#[cfg(any(not(target_arch = "wasm32"), test))]
pub(super) fn dart_triangles(center: Pos2, dir: Vec2) -> ([Pos2; 3], [Pos2; 3]) {
    let perp = vec2(-dir.y, dir.x);
    let tip = center + dir * 5.5;
    let notch = center - dir * 1.5;
    let left = center - dir * 4.5 + perp * 4.5;
    let right = center - dir * 4.5 - perp * 4.5;
    ([tip, left, notch], [tip, notch, right])
}

/// Update bounded per-peer away tracking from live `worlds.peers` presence (`#14A`).
pub(super) fn sync_peer_away(app: &mut PhotocraftApp, active_canvas: Option<CanvasId>, now: f64) {
    if app.session.worlds.is_local() {
        app.ui.world.peer_away.clear();
        return;
    }
    let Some(canvas) = active_canvas else {
        app.ui.world.peer_away.clear();
        return;
    };
    let my_device = app.session.worlds.active_account().map(|a| a.device);
    let live_peers = &app.session.worlds.peers;
    app.ui.world.peer_away.retain(|entry| {
        entry.canvas == canvas && my_device != Some(entry.device) && live_peers.iter().any(|p| p.device == entry.device && p.camera.canvas == canvas)
    });
    for peer in live_peers {
        if peer.camera.canvas != canvas || my_device == Some(peer.device) {
            continue;
        }
        if let Some(entry) = app.ui.world.peer_away.iter_mut().find(|e| e.device == peer.device) {
            if peer.cursor.is_some() {
                entry.last_cursor = peer.cursor;
                entry.away_since = None;
            } else if entry.away_since.is_none() {
                entry.away_since = Some(now);
            }
        } else if app.ui.world.peer_away.len() < MAX_PEER_TRACK_ENTRIES {
            app.ui.world.peer_away.push(PeerAwayTrack {
                device: peer.device,
                canvas,
                last_cursor: peer.cursor,
                away_since: peer.cursor.is_none().then_some(now),
            });
        }
    }
}

fn short_peer_name(full_name: &str) -> String {
    if full_name.chars().count() > 14 {
        let prefix: String = full_name.chars().take(13).collect();
        format!("{prefix}…")
    } else {
        full_name.to_owned()
    }
}

/// Ensure a peer-activity dot maintains >= 3.0 UI contrast against its row background while
/// preserving its avatar hue and saturation. On dark backgrounds `raw` is first scaled toward full
/// HSV value (exact hue & saturation) before tinting toward `WHITE`; on light backgrounds it is
/// darkened toward `BLACK`. Only falls back to `fallback` if no non-endpoint step reaches `3.0`.
pub(super) fn peer_dot_color(raw: Color32, bg: Color32, fallback: Color32) -> Color32 {
    const MIN_CONTRAST: f32 = 3.0;
    const STEPS: u8 = 24;
    if contrast_ratio(raw, bg) >= MIN_CONTRAST {
        return raw;
    }
    let lift = contrast_ratio(Color32::WHITE, bg) >= contrast_ratio(Color32::BLACK, bg);
    if lift {
        let [r, g, b, _] = raw.to_srgba_unmultiplied();
        let peak = r.max(g).max(b);
        let base = if peak > 0 && peak < 255 {
            let scale = |c: u8| -> u8 { ((u16::from(c) * 255 + u16::from(peak) / 2) / u16::from(peak)).min(255) as u8 };
            let vivid = Color32::from_rgb(scale(r), scale(g), scale(b));
            for step in 1..=STEPS {
                let candidate = mix_color(raw, vivid, f32::from(step) / f32::from(STEPS));
                if contrast_ratio(candidate, bg) >= MIN_CONTRAST {
                    return candidate;
                }
            }
            vivid
        } else {
            raw
        };
        for step in 1..STEPS {
            let candidate = mix_color(base, Color32::WHITE, f32::from(step) / f32::from(STEPS));
            if contrast_ratio(candidate, bg) >= MIN_CONTRAST {
                return candidate;
            }
        }
    } else {
        for step in 1..STEPS {
            let candidate = mix_color(raw, Color32::BLACK, f32::from(step) / f32::from(STEPS));
            if contrast_ratio(candidate, bg) >= MIN_CONTRAST {
                return candidate;
            }
        }
    }
    fallback
}

fn peer_indicator_color(profile: OwnerId, tokens: &Tokens) -> Color32 {
    peer_dot_color(hud::avatar_color(profile), tokens.card, tokens.accent)
}

/// Remote live collaborator indicator for a single layer row (`S-03b`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LayerPeerIndicator {
    pub(super) name: String,
    pub(super) color: Color32,
    pub(super) drawing: bool,
    pub(super) away: bool,
}

fn indicator_priority(ind: &LayerPeerIndicator) -> u8 {
    if ind.drawing {
        0
    } else if !ind.away {
        1
    } else {
        2
    }
}

/// Remote live peers currently drawing on or targeting `layer_id` (`S-03b`).
///
/// - Peers with an active `peer.stroke` appear as `drawing = true` on `s.layer` only.
/// - Idle peers appear as `drawing = false` on `peer.active_layer`, with `away` derived from
///   `peer.cursor.is_none()` and `peer_away_phase` hysteresis (`ActiveDwell` stays active;
///   sustained `None` stays visible dimmed until `PEER_TTL_MS` evicts the peer).
/// - Multiple devices of the same `OwnerId` on `layer_id` deduplicate into one dot, promoting
///   `drawing` and clearing `away` if any device is active.
/// - Ordered `[drawing, idle-active, idle-away]` and capped at 4 dots per row.
pub(super) fn layer_peer_indicators(app: &PhotocraftApp, now: f64, layer_id: u8) -> Vec<LayerPeerIndicator> {
    if app.session.worlds.is_local() {
        return Vec::new();
    }
    let Some(canvas) = app.session.worlds.active.as_ref().map(|a| a.info.canvas) else {
        return Vec::new();
    };
    let my_device = app.session.worlds.active_account().map(|a| a.device);
    let mut entries: Vec<(OwnerId, LayerPeerIndicator)> = Vec::new();
    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != canvas || my_device == Some(peer.device) {
            continue;
        }
        let (drawing, away) = if let Some(stroke) = &peer.stroke {
            if stroke.layer != layer_id {
                continue;
            }
            (true, false)
        } else {
            if peer.active_layer != layer_id {
                continue;
            }
            let away = peer.cursor.is_none() && !matches!(peer_away_phase(app, peer.device, now), Some(PeerAwayPhase::ActiveDwell { .. }));
            (false, away)
        };
        if let Some((_, existing)) = entries.iter_mut().find(|(profile, _)| *profile == peer.profile) {
            if drawing {
                existing.drawing = true;
                existing.away = false;
            } else if !away {
                existing.away = false;
            }
        } else {
            entries.push((
                peer.profile,
                LayerPeerIndicator { name: panels::display_name(app, peer.profile).to_owned(), color: hud::avatar_color(peer.profile), drawing, away },
            ));
        }
    }
    let mut out: Vec<LayerPeerIndicator> = entries.into_iter().map(|(_, ind)| ind).collect();
    out.sort_by_key(indicator_priority);
    out.truncate(4);
    out
}

/// Format tooltip lines splitting actively drawing peers from idle/away peers on the same layer.
pub(super) fn format_layer_peer_tooltip(peers: &[LayerPeerIndicator]) -> String {
    let drawing: Vec<&str> = peers.iter().filter(|p| p.drawing).map(|p| p.name.as_str()).collect();
    let idle: Vec<String> = peers.iter().filter(|p| !p.drawing).map(|p| if p.away { format!("{} (away)", p.name) } else { p.name.clone() }).collect();
    let mut note = String::new();
    if !drawing.is_empty() {
        note.push_str("\nDrawing now: ");
        note.push_str(&drawing.join(", "));
    }
    if !idle.is_empty() {
        note.push_str("\nOn this layer: ");
        note.push_str(&idle.join(", "));
    }
    note
}

/// Paint a single peer-activity dot: solid filled (`drawing`), crisp hollow ring (`!drawing && !away`),
/// or dimmed hollow ring (`!drawing && away`), preserving 14-theme contrast via [`peer_dot_color`].
pub(super) fn paint_layer_peer_dot(painter: &egui::Painter, center: egui::Pos2, peer: &LayerPeerIndicator, row_bg: Color32, fallback: Color32) {
    let dot = peer_dot_color(peer.color, row_bg, fallback);
    if peer.drawing {
        painter.circle_filled(center, 3.0, dot);
    } else if !peer.away {
        painter.circle_stroke(center, 3.0, egui::Stroke::new(1.5, dot));
    } else {
        painter.circle_stroke(center, 3.0, egui::Stroke::new(1.25, dot.gamma_multiply(0.5)));
    }
}

fn is_within_f64_rect(sx: f64, sy: f64, outer: Rect, inner: Rect) -> bool {
    let min_x = f64::from(inner.left() - outer.left());
    let max_x = f64::from(inner.right() - outer.left());
    let min_y = f64::from(inner.top() - outer.top());
    let max_y = f64::from(inner.bottom() - outer.top());
    sx >= min_x && sx <= max_x && sy >= min_y && sy <= max_y
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PeerAwayPhase {
    /// Cursor recently became `None` (`< PEER_AWAY_ENTER_SECS`): keep active styling at `last_cursor`.
    ActiveDwell { remaining_to_away: f64 },
    /// Sustained `None` (`PEER_AWAY_ENTER_SECS .. PEER_AWAY_ENTER_SECS + PEER_AWAY_GRACE_SECS`).
    Away { remaining_to_hide: f64 },
}

fn peer_away_phase(app: &PhotocraftApp, device: DeviceId, now: f64) -> Option<PeerAwayPhase> {
    let entry = app.ui.world.peer_away.iter().find(|e| e.device == device)?;
    let since = entry.away_since?;
    let elapsed = (now - since).max(0.0);
    if elapsed < PEER_AWAY_ENTER_SECS {
        Some(PeerAwayPhase::ActiveDwell { remaining_to_away: PEER_AWAY_ENTER_SECS - elapsed })
    } else if elapsed < PEER_AWAY_ENTER_SECS + PEER_AWAY_GRACE_SECS {
        Some(PeerAwayPhase::Away { remaining_to_hide: (PEER_AWAY_ENTER_SECS + PEER_AWAY_GRACE_SECS) - elapsed })
    } else {
        None
    }
}

pub(super) fn offscreen_peer_indicators(app: &PhotocraftApp, ctx: &egui::Context, rect: Rect, view: &Viewport) -> Vec<OffscreenPeerIndicator> {
    if app.session.worlds.is_local() || reviewing(app) || rect.width() < 48.0 || rect.height() < 48.0 {
        return Vec::new();
    }
    let tokens = Tokens::get(ctx);
    let now = app.ui.world.last_time.unwrap_or_else(|| ctx.input(|i| i.time));
    let inner = inner_onscreen_rect(rect);
    let half_w = f64::from(rect.width()) * 0.5;
    let half_h = f64::from(rect.height()) * 0.5;
    let mut out: Vec<OffscreenPeerIndicator> = Vec::new();
    for peer in &app.session.worlds.peers {
        if out.len() >= 8 {
            break;
        }
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.account.as_ref().is_some_and(|account| account.device == peer.device) {
            continue;
        }
        let (world_pt, away) = if let Some(cursor) = peer.cursor {
            (cursor, false)
        } else {
            // 3-phase hysteresis (`S-03a`): hold active label at `last_cursor` for
            // `PEER_AWAY_ENTER_SECS`, then dimmed `"· away"` for `PEER_AWAY_GRACE_SECS`, then hide.
            let Some(phase) = peer_away_phase(app, peer.device, now) else {
                continue;
            };
            let tracked = app.ui.world.peer_away.iter().find(|e| e.device == peer.device);
            let Some(pt) = tracked.and_then(|e| e.last_cursor).or_else(|| scene::coordinates::center(&peer.camera).ok()) else {
                continue;
            };
            (pt, matches!(phase, PeerAwayPhase::Away { .. }))
        };
        let Ok([sx, sy]) = scene::coordinates::point_to_screen(view, world_pt) else {
            continue;
        };
        if !sx.is_finite() || !sy.is_finite() {
            continue;
        }
        if is_within_f64_rect(sx, sy, rect, inner) {
            continue;
        }
        let Some(dir) = normalize_delta_f64(sx - half_w, sy - half_h) else {
            continue;
        };
        let base_name = short_peer_name(panels::display_name(app, peer.profile));
        let label = if away { format!("{base_name} · away") } else { base_name };
        let text_w = ctx.fonts_mut(|f| f.layout_no_wrap(label.clone(), FontId::proportional(11.5), tokens.text).size().x);
        let pill_w = (text_w + 42.0).clamp(58.0, 188.0);
        let pill_h = 22.0;
        let half_x = (rect.width() * 0.5 - pill_w * 0.5 - 6.0).max(1.0);
        let half_y = (rect.height() * 0.5 - pill_h * 0.5 - 6.0).max(1.0);
        let tx = if dir.x.abs() > 1e-5 { half_x / dir.x.abs() } else { f32::INFINITY };
        let ty = if dir.y.abs() > 1e-5 { half_y / dir.y.abs() } else { f32::INFINITY };
        let t = tx.min(ty);
        let min_cx = rect.left() + pill_w * 0.5 + 6.0;
        let max_cx = (rect.right() - pill_w * 0.5 - 6.0).max(min_cx);
        let min_cy = rect.top() + pill_h * 0.5 + 6.0;
        let max_cy = (rect.bottom() - pill_h * 0.5 - 6.0).max(min_cy);
        let mut center = rect.center() + dir * t;
        center.x = center.x.clamp(min_cx, max_cx);
        center.y = center.y.clamp(min_cy, max_cy);
        let tangent = vec2(-dir.y, dir.x);
        for _ in 0..8 {
            let candidate = Rect::from_center_size(center, vec2(pill_w, pill_h));
            if !out.iter().any(|existing| existing.pill_rect.expand(4.0).intersects(candidate)) {
                break;
            }
            center += tangent * (pill_h + 6.0);
            center.x = center.x.clamp(min_cx, max_cx);
            center.y = center.y.clamp(min_cy, max_cy);
        }
        let pill_rect = Rect::from_center_size(center, vec2(pill_w, pill_h));
        let color = if away { tokens.text_dim } else { peer_indicator_color(peer.profile, &tokens) };
        out.push(OffscreenPeerIndicator { device: peer.device, name: label, camera: peer.camera.clone(), pill_rect, dir, away, color });
    }
    out
}

/// Paint on-screen collaborator cursors, dimmed in-viewport `"away"` pills, and off-screen
/// concave-dart edge pills.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn paint_peer_overlays(app: &mut PhotocraftApp, ui: &egui::Ui, painter: &egui::Painter, rect: Rect, view: &Viewport) {
    if app.session.worlds.is_local() {
        return;
    }
    let tokens = Tokens::get(ui.ctx());
    let inner = inner_onscreen_rect(rect);
    let now = app.ui.world.last_time.unwrap_or_else(|| ui.input(|i| i.time));
    let mut min_away_remaining: Option<f64> = None;

    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.account.as_ref().is_some_and(|account| account.device == peer.device) {
            continue;
        }
        if let Some(cursor) = peer.cursor {
            if let Ok([x, y]) = scene::coordinates::point_to_screen(view, cursor)
                && x.is_finite()
                && y.is_finite()
                && is_within_f64_rect(x, y, rect, inner)
            {
                let position = rect.min + vec2(x as f32, y as f32);
                let color = peer_indicator_color(peer.profile, &tokens);
                painter.circle_stroke(position, 5.0, Stroke::new(1.5, color));
                app.world_probe.obscured(Rect::from_center_size(position, vec2(16.0, 16.0)));
                if app.ui.world.show_peer_labels {
                    let label = panels::display_name(app, peer.profile);
                    let label = painter.layout_no_wrap(label.to_owned(), FontId::proportional(12.0), tokens.text);
                    let pad = 4.0;
                    let mut at = position + vec2(8.0, -8.0 - label.size().y);
                    let min_x = rect.left() + pad + 3.0;
                    let max_x = (rect.right() - pad - 3.0 - label.size().x).max(min_x);
                    let min_y = rect.top() + pad + 3.0;
                    let max_y = (rect.bottom() - pad - 3.0 - label.size().y).max(min_y);
                    at.x = at.x.clamp(min_x, max_x);
                    at.y = at.y.clamp(min_y, max_y);
                    let backing = Rect::from_min_size(at, label.size()).expand(3.0);
                    app.world_probe.obscured(backing);
                    painter.rect_filled(backing, 3.0, tokens.card);
                    painter.rect_stroke(backing, 3.0, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
                    painter.galley(at, label, tokens.text);
                }
            }
        } else if !reviewing(app)
            && let Some(phase) = peer_away_phase(app, peer.device, now)
        {
            let rem = match phase {
                PeerAwayPhase::ActiveDwell { remaining_to_away } => remaining_to_away,
                PeerAwayPhase::Away { remaining_to_hide } => remaining_to_hide,
            };
            min_away_remaining = Some(min_away_remaining.map_or(rem, |prev| prev.min(rem)));
            let tracked = app.ui.world.peer_away.iter().find(|e| e.device == peer.device);
            if matches!(phase, PeerAwayPhase::Away { .. })
                && let Some(pt) = tracked.and_then(|e| e.last_cursor)
                && let Ok([x, y]) = scene::coordinates::point_to_screen(view, pt)
                && x.is_finite()
                && y.is_finite()
                && is_within_f64_rect(x, y, rect, inner)
            {
                let position = rect.min + vec2(x as f32, y as f32);
                let text = format!("{} · away", short_peer_name(panels::display_name(app, peer.profile)));
                let raw_w = painter.layout_no_wrap(text.clone(), FontId::proportional(11.0), tokens.text_dim).size().x;
                let pill_w = (raw_w + 22.0).clamp(52.0, 180.0);
                let pill_h = 20.0;
                let min_cx = rect.left() + pill_w * 0.5 + 6.0;
                let max_cx = (rect.right() - pill_w * 0.5 - 6.0).max(min_cx);
                let min_cy = rect.top() + pill_h * 0.5 + 6.0;
                let max_cy = (rect.bottom() - pill_h * 0.5 - 6.0).max(min_cy);
                let center = pos2(position.x.clamp(min_cx, max_cx), (position.y - 12.0).clamp(min_cy, max_cy));
                let pill_rect = Rect::from_center_size(center, vec2(pill_w, pill_h));
                let radius = pill_h * 0.5;
                let galley = crate::tab_strip::elided(ui, &text, FontId::proportional(11.0), tokens.text_dim, (pill_w - 22.0).max(16.0));
                painter.rect_filled(pill_rect, radius, tokens.card.gamma_multiply(0.85));
                painter.rect_stroke(pill_rect, radius, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
                painter.circle_filled(pos2(pill_rect.left() + 8.5, pill_rect.center().y), 2.8, tokens.text_dim.gamma_multiply(0.7));
                painter.galley(pos2(pill_rect.left() + 15.0, pill_rect.center().y - galley.size().y * 0.5), galley, tokens.text_dim);
                crate::komaphone_workspace::remember_rect(ui.ctx(), rect, &format!("world.peer.away.{}", peer.device.as_str()), pill_rect);
                app.world_probe.obscured(pill_rect);
            }
        }
    }

    for ind in offscreen_peer_indicators(app, ui.ctx(), rect, view) {
        let radius = ind.pill_rect.height() * 0.5;
        let fill = if ind.away { tokens.card.gamma_multiply(0.85) } else { tokens.card };
        let border = if ind.away { tokens.card_border } else { ind.color };
        let text_color = if ind.away { tokens.text_dim } else { tokens.text };
        painter.rect_filled(ind.pill_rect, radius, fill);
        painter.rect_stroke(ind.pill_rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);

        let cy = ind.pill_rect.center().y;
        let arrow_left = pill_arrow_on_left(ind.dir);
        let (arrow_center, dot_pos, text_pos) = if arrow_left {
            (pos2(ind.pill_rect.left() + 10.5, cy), pos2(ind.pill_rect.left() + 21.5, cy), pos2(ind.pill_rect.left() + 28.5, cy))
        } else {
            (pos2(ind.pill_rect.right() - 10.5, cy), pos2(ind.pill_rect.left() + 9.0, cy), pos2(ind.pill_rect.left() + 16.0, cy))
        };
        let (tri_a, tri_b) = dart_triangles(arrow_center, ind.dir);
        painter.add(Shape::convex_polygon(tri_a.to_vec(), ind.color, Stroke::NONE));
        painter.add(Shape::convex_polygon(tri_b.to_vec(), ind.color, Stroke::NONE));
        painter.circle_filled(dot_pos, if ind.away { 2.8 } else { 3.5 }, ind.color);
        let galley = crate::tab_strip::elided(ui, &ind.name, FontId::proportional(11.5), text_color, (ind.pill_rect.width() - 40.0).max(16.0));
        painter.galley(pos2(text_pos.x, cy - galley.size().y * 0.5), galley, text_color);
        crate::komaphone_workspace::remember_rect(ui.ctx(), rect, &format!("world.peer.indicator.{}", ind.device.as_str()), ind.pill_rect);
        app.world_probe.obscured(ind.pill_rect);
    }

    if let Some(rem) = min_away_remaining {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(rem.clamp(0.05, PEER_AWAY_GRACE_SECS)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ThemeKind, composite_over};
    use std::collections::BTreeSet;

    fn sample_avatar_palette() -> Vec<Color32> {
        let mut seen = Vec::new();
        for n in 1u128..=256 {
            let id = OwnerId::new(&format!("{n:032x}")).expect("owner id");
            let c = hud::avatar_color(id);
            if !seen.contains(&c) {
                seen.push(c);
                if seen.len() == 6 {
                    break;
                }
            }
        }
        assert_eq!(seen.len(), 6, "expected all 6 PEER_AVATAR_PALETTE entries");
        seen
    }

    #[test]
    fn peer_dot_color_preserves_distinct_non_monochrome_hues_across_themes() {
        let palette = sample_avatar_palette();
        for kind in ThemeKind::ALL {
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            let tokens = Tokens::get(&ctx);
            let surfaces = [
                ("dock", tokens.dock),
                ("accent_soft_over_dock", composite_over(tokens.accent_soft, tokens.dock)),
                ("card", tokens.card),
                ("accent_soft_over_card", composite_over(tokens.accent_soft, tokens.card)),
            ];
            for (surface, bg) in surfaces {
                let mut resolved = BTreeSet::new();
                for (idx, &raw) in palette.iter().enumerate() {
                    let dot = peer_dot_color(raw, bg, tokens.text);
                    let ratio = contrast_ratio(dot, bg);
                    assert!(ratio >= 3.0, "{kind:?} {surface} palette[{idx}] {raw:?} -> {dot:?} contrast {ratio:.2} < 3.0 against {bg:?}");
                    let chroma = dot.r().max(dot.g()).max(dot.b()) - dot.r().min(dot.g()).min(dot.b());
                    assert!(chroma > 0, "{kind:?} {surface} palette[{idx}] {raw:?} collapsed to monochrome {dot:?} against {bg:?}");
                    assert!(resolved.insert([dot.r(), dot.g(), dot.b()]), "{kind:?} {surface} palette[{idx}] collided at {dot:?} against {bg:?}");
                }
                assert_eq!(resolved.len(), 6);
            }
        }
        // Fallback still applies safely when contrast cannot be reached and `peak == 0` never panics.
        let black_on_dark = peer_dot_color(Color32::BLACK, Color32::from_rgb(30, 30, 30), Color32::WHITE);
        assert!(contrast_ratio(black_on_dark, Color32::from_rgb(30, 30, 30)) >= 3.0);
    }

    fn make_peer_test_app() -> (PhotocraftApp, CanvasId) {
        let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
        let owner = OwnerId::new(&"2".repeat(32)).unwrap();
        let my_dev = DeviceId::new(&"3".repeat(32)).unwrap();
        let world = std::sync::Arc::new(scene::shared::WorldState::new(canvas, owner, "Peers".into()).unwrap());
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(photocraft_engine::worlds::Account { endpoint: "https://example.invalid".into(), profile: owner, device: my_dev });
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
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
        (app, canvas)
    }

    fn make_peer(
        canvas: CanvasId,
        profile_n: u128,
        dev_n: u128,
        active_layer: u8,
        cursor: Option<scene::Point>,
        stroke_layer: Option<u8>,
    ) -> scene::world_protocol::Peer {
        let home = scene::coordinates::home(canvas);
        scene::world_protocol::Peer {
            profile: OwnerId::new(&format!("a{profile_n:031x}")).unwrap(),
            device: DeviceId::new(&format!("d{dev_n:031x}")).unwrap(),
            camera: home.clone(),
            preview: vec![],
            cursor,
            stroke: stroke_layer.map(|layer| scene::world_protocol::PreviewStyle {
                id: scene::StrokeId::new(&format!("f{dev_n:031x}")).unwrap(),
                anchor: home.region,
                width: 4.0,
                color: scene::Srgba { rgba: [0.2, 0.5, 0.9, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer,
                preserve_alpha: false,
            }),
            expires_at_ms: u64::MAX,
            active_layer,
        }
    }

    #[test]
    fn s03b_layer_peer_indicators_precedence_dedup_away_and_cap() {
        let (mut app, canvas) = make_peer_test_app();
        let home = scene::coordinates::home(canvas);
        let on_pt = scene::coordinates::center(&home).unwrap();

        let register = |app: &mut PhotocraftApp, n: u128, name: &str| {
            let profile = OwnerId::new(&format!("a{n:031x}")).unwrap();
            app.session.worlds.people.push(scene::world_protocol::Person { profile, display_name: name.into() });
        };
        register(&mut app, 1, "AwayOne");
        register(&mut app, 2, "IdleTwo");
        register(&mut app, 3, "DrawThree");
        register(&mut app, 4, "MultiDev");
        register(&mut app, 5, "ExtraIdle");
        register(&mut app, 6, "ExtraDraw");

        // Multi-device peer #4: first device is idle-away on layer 2, second device is drawing on layer 2 ->
        // must dedup into a single drawing (!away) entry.
        // Peer #3 is drawing on layer 2 while `active_layer` is 5 -> must show on layer 2 ONLY, never layer 5!
        app.session.worlds.peers = vec![
            make_peer(canvas, 1, 101, 2, None, None),           // idle-away (untracked / sustained None)
            make_peer(canvas, 2, 102, 2, Some(on_pt), None),    // idle-active
            make_peer(canvas, 4, 104, 2, None, None),           // away device of MultiDev
            make_peer(canvas, 5, 105, 2, Some(on_pt), None),    // idle-active
            make_peer(canvas, 3, 103, 5, Some(on_pt), Some(2)), // drawing on layer 2 (active_layer=5 ignored)
            make_peer(canvas, 4, 204, 2, Some(on_pt), Some(2)), // drawing device of MultiDev
            make_peer(canvas, 6, 106, 2, Some(on_pt), Some(2)), // 3rd drawing peer
        ];
        // Mark peer #1 as away since t=0.0, check at t=1.0 (ActiveDwell -> !away) vs t=3.0 (Away -> away) vs t=20.0 (still away until TTL).
        sync_peer_away(&mut app, Some(canvas), 0.0);

        // At t=1.0: peer #1 is in ActiveDwell (< 2.0s), so it is idle-active, not away!
        let at_dwell = layer_peer_indicators(&app, 1.0, 2);
        assert_eq!(at_dwell.len(), 4, "capped at 4 dots per row");
        // First 3 must be the drawing peers (deduped MultiDev promoted to drawing, DrawThree, ExtraDraw).
        assert!(at_dwell[0].drawing && !at_dwell[0].away);
        assert!(at_dwell[1].drawing && !at_dwell[1].away);
        assert!(at_dwell[2].drawing && !at_dwell[2].away);
        let draw_names: Vec<&str> = at_dwell[0..3].iter().map(|p| p.name.as_str()).collect();
        assert_eq!(draw_names, vec!["MultiDev", "DrawThree", "ExtraDraw"]);
        assert!(!at_dwell[3].drawing && !at_dwell[3].away);
        assert_eq!(at_dwell[3].name, "AwayOne", "ActiveDwell keeps peer active ahead of later away peers");

        // Peer #3 drawing on layer 2 must NOT also show as idle on layer 5.
        assert!(layer_peer_indicators(&app, 1.0, 5).is_empty(), "drawing peer shows on stroke.layer only");

        // At t=3.0 (past PEER_AWAY_ENTER_SECS): peer #1 becomes away, so idle-active IdleTwo sorts ahead of AwayOne.
        let at_away = layer_peer_indicators(&app, 3.0, 2);
        assert_eq!(at_away.len(), 4);
        assert_eq!(at_away[3].name, "IdleTwo");
        assert!(!at_away[3].drawing && !at_away[3].away);

        // Remove two drawing peers so AwayOne fits inside the 4-dot cap and remains visible even at t=20.0 (past pill hide grace).
        app.session
            .worlds
            .peers
            .retain(|p| p.device != DeviceId::new(&format!("d{:031x}", 204u128)).unwrap() && p.device != DeviceId::new(&format!("d{:031x}", 106u128)).unwrap());
        let at_long_away = layer_peer_indicators(&app, 20.0, 2);
        let away_one = at_long_away.iter().find(|p| p.name == "AwayOne").expect("live away peer stays visible until PEER_TTL_MS");
        assert!(!away_one.drawing && away_one.away);

        // Verify dedup clears away when a second device of AwayOne has an active cursor.
        app.session.worlds.peers.push(make_peer(canvas, 1, 201, 2, Some(on_pt), None));
        let dedup_active = layer_peer_indicators(&app, 20.0, 2);
        let cleared = dedup_active.iter().find(|p| p.name == "AwayOne").expect("AwayOne present");
        assert!(!cleared.drawing && !cleared.away, "active second device clears away flag");

        // Verify tooltip formatting splits `Drawing now:` and `On this layer:` with `(away)` suffix.
        let tip = format_layer_peer_tooltip(&[
            LayerPeerIndicator { name: "Alice".into(), color: Color32::RED, drawing: true, away: false },
            LayerPeerIndicator { name: "Bob".into(), color: Color32::GREEN, drawing: false, away: false },
            LayerPeerIndicator { name: "Cara".into(), color: Color32::BLUE, drawing: false, away: true },
        ]);
        assert_eq!(tip, "\nDrawing now: Alice\nOn this layer: Bob, Cara (away)");
        assert_eq!(format_layer_peer_tooltip(&[]), "");
    }
}

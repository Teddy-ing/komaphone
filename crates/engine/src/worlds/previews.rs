use super::{MAX_RETAINED_PREVIEWS_PER_CANVAS, RETAINED_PREVIEW_TTL, Worlds};
use photocraft_scene::{CanvasId, OwnerId, shared::DeviceId, world_protocol as wire};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug)]
pub struct RetainedPreview {
    pub canvas: CanvasId,
    pub profile: OwnerId,
    pub device: DeviceId,
    pub stroke: photocraft_scene::shared::SharedStroke,
    pub last_seen: web_time::Instant,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePreview {
    pub canvas: CanvasId,
    pub invite: photocraft_scene::shared::OpId,
    pub name: String,
    pub owner_label: String,
    pub member_count: u32,
    pub expires_at_ms: u64,
    pub code_or_token: String,
    pub endpoint: Option<String>,
}

impl std::fmt::Debug for InvitePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvitePreview")
            .field("canvas", &self.canvas)
            .field("invite", &self.invite)
            .field("name", &self.name)
            .field("owner_label", &self.owner_label)
            .field("member_count", &self.member_count)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("code_or_token", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}
impl Worlds {
    pub fn clear_invite_preview(&mut self) {
        self.invite_preview = None;
    }
    pub fn prune_retained_peer_previews(&mut self) {
        let now = web_time::Instant::now();
        self.retained_peer_previews.retain(|(canvas, _, stroke_id), entry| {
            if now.saturating_duration_since(entry.last_seen) >= RETAINED_PREVIEW_TTL {
                return false;
            }
            if let Some(active) = self.active.as_ref()
                && active.info.canvas == *canvas
                && (active.display.strokes.contains_key(stroke_id) || active.canonical.strokes.contains_key(stroke_id))
            {
                return false;
            }
            true
        });
    }
    pub fn retain_peer_previews(&mut self, canvas: CanvasId, peers: &[wire::Peer]) {
        self.prune_retained_peer_previews();
        let now = web_time::Instant::now();
        let local_device = self.account.as_ref().map(|a| a.device);
        let active_for_canvas = self.active.as_ref().filter(|a| a.info.canvas == canvas);
        for peer in peers {
            if peer.camera.canvas != canvas || local_device == Some(peer.device) {
                continue;
            }
            let Some(style) = &peer.stroke else {
                continue;
            };
            if peer.preview.is_empty() {
                continue;
            }
            if active_for_canvas.is_some_and(|a| a.display.strokes.contains_key(&style.id) || a.canonical.strokes.contains_key(&style.id)) {
                self.retained_peer_previews.remove(&(canvas, peer.device, style.id));
                continue;
            }
            let shared = photocraft_scene::shared::SharedStroke {
                stroke: photocraft_scene::Stroke {
                    id: style.id,
                    canvas,
                    owner: peer.profile,
                    revision: 0,
                    anchor: style.anchor,
                    points: peer.preview.clone(),
                    width: style.width,
                    color: style.color,
                    erase: style.erase,
                    brush: style.brush.clone(),
                    samples: style.samples.clone(),
                    layer: style.layer,
                },
                device: peer.device,
                provenance: None,
                visible: true,
                created_revision: 0,
                changed_revision: 0,
            };
            self.retained_peer_previews.insert(
                (canvas, peer.device, style.id),
                RetainedPreview { canvas, profile: peer.profile, device: peer.device, stroke: shared, last_seen: now },
            );
        }
        loop {
            let count = self.retained_peer_previews.keys().filter(|(c, _, _)| *c == canvas).count();
            if count <= MAX_RETAINED_PREVIEWS_PER_CANVAS {
                break;
            }
            let oldest = self.retained_peer_previews.iter().filter(|((c, _, _), _)| *c == canvas).min_by_key(|(k, v)| (v.last_seen, *k)).map(|(k, _)| *k);
            let Some(key) = oldest else { break };
            self.retained_peer_previews.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_preview_debug_redacts_code_or_token() {
        let preview = InvitePreview {
            canvas: CanvasId::new("11111111111111111111111111111111").unwrap(),
            invite: photocraft_scene::shared::OpId::new("22222222222222222222222222222222").unwrap(),
            name: "Studio".into(),
            owner_label: "Alice".into(),
            member_count: 3,
            expires_at_ms: 123_456,
            code_or_token: "SECRET-TOKEN-VALUE".into(),
            endpoint: Some("https://komaphone.example".into()),
        };
        let rendered = format!("{preview:?}");
        assert!(!rendered.contains("SECRET-TOKEN-VALUE"));
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("Studio"));
    }
}

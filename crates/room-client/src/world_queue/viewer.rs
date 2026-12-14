//! Personal navigation/review state; snapshot downloads never alter this table.
use super::{Activation, WorldOutbox, active, checksum, invalid, read_u64, sql};
use crate::Result;
use photocraft_scene::{Bookmark, Camera, coordinates, shared::ReviewState};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
pub(super) const MAX_VIEWER_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerState {
    pub camera: Camera,
    pub bookmarks: Vec<Bookmark>,
    pub review: Option<ReviewState>,
    #[serde(default)]
    pub bookmarks_updated_ms: u64,
    #[serde(default)]
    pub prefs_dirty: bool,
    #[serde(default)]
    pub hidden_layers: u8,
    #[serde(default)]
    pub active_layer: u8,
}
impl ViewerState {
    pub(super) fn validate(&self, canvas: CanvasId, viewer: OwnerId, available: u64) -> Result<()> {
        if self.camera.canvas != canvas
            || self.bookmarks.len() > photocraft_scene::MAX_BOOKMARKS
            || self.bookmarks_updated_ms > i64::MAX as u64
            || usize::from(self.active_layer) >= photocraft_scene::LAYER_COUNT
        {
            return Err(invalid("Canvas viewer identity, layer, or bookmark limit"));
        }
        coordinates::center(&self.camera).map_err(|e| invalid(&e.to_string()))?;
        for bookmark in &self.bookmarks {
            if bookmark.camera.canvas != canvas {
                return Err(invalid("Bookmark belongs to another canvas"));
            }
            photocraft_scene::validate_name(&bookmark.name).map_err(|e| invalid(&e.to_string()))?;
            coordinates::center(&bookmark.camera).map_err(|e| invalid(&e.to_string()))?;
        }
        if let Some(review) = &self.review {
            if review.canvas != canvas || review.viewer != viewer {
                return Err(invalid("Review belongs to another canvas or account"));
            }
            review.validate(available).map_err(|e| invalid(&e.to_string()))?;
        }
        Ok(())
    }

    /// Merge remote `profile_prefs` monotonically (`reviewed_revision = local.max(remote)` clamped to
    /// `available_revision`, and `bookmarks` LWW by `bookmarks_updated_ms`). Returns `true` when
    /// local state is ahead of remote and should be pushed via `Action::PutPrefs`.
    pub fn merge_remote_prefs(
        &mut self,
        canvas: CanvasId,
        viewer: OwnerId,
        available_revision: u64,
        remote_reviewed_revision: u64,
        remote_bookmarks: &[Bookmark],
        remote_bookmarks_updated_ms: u64,
    ) -> Result<bool> {
        if self.camera.canvas != canvas || remote_reviewed_revision > i64::MAX as u64 || remote_bookmarks_updated_ms > i64::MAX as u64 {
            return Err(invalid("Invalid remote canvas preferences"));
        }
        photocraft_scene::world_protocol::validate_pref_bookmarks(canvas, remote_bookmarks).map_err(|e| invalid(&e.to_string()))?;

        let mut local_reviewed = 0_u64;
        if let Some(review) = &mut self.review {
            if review.canvas != canvas || review.viewer != viewer {
                return Err(invalid("Review belongs to another canvas or account"));
            }
            let target = review.reviewed_revision.max(remote_reviewed_revision).min(available_revision);
            if target > review.reviewed_revision && review.interval.is_none() {
                review.reviewed_revision = target;
            }
            local_reviewed = review.reviewed_revision;
        }

        if remote_bookmarks_updated_ms > self.bookmarks_updated_ms {
            self.bookmarks = remote_bookmarks.to_vec();
            self.bookmarks_updated_ms = remote_bookmarks_updated_ms;
        }

        let local_ahead = local_reviewed > remote_reviewed_revision || self.bookmarks_updated_ms > remote_bookmarks_updated_ms;
        self.prefs_dirty = local_ahead;
        Ok(local_ahead)
    }
}
impl WorldOutbox {
    pub fn save_view(&mut self, lease: &Activation, canvas: CanvasId, viewer: &ViewerState) -> Result<()> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        active(&tx, lease)?;
        let revision: Option<u64> = tx
            .query_row("SELECT revision FROM canvas_heads WHERE scope=?1 AND canvas=?2", params![lease.key, canvas.as_str()], |r| read_u64(r, 0))
            .optional()
            .map_err(sql)?;
        viewer.validate(canvas, lease.scope.profile, revision.unwrap_or(0))?;
        let bytes = serde_json::to_vec(viewer).map_err(|_| invalid("Viewer state encoding"))?;
        if bytes.len() > MAX_VIEWER_BYTES {
            return Err(invalid("Viewer state exceeds its byte limit"));
        }
        tx.execute(
            "INSERT INTO viewers VALUES(?1,?2,?3,?4) ON CONFLICT(scope,canvas) DO UPDATE SET body=excluded.body,hash=excluded.hash",
            params![lease.key, canvas.as_str(), bytes, checksum(&lease.key, canvas, &bytes)],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }
    pub fn load_view(&self, lease: &Activation, canvas: CanvasId) -> Result<Option<ViewerState>> {
        active(&self.db, lease)?;
        let row: Option<(Vec<u8>, String)> = self
            .db
            .query_row(
                "SELECT substr(body,1,?3),hash FROM viewers WHERE scope=?1 AND canvas=?2",
                params![lease.key, canvas.as_str(), (MAX_VIEWER_BYTES + 1) as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((bytes, hash)) = row else { return Ok(None) };
        if bytes.len() > MAX_VIEWER_BYTES || checksum(&lease.key, canvas, &bytes) != hash {
            return Err(invalid("Viewer state checksum failed; preserve recovery data"));
        }
        let viewer: ViewerState = serde_json::from_slice(&bytes).map_err(|_| invalid("Saved viewer state is invalid"))?;
        let revision: Option<u64> = self
            .db
            .query_row("SELECT revision FROM canvas_heads WHERE scope=?1 AND canvas=?2", params![lease.key, canvas.as_str()], |r| read_u64(r, 0))
            .optional()
            .map_err(sql)?;
        viewer.validate(canvas, lease.scope.profile, revision.unwrap_or(0))?;
        Ok(Some(viewer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    #[test]
    fn legacy_v4_viewer_json_deserializes_with_default_sync_metadata() {
        let canvas = CanvasId::new(&hex(1)).unwrap();
        let viewer_id = OwnerId::new(&hex(2)).unwrap();
        let legacy_json = serde_json::json!({
            "camera": coordinates::home(canvas),
            "bookmarks": [],
            "review": ReviewState::first_visit(canvas, viewer_id, 5).unwrap(),
        });
        let bytes = serde_json::to_vec(&legacy_json).unwrap();
        let decoded: ViewerState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.bookmarks_updated_ms, 0);
        assert!(!decoded.prefs_dirty);
        assert_eq!(decoded.hidden_layers, 0);
        assert_eq!(decoded.active_layer, 0);
        assert!(decoded.validate(canvas, viewer_id, 5).is_ok());
    }

    #[test]
    fn legacy_v4_with_prefs_deserializes_with_default_layer_state_and_validates_active_layer() {
        let canvas = CanvasId::new(&hex(11)).unwrap();
        let viewer_id = OwnerId::new(&hex(22)).unwrap();
        let v4_json = serde_json::json!({
            "camera": coordinates::home(canvas),
            "bookmarks": [],
            "review": ReviewState::first_visit(canvas, viewer_id, 2).unwrap(),
            "bookmarks_updated_ms": 1234,
            "prefs_dirty": true,
        });
        let mut decoded: ViewerState = serde_json::from_slice(&serde_json::to_vec(&v4_json).unwrap()).unwrap();
        assert_eq!(decoded.bookmarks_updated_ms, 1234);
        assert!(decoded.prefs_dirty);
        assert_eq!(decoded.hidden_layers, 0);
        assert_eq!(decoded.active_layer, 0);
        assert!(decoded.validate(canvas, viewer_id, 2).is_ok());

        decoded.hidden_layers = 0b0010_0101;
        decoded.active_layer = 7;
        assert!(decoded.validate(canvas, viewer_id, 2).is_ok());
        // Merging remote prefs never overwrites local layer visibility or active layer.
        let _ = decoded.merge_remote_prefs(canvas, viewer_id, 2, 2, &[], 5000).unwrap();
        assert_eq!(decoded.hidden_layers, 0b0010_0101);
        assert_eq!(decoded.active_layer, 7);

        decoded.active_layer = 8;
        assert!(decoded.validate(canvas, viewer_id, 2).is_err());
    }

    #[test]
    fn merge_remote_prefs_is_monotonic_on_review_and_lww_on_bookmarks() {
        let canvas = CanvasId::new(&hex(10)).unwrap();
        let viewer_id = OwnerId::new(&hex(20)).unwrap();
        let mut state = ViewerState {
            camera: coordinates::home(canvas),
            bookmarks: vec![Bookmark { name: "Local".into(), camera: coordinates::home(canvas) }],
            review: Some(ReviewState::first_visit(canvas, viewer_id, 3).unwrap()),
            bookmarks_updated_ms: 500,
            prefs_dirty: true,
            hidden_layers: 0,
            active_layer: 0,
        };
        let remote_bm = vec![Bookmark { name: "Remote".into(), camera: coordinates::home(canvas) }];

        // Stale remote bookmarks (200 < 500) do not overwrite, and local reviewed (3) < remote (8) advances monotonically.
        let push = state.merge_remote_prefs(canvas, viewer_id, 10, 8, &remote_bm, 200).unwrap();
        assert!(push, "local bookmarks are newer so PutPrefs should be pushed");
        assert_eq!(state.review.as_ref().unwrap().reviewed_revision, 8);
        assert_eq!(state.bookmarks[0].name, "Local");
        assert_eq!(state.bookmarks_updated_ms, 500);
        assert!(state.prefs_dirty);

        // Newer remote bookmarks (900 > 500) overwrite, and remote reviewed (8) >= local (8) clears dirty.
        let push2 = state.merge_remote_prefs(canvas, viewer_id, 10, 8, &remote_bm, 900).unwrap();
        assert!(!push2);
        assert_eq!(state.bookmarks[0].name, "Remote");
        assert_eq!(state.bookmarks_updated_ms, 900);
        assert!(!state.prefs_dirty);

        // Older remote reviewed (2 < 8) never regresses.
        let push3 = state.merge_remote_prefs(canvas, viewer_id, 10, 2, &remote_bm, 900).unwrap();
        assert!(push3);
        assert_eq!(state.review.as_ref().unwrap().reviewed_revision, 8);
    }
}

//! Per-viewer catch-up bookmarks. Receiving events never marks them reviewed.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::{DeviceId, Error, MAX_EVENT_PAGE, Result, WorldState};
use crate::{CanvasId, OwnerId, RegionKey};

pub const MIN_PLAYBACK_SPEED: f64 = 0.25;
pub const DEFAULT_MAX_PLAYBACK_SPEED: f64 = 8.0;
pub const MAX_PLAYBACK_SPEED: f64 = 4096.0;
pub const BASE_REVISIONS_PER_SECOND: f64 = 4.0;
pub const TARGET_MAX_DURATION_SECS: f64 = 10.0;

/// Dynamic UI speed ceiling scaled to `total_revisions` so the full review
/// interval can play through in ~10 s at top speed (rounded up to powers of 2,
/// floored at `8x`, and capped at `MAX_PLAYBACK_SPEED`).
pub fn max_speed_for_revisions(total_revisions: u64) -> f64 {
    let needed = (total_revisions as f64) / (BASE_REVISIONS_PER_SECOND * TARGET_MAX_DURATION_SECS);
    let mut speed = DEFAULT_MAX_PLAYBACK_SPEED;
    while speed < needed && speed < MAX_PLAYBACK_SPEED {
        speed *= 2.0;
    }
    speed.min(MAX_PLAYBACK_SPEED)
}

/// Power-of-two speed presets from `0.25x` up to `max_speed_for_revisions(total_revisions)`.
pub fn speed_presets_for_revisions(total_revisions: u64) -> Vec<f64> {
    let max_speed = max_speed_for_revisions(total_revisions);
    let mut presets = vec![0.25, 0.5, 1.0, 2.0, 4.0, 8.0];
    let mut speed = 16.0;
    while speed <= max_speed {
        presets.push(speed);
        speed *= 2.0;
    }
    presets
}

/// Estimated playback duration in seconds for `revisions` at `speed`.
pub fn estimated_duration_secs(revisions: u64, speed: f64) -> f64 {
    if revisions == 0 || !speed.is_finite() || speed <= 0.0 {
        return 0.0;
    }
    (revisions as f64) / (BASE_REVISIONS_PER_SECOND * speed)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub revision: u64,
    pub author: OwnerId,
    pub device: DeviceId,
    pub region: Option<RegionKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub start_exclusive: u64,
    pub end_inclusive: u64,
    pub position: u64,
    pub playing: bool,
    pub speed: f64,
    pub fractional_ms: f64,
}

impl Interval {
    pub fn total_revisions(&self) -> u64 {
        self.end_inclusive.saturating_sub(self.start_exclusive)
    }
    pub fn remaining_revisions(&self) -> u64 {
        self.end_inclusive.saturating_sub(self.position)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewState {
    pub canvas: CanvasId,
    pub viewer: OwnerId,
    /// The first-visit current-state baseline is retained for an honest UI label.
    pub baseline_revision: u64,
    pub reviewed_revision: u64,
    pub interval: Option<Interval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    /// Last scanned revision, including events hidden by the author filter.
    pub scanned_through: u64,
    pub end_inclusive: u64,
}

impl ReviewState {
    pub fn first_visit(canvas: CanvasId, viewer: OwnerId, current_revision: u64) -> Result<Self> {
        super::valid_revision(current_revision)?;
        Ok(Self { canvas, viewer, baseline_revision: current_revision, reviewed_revision: current_revision, interval: None })
    }
    pub fn validate(&self, available_revision: u64) -> Result<()> {
        super::valid_revision(available_revision)?;
        if self.baseline_revision > self.reviewed_revision || self.reviewed_revision > available_revision {
            return Err(Error::Invalid("review watermark"));
        }
        if let Some(interval) = &self.interval
            && ((interval.start_exclusive != self.reviewed_revision && interval.start_exclusive != 0)
                || interval.end_inclusive < self.reviewed_revision
                || interval.end_inclusive > available_revision
                || interval.start_exclusive > interval.position
                || interval.position > interval.end_inclusive
                || !interval.speed.is_finite()
                || !(MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED).contains(&interval.speed)
                || !interval.fractional_ms.is_finite()
                || !(0.0..250.0).contains(&interval.fractional_ms))
        {
            return Err(Error::Invalid("review interval"));
        }
        Ok(())
    }
    pub fn unseen_revisions(&self, available_revision: u64) -> Result<u64> {
        self.validate(available_revision)?;
        Ok(available_revision - self.reviewed_revision)
    }
    pub fn begin(&mut self, available_revision: u64) -> Result<()> {
        self.validate(available_revision)?;
        if self.interval.is_some() {
            return Err(Error::Invalid("review already active; resume or cancel it"));
        }
        self.interval = Some(Interval {
            start_exclusive: self.reviewed_revision,
            end_inclusive: available_revision,
            position: self.reviewed_revision,
            playing: false,
            speed: 1.0,
            fractional_ms: 0.0,
        });
        Ok(())
    }
    /// Begin a full-history replay from revision `0` through `available_revision`
    /// without altering the viewer's monotonic `reviewed_revision` watermark.
    pub fn begin_full(&mut self, available_revision: u64) -> Result<()> {
        self.validate(available_revision)?;
        if self.interval.is_some() {
            return Err(Error::Invalid("review already active; resume or cancel it"));
        }
        if available_revision == 0 {
            return Err(Error::Invalid("no history to replay yet"));
        }
        self.interval = Some(Interval { start_exclusive: 0, end_inclusive: available_revision, position: 0, playing: false, speed: 1.0, fractional_ms: 0.0 });
        Ok(())
    }
    pub fn scrub(&mut self, position: u64) -> Result<()> {
        let interval = self.interval.as_mut().ok_or(Error::Invalid("no active review"))?;
        if position < interval.start_exclusive || position > interval.end_inclusive {
            return Err(Error::Invalid("review scrub position"));
        }
        interval.position = position;
        interval.fractional_ms = 0.0;
        Ok(())
    }
    pub fn advance(&mut self, delta_ms: u64, available_revision: u64) -> Result<()> {
        self.validate(available_revision)?;
        let interval = self.interval.as_mut().ok_or(Error::Invalid("no active review"))?;
        if interval.playing {
            // Clamp a stalled frame; elapsed wall time does not allocate work or
            // jump past the fixed end. The renderer reconstructs the final cursor.
            let elapsed = (delta_ms.min(60_000) as f64) * interval.speed + interval.fractional_ms;
            let steps = (elapsed / 250.0).floor() as u64;
            let rem = elapsed % 250.0;
            interval.fractional_ms = if rem.is_finite() && (0.0..250.0).contains(&rem) { rem } else { 0.0 };
            interval.position = interval.position.saturating_add(steps).min(interval.end_inclusive);
            if interval.position == interval.end_inclusive {
                interval.playing = false;
                interval.fractional_ms = 0.0;
            }
        }
        Ok(())
    }
    /// Call only for the explicit Reviewed/Mark seen action. Events accepted
    /// after begin() remain unseen even if downloaded while playback was active.
    /// Watermark updates are strictly monotonic and never move backwards.
    pub fn mark_seen(&mut self, available_revision: u64) -> Result<()> {
        self.validate(available_revision)?;
        let interval = self.interval.take().ok_or(Error::Invalid("no active review"))?;
        self.reviewed_revision = self.reviewed_revision.max(interval.end_inclusive);
        Ok(())
    }
    pub fn cancel(&mut self) {
        self.interval = None;
    }
    pub fn changes(&self, world: &WorldState, after: u64, limit: usize, authors: Option<&BTreeSet<OwnerId>>, include_own: bool) -> Result<ChangePage> {
        self.validate(world.revision)?;
        if self.canvas != world.canvas {
            return Err(Error::Invalid("review/world mismatch"));
        }
        let interval = self.interval.as_ref().ok_or(Error::Invalid("no active review"))?;
        if after < interval.start_exclusive || after > interval.end_inclusive || limit == 0 || limit > MAX_EVENT_PAGE {
            return Err(Error::Invalid("review page"));
        }
        let remaining = usize::try_from(interval.end_inclusive - after).unwrap_or(usize::MAX).min(limit);
        if remaining == 0 {
            return Ok(ChangePage { changes: Vec::new(), scanned_through: after, end_inclusive: interval.end_inclusive });
        }
        let events = world.iter_events_after(after, remaining)?;
        let mut scanned_through = after;
        let mut changes = Vec::new();
        for event in events {
            scanned_through = event.revision;
            if (include_own || event.op.author != self.viewer) && authors.is_none_or(|filter| filter.contains(&event.op.author)) {
                changes.push(world.change(event)?);
            }
        }
        Ok(ChangePage { changes, scanned_through, end_inclusive: interval.end_inclusive })
    }
    /// Deliberately has no author-filter parameter: filtered highlights must not
    /// remove causal operations from the canonical replay scene.
    pub fn scene_at_position(&self, world: &WorldState) -> Result<WorldState> {
        self.validate(world.revision)?;
        if self.canvas != world.canvas {
            return Err(Error::Invalid("review/world mismatch"));
        }
        let interval = self.interval.as_ref().ok_or(Error::Invalid("no active review"))?;
        world.replay_to(interval.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{AcceptedOp, Edit, OpId, WorldOp};
    use crate::{RegionKey, Srgba, Stroke, StrokeId};

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    fn ids() -> (CanvasId, OwnerId, DeviceId) {
        (CanvasId::new(&hex(1)).unwrap(), OwnerId::new(&hex(2)).unwrap(), DeviceId::new(&hex(3)).unwrap())
    }

    fn world_with_revisions(count: u64) -> (WorldState, OwnerId) {
        let (canvas, owner, dev) = ids();
        let mut world = WorldState::new(canvas, owner, "RSUP04".into()).unwrap();
        for rev in 1..=count {
            let stroke = Stroke {
                id: StrokeId::new(&hex(100 + u128::from(rev))).unwrap(),
                canvas,
                owner,
                revision: 0,
                anchor: RegionKey::default(),
                points: vec![[0.0, 0.0], [rev as f64, rev as f64]],
                width: 4.0,
                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            };
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex(1000 + u128::from(rev))).unwrap(),
                        canvas,
                        author: owner,
                        device: dev,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        (world, owner)
    }

    #[test]
    fn rsup04_begin_full_when_caught_up_replays_zero_to_head_and_preserves_watermark() {
        let (world, owner) = world_with_revisions(10);
        let mut review = ReviewState::first_visit(world.canvas, owner, 10).unwrap();
        assert_eq!(review.baseline_revision, 10);
        assert_eq!(review.reviewed_revision, 10);
        assert_eq!(review.unseen_revisions(10).unwrap(), 0);

        review.begin_full(10).unwrap();
        let iv = review.interval.as_ref().unwrap();
        assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
        assert_eq!(review.reviewed_revision, 10);
        assert_eq!(review.baseline_revision, 10);
        review.validate(10).unwrap();

        // Zero serialized struct/wire changes: exact JSON round-trip stays valid.
        let encoded = serde_json::to_string(&review).unwrap();
        let mut restored: ReviewState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored, review);
        restored.validate(10).unwrap();

        // Replay changes, scrub, advance, and scene reconstruction from 0 -> head all work.
        let page = restored.changes(&world, 0, 128, None, true).unwrap();
        assert_eq!(page.changes.len(), 10);
        assert_eq!(restored.scene_at_position(&world).unwrap().revision, 0);
        restored.scrub(4).unwrap();
        assert_eq!(restored.scene_at_position(&world).unwrap().revision, 4);
        restored.interval.as_mut().unwrap().playing = true;
        restored.advance(500, 10).unwrap();
        assert_eq!(restored.interval.as_ref().unwrap().position, 6);
        assert_eq!(restored.reviewed_revision, 10);

        // Cancel leaves watermark untouched.
        restored.cancel();
        assert!(restored.interval.is_none());
        assert_eq!(restored.reviewed_revision, 10);

        // Direct mark_seen when already caught up is a safe monotonic no-op on the watermark.
        restored.begin_full(10).unwrap();
        restored.mark_seen(10).unwrap();
        assert!(restored.interval.is_none());
        assert_eq!(restored.reviewed_revision, 10);
    }

    #[test]
    fn rsup04_begin_full_when_partially_reviewed_keeps_watermark_on_cancel_and_advances_on_mark_seen() {
        let (canvas, owner, _) = ids();
        let mut review = ReviewState::first_visit(canvas, owner, 0).unwrap();
        review.begin(5).unwrap();
        review.mark_seen(5).unwrap();
        assert_eq!(review.reviewed_revision, 5);

        // Start full-history replay 0 -> 10 while reviewed_revision == 5.
        review.begin_full(10).unwrap();
        let iv = review.interval.as_ref().unwrap();
        assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
        assert_eq!(review.reviewed_revision, 5);
        assert_eq!(review.unseen_revisions(10).unwrap(), 5);
        review.scrub(3).unwrap();
        review.validate(10).unwrap();

        // Cancelling full replay keeps reviewed_revision == 5 intact.
        review.cancel();
        assert_eq!(review.reviewed_revision, 5);
        assert_eq!(review.unseen_revisions(10).unwrap(), 5);

        // Starting full replay again and marking seen advances monotonically to 10 (leaving 11..=12 unseen).
        review.begin_full(10).unwrap();
        review.validate(12).unwrap();
        review.mark_seen(12).unwrap();
        assert_eq!(review.reviewed_revision, 10);
        assert_eq!(review.unseen_revisions(12).unwrap(), 2);
    }

    #[test]
    fn rsup04_begin_full_rejects_empty_canvas_active_review_and_invalid_intervals() {
        let (canvas, owner, _) = ids();
        let mut empty = ReviewState::first_visit(canvas, owner, 0).unwrap();
        assert!(empty.begin_full(0).is_err());
        assert!(empty.interval.is_none());

        // Cannot start begin_full while another review interval is active.
        let mut active = ReviewState::first_visit(canvas, owner, 2).unwrap();
        active.begin(5).unwrap();
        assert!(active.begin_full(5).is_err());
        active.cancel();
        active.begin_full(5).unwrap();
        assert!(active.begin_full(5).is_err());
        assert!(active.begin(5).is_err());

        // Tampered non-zero start_exclusive != reviewed_revision is rejected.
        let bad_start = ReviewState {
            canvas,
            viewer: owner,
            baseline_revision: 0,
            reviewed_revision: 5,
            interval: Some(Interval { start_exclusive: 3, end_inclusive: 10, position: 3, playing: false, speed: 1.0, fractional_ms: 0.0 }),
        };
        assert!(bad_start.validate(10).is_err());

        // Tampered full-history interval with end_inclusive < reviewed_revision is rejected.
        let bad_end = ReviewState {
            canvas,
            viewer: owner,
            baseline_revision: 0,
            reviewed_revision: 5,
            interval: Some(Interval { start_exclusive: 0, end_inclusive: 3, position: 0, playing: false, speed: 1.0, fractional_ms: 0.0 }),
        };
        assert!(bad_end.validate(10).is_err());
    }
}

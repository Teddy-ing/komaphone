//! One bounded native CPU worker per window. Replacing the latest request cannot
//! spawn extra workers or publish a stale account/canvas/review projection.
//!
//! Uses incremental `WorldRenderer::apply_accepted` and `step_review_to` within
//! the same scope so edits and catch-up playback update in O(1) and return exact
//! per-layer `SceneDirtyDelta` (preserving unaffected layers and tiles across the pyramid).
use photocraft_engine::{
    scene::{
        CanvasId, coordinates,
        shared::{AcceptedOp, Edit, MAX_EVENT_PAGE, MediaPlacement, RasterPatch, WorldState},
        spatial::{WorldRect, media_world_rect, patch_world_rect, stroke_world_rect},
    },
    world_media::WorldRenderer,
    world_tiles::SceneDirtyDelta,
    worlds::Account,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

const MAX_DIVERGED_EVENT_WALK: u64 = 1024;

/// Merge two per-layer dirty deltas (full-layer flags absorb targeted rects only for that layer).
pub(super) fn merge_dirty_delta(mut a: SceneDirtyDelta, b: SceneDirtyDelta) -> SceneDirtyDelta {
    a.merge(b);
    a
}

pub(super) fn accumulate_dirty_delta(slot: &mut Option<SceneDirtyDelta>, incoming: SceneDirtyDelta) {
    let next = match slot.take() {
        None => incoming,
        Some(existing) => merge_dirty_delta(existing, incoming),
    };
    *slot = Some(next);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Scope {
    pub activation: u64,
    pub account: Account,
    pub canvas: CanvasId,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Revision {
    Live { canonical: u64, display: u64, pending: usize },
    Review { end: u64, position: u64 },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub scope: Scope,
    pub revision: Revision,
}
impl Key {
    /// A clearly labelled older live projection or same-interval review frame may
    /// make progress while the next requested frame arrives. Cross-interval review
    /// frames, review-to-live transitions, and other accounts never qualify.
    pub fn may_show_before(&self, wanted: &Self) -> bool {
        if self.scope != wanted.scope {
            return false;
        }
        match (&self.revision, &wanted.revision) {
            (Revision::Live { canonical: a, display: b, .. }, Revision::Live { canonical: c, display: d, .. }) => a <= c && b <= d,
            (Revision::Review { end: e1, .. }, Revision::Review { end: e2, .. }) => e1 == e2,
            _ => false,
        }
    }
}
struct Request {
    key: Key,
    source: Arc<WorldState>,
}
pub(super) struct Completed {
    pub key: Key,
    pub result: Result<WorldRenderer, String>,
    pub dirty: SceneDirtyDelta,
}
#[derive(Default)]
struct Mailbox {
    serial: u64,
    request: Option<Request>,
    result: Option<Completed>,
    pending_dirty: Option<(Scope, SceneDirtyDelta)>,
    closed: bool,
}
type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    wake: Condvar,
    on_complete: Mutex<Option<WakeupCallback>>,
}
fn lock(shared: &Shared) -> MutexGuard<'_, Mailbox> {
    shared.mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn wake_ui(shared: &Shared) {
    let cb = shared.on_complete.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(cb) = cb {
        cb();
    }
}
pub(super) struct Worker {
    shared: Arc<Shared>,
}
impl Worker {
    #[cfg(test)]
    pub fn start() -> Result<Self, String> {
        Self::start_with(|_| {})
    }
    pub fn start_with_wakeup(on_complete: WakeupCallback) -> Result<Self, String> {
        Self::start_inner(|_| {}, Some(on_complete))
    }
    #[cfg(test)]
    fn start_with(before: impl FnMut(&Key) + Send + 'static) -> Result<Self, String> {
        Self::start_inner(before, None)
    }
    fn start_inner(before: impl FnMut(&Key) + Send + 'static, on_complete: Option<WakeupCallback>) -> Result<Self, String> {
        let shared = Arc::new(Shared { on_complete: Mutex::new(on_complete), ..Shared::default() });
        let thread = Arc::clone(&shared);
        std::thread::Builder::new().name("komaphone-world-view".into()).spawn(move || run(thread, before)).map_err(|e| e.to_string())?;
        Ok(Self { shared })
    }
    pub fn set_wakeup(&self, on_complete: WakeupCallback) {
        *self.shared.on_complete.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(on_complete);
        let has_result = lock(&self.shared).result.is_some();
        if has_result {
            wake_ui(&self.shared);
        }
    }
    pub fn has_wakeup(&self) -> bool {
        self.shared.on_complete.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
    }
    pub fn request(&self, key: Key, source: Arc<WorldState>) -> Result<(), String> {
        let mut mailbox = lock(&self.shared);
        mailbox.serial = mailbox.serial.checked_add(1).ok_or_else(|| "Shared view request limit reached".to_owned())?;
        mailbox.request = Some(Request { key, source });
        self.shared.wake.notify_one();
        Ok(())
    }
    pub fn invalidate(&self) {
        let mut mailbox = lock(&self.shared);
        mailbox.serial = mailbox.serial.saturating_add(1);
        mailbox.request = None;
        mailbox.pending_dirty = None;
    }
    pub fn take(&self) -> Option<Completed> {
        lock(&self.shared).result.take()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let mut mailbox = lock(&self.shared);
        mailbox.closed = true;
        mailbox.request = None;
        self.shared.wake.notify_one();
    }
}
fn run(shared: Arc<Shared>, mut before: impl FnMut(&Key)) {
    let mut cached: Option<(Key, WorldRenderer)> = None;
    loop {
        let (serial, request) = {
            let mut mailbox = lock(&shared);
            while mailbox.request.is_none() && !mailbox.closed {
                mailbox = shared.wake.wait(mailbox).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if mailbox.closed {
                return;
            }
            let Some(request) = mailbox.request.take() else { continue };
            (mailbox.serial, request)
        };
        before(&request.key);
        let (result, mut dirty) = prepare_incremental(&request, &mut cached);
        let mut stored = false;
        {
            let mut mailbox = lock(&shared);
            if mailbox.closed {
                return;
            }
            let store = mailbox.serial == serial || (result.is_ok() && mailbox.request.as_ref().is_some_and(|latest| request.key.may_show_before(&latest.key)));
            if store {
                if result.is_ok() {
                    if let Some((p_scope, p_dirty)) = mailbox.pending_dirty.take()
                        && p_scope == request.key.scope
                    {
                        dirty = merge_dirty_delta(p_dirty, dirty);
                    }
                    if let Some(prev) = mailbox.result.take()
                        && prev.key.scope == request.key.scope
                        && prev.result.is_ok()
                    {
                        dirty = merge_dirty_delta(prev.dirty, dirty);
                    }
                } else if let Some(prev) = mailbox.result.take()
                    && prev.key.scope == request.key.scope
                    && prev.result.is_ok()
                {
                    let merged = match mailbox.pending_dirty.take() {
                        Some((s, existing)) if s == request.key.scope => merge_dirty_delta(existing, prev.dirty),
                        _ => prev.dirty,
                    };
                    mailbox.pending_dirty = Some((request.key.scope.clone(), merged));
                }
                mailbox.result = Some(Completed { key: request.key, result, dirty });
                stored = true;
            } else if result.is_ok() && mailbox.request.as_ref().is_some_and(|latest| latest.key.scope == request.key.scope) {
                let merged = match mailbox.pending_dirty.take() {
                    Some((s, existing)) if s == request.key.scope => merge_dirty_delta(existing, dirty),
                    _ => dirty,
                };
                mailbox.pending_dirty = Some((request.key.scope, merged));
            }
        }
        if stored {
            wake_ui(&shared);
        }
    }
}

fn prepare_incremental(request: &Request, cached: &mut Option<(Key, WorldRenderer)>) -> (Result<WorldRenderer, String>, SceneDirtyDelta) {
    if request.source.canvas != request.key.scope.canvas {
        *cached = None;
        return (Err("Shared view source belongs to another canvas".into()), SceneDirtyDelta::full_all_layers());
    }
    // Check if we can incrementally advance/step an existing cached renderer in the exact same scope.
    let mut diverged_dirty: Option<SceneDirtyDelta> = None;
    if let Some((prev_key, prev_renderer)) = cached.as_mut()
        && prev_key.scope == request.key.scope
    {
        match (&prev_key.revision, &request.key.revision) {
            (Revision::Live { display: old_disp, pending: old_pending, .. }, Revision::Live { display: new_disp, .. })
                if request.source.revision == *new_disp
                    && *new_disp >= *old_disp
                    && *new_disp - *old_disp <= 64
                    && same_history_prefix(prev_renderer.world(), &request.source, *old_disp, *old_pending) =>
            {
                if *new_disp == *old_disp {
                    // Server ACK of an already-displayed optimistic revision with bit-identical
                    // history: skip full WorldRenderer rebuild and emit an empty delta so all
                    // per-layer GPU/CPU tiles stay 100% warm and valid!
                    *prev_key = request.key.clone();
                    return (Ok(prev_renderer.clone()), SceneDirtyDelta::default());
                }
                let delta_count = (*new_disp - *old_disp) as usize;
                if let Ok(events) = request.source.iter_events_after(*old_disp, delta_count)
                    && events.len() == delta_count
                {
                    let mut dirty = SceneDirtyDelta::default();
                    let mut ok = true;
                    for ev in events {
                        match prev_renderer.apply_accepted(ev) {
                            Ok(ev_delta) => dirty.merge(ev_delta),
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok && prev_renderer.world().revision == *new_disp {
                        *prev_key = request.key.clone();
                        return (Ok(prev_renderer.clone()), dirty);
                    }
                }
            }
            (Revision::Live { display: old_disp, .. }, Revision::Live { display: new_disp, .. })
                if request.source.revision == *new_disp && prev_renderer.world().revision == *old_disp =>
            {
                match prev_renderer.reconcile_diverged(&request.source) {
                    Ok(Some(rec_delta)) => {
                        *prev_key = request.key.clone();
                        return (Ok(prev_renderer.clone()), rec_delta);
                    }
                    Ok(None) => {
                        diverged_dirty = Some(compute_diverged_dirty_delta(prev_renderer.world(), &request.source));
                    }
                    Err(_) => {
                        diverged_dirty = Some(SceneDirtyDelta::full_all_layers());
                    }
                }
            }
            (Revision::Review { end: old_end, .. }, Revision::Review { end: new_end, position: new_pos })
                if old_end == new_end && *new_pos <= *new_end && *new_end <= request.source.revision =>
            {
                if let Ok(dirty) = prev_renderer.step_review_to(&request.source, *new_pos) {
                    *prev_key = request.key.clone();
                    return (Ok(prev_renderer.clone()), dirty);
                }
            }
            // RSUP-07: Exiting Review at identical head revision reuses the cached WorldRenderer
            // without a full WorldRenderer::new rebuild (ScopeKey review_end isolation remains intact
            // because install_with_dirty still triggers set_scope when review_end changes).
            (Revision::Review { position, .. }, Revision::Live { display, pending, .. })
                if request.source.revision == *display
                    && *position == *display
                    && same_history_prefix(prev_renderer.world(), &request.source, *display, *pending) =>
            {
                *prev_key = request.key.clone();
                return (Ok(prev_renderer.clone()), SceneDirtyDelta::full_all_layers());
            }
            // RSUP-07: Entering Review at identical head revision likewise reuses the cached Live WorldRenderer.
            (Revision::Live { display, pending, .. }, Revision::Review { end, position })
                if *position <= *end
                    && *end <= request.source.revision
                    && *position == *display
                    && same_history_prefix(prev_renderer.world(), &request.source, *position, *pending) =>
            {
                *prev_key = request.key.clone();
                return (Ok(prev_renderer.clone()), SceneDirtyDelta::full_all_layers());
            }
            _ => {}
        }
    }
    let result = prepare(request);
    match result {
        Ok(renderer) => {
            *cached = Some((request.key.clone(), renderer.clone()));
            let dirty = diverged_dirty.unwrap_or_else(SceneDirtyDelta::full_all_layers);
            (Ok(renderer), dirty)
        }
        Err(e) => {
            *cached = None;
            (Err(e), SceneDirtyDelta::full_all_layers())
        }
    }
}

fn inflated_media_rect(media: &MediaPlacement) -> photocraft_engine::scene::Result<WorldRect> {
    let rect = media_world_rect(media)?;
    let unit = coordinates::local_unit(media.anchor.depth)?;
    Ok(rect.expand(unit))
}

fn inflated_patch_rect(patch: &RasterPatch) -> photocraft_engine::scene::Result<WorldRect> {
    let rect = patch_world_rect(patch)?;
    let unit = coordinates::local_unit(patch.anchor.depth)?;
    Ok(rect.expand(unit))
}

fn event_dirty_layer_rect(ev: &AcceptedOp, old: &WorldState, new: &WorldState) -> Result<Option<(u8, WorldRect)>, ()> {
    match &ev.op.action {
        Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => stroke_world_rect(stroke).map(|r| Some((stroke.layer, r))).map_err(|_| ()),
        Edit::PlaceMedia { media } => inflated_media_rect(media).map(|r| Some((media.layer, r))).map_err(|_| ()),
        Edit::AddPatch { patch } => inflated_patch_rect(patch).map(|r| Some((patch.layer, r))).map_err(|_| ()),
        Edit::SetStrokeVisible { stroke, .. } => {
            let shared = old.strokes.get(stroke).or_else(|| new.strokes.get(stroke)).ok_or(())?;
            stroke_world_rect(&shared.stroke).map(|r| Some((shared.stroke.layer, r))).map_err(|_| ())
        }
        Edit::SetMediaVisible { media, .. } => {
            let shared = old.media.get(media).or_else(|| new.media.get(media)).ok_or(())?;
            inflated_media_rect(&shared.media).map(|r| Some((shared.media.layer, r))).map_err(|_| ())
        }
        Edit::SetPatchVisible { patch, .. } => {
            let shared = old.patches.get(patch).or_else(|| new.patches.get(patch)).ok_or(())?;
            inflated_patch_rect(&shared.patch).map(|r| Some((shared.patch.layer, r))).map_err(|_| ())
        }
        // TRL-07: layer metadata (opacity/blend/lock_alpha/order/name) is resolved live on the GPU
        // compositor and never invalidates isolated per-layer pixels!
        Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => Ok(None),
    }
}

/// Compute exact per-layer affected `SceneDirtyDelta` when `same_history_prefix` is false
/// (or a large jump occurred), walking events from `first_diverged_rev` across both `old` and
/// `new`. Coalesces individual layers to `full_layers` above `MAX_DELTA_RECTS_PER_LAYER` or
/// `full_all_layers()` if history cannot be walked boundedly.
pub(super) fn compute_diverged_dirty_delta(old: &WorldState, new: &WorldState) -> SceneDirtyDelta {
    if old.canvas != new.canvas || old.owner != new.owner || old.base_revision() != new.base_revision() {
        return SceneDirtyDelta::full_all_layers();
    }
    let base = old.base_revision();
    if old.revision < base || new.revision < base {
        return SceneDirtyDelta::full_all_layers();
    }
    let common_end = old.revision.min(new.revision);
    let mut first_diverged = common_end.saturating_add(1);
    let mut cursor = base;
    while cursor < common_end {
        let step = (common_end - cursor).min(MAX_EVENT_PAGE as u64) as usize;
        let (Ok(old_page), Ok(new_page)) = (old.iter_events_after(cursor, step), new.iter_events_after(cursor, step)) else {
            return SceneDirtyDelta::full_all_layers();
        };
        if old_page.len() != step || new_page.len() != step {
            return SceneDirtyDelta::full_all_layers();
        }
        let mut found = false;
        for (idx, (a, b)) in old_page.zip(new_page).enumerate() {
            if a.revision != b.revision || a.op.id != b.op.id {
                first_diverged = cursor.saturating_add(idx as u64 + 1);
                found = true;
                break;
            }
        }
        if found {
            break;
        }
        cursor = cursor.saturating_add(step as u64);
    }

    if first_diverged > old.revision && first_diverged > new.revision {
        if base == 0
            || (old.schema == new.schema
                && old.name == new.name
                && old.strokes.len() == new.strokes.len()
                && old.media.len() == new.media.len()
                && old.patches.len() == new.patches.len()
                && old.tours.len() == new.tours.len()
                && old.layers_revision == new.layers_revision
                && old.layer_order == new.layer_order
                && old.layers == new.layers
                && old.point_count() == new.point_count())
        {
            return SceneDirtyDelta::default();
        }
        return SceneDirtyDelta::full_all_layers();
    }

    let start_after = first_diverged.saturating_sub(1);
    let old_rem = old.revision.saturating_sub(start_after);
    let new_rem = new.revision.saturating_sub(start_after);
    if old_rem.saturating_add(new_rem) > MAX_DIVERGED_EVENT_WALK {
        return SceneDirtyDelta::full_all_layers();
    }

    let mut dirty = SceneDirtyDelta::default();
    let mut collect_tail = |state: &WorldState| -> bool {
        let mut pos = start_after;
        while pos < state.revision {
            let step = (state.revision - pos).min(MAX_EVENT_PAGE as u64) as usize;
            let Ok(page) = state.iter_events_after(pos, step) else {
                return false;
            };
            let page_len = page.len();
            if page_len != step || page_len == 0 {
                return false;
            }
            for ev in page {
                match event_dirty_layer_rect(ev, old, new) {
                    Ok(Some((layer, rect))) => dirty.push_rect(layer, rect),
                    Ok(None) => {}
                    Err(()) => return false,
                }
            }
            pos = pos.saturating_add(page_len as u64);
        }
        true
    };
    if !collect_tail(old) || !collect_tail(new) {
        return SceneDirtyDelta::full_all_layers();
    }
    dirty
}

/// Verify that `old` (at revision `rev`, with `old_pending` optimistic ops) and `new` share the
/// exact same history through `rev` so incremental apply or zero-dirty ACK reuse cannot mask a
/// reordered, conflicted, or checkpoint-rebased history.
pub(super) fn same_history_prefix(old: &WorldState, new: &WorldState, rev: u64, old_pending: usize) -> bool {
    if old.canvas != new.canvas || old.owner != new.owner || old.base_revision() != new.base_revision() || old.revision != rev || new.revision < rev {
        return false;
    }
    let base = old.base_revision();
    if rev == base {
        return old_pending == 0
            && old.schema == new.schema
            && old.name == new.name
            && old.strokes.len() == new.strokes.len()
            && old.media.len() == new.media.len()
            && old.patches.len() == new.patches.len()
            && old.tours.len() == new.tours.len()
            && old.layers_revision == new.layers_revision
            && old.layer_order == new.layer_order
            && old.layers == new.layers
            && old.point_count() == new.point_count();
    }
    // Conservatively rebuild if more than one bounded event page of pending ops existed.
    if old_pending >= 255 {
        return false;
    }
    let check_count = (old_pending as u64).saturating_add(1);
    let start = rev.saturating_sub(check_count).max(base);
    let Ok(count) = usize::try_from(rev.saturating_sub(start)) else {
        return false;
    };
    if count == 0 {
        return false;
    }
    let Ok(old_tail) = old.iter_events_after(start, count) else {
        return false;
    };
    let Ok(new_tail) = new.iter_events_after(start, count) else {
        return false;
    };
    old_tail.len() == count && new_tail.len() == count && old_tail.zip(new_tail).all(|(a, b)| a.revision == b.revision && a.op.id == b.op.id)
}

fn prepare(request: &Request) -> Result<WorldRenderer, String> {
    if request.source.canvas != request.key.scope.canvas {
        return Err("Shared view source belongs to another canvas".into());
    }
    match request.key.revision {
        Revision::Live { display, .. } => {
            if request.source.revision != display {
                return Err("Shared view revision mismatch".into());
            }
            WorldRenderer::new(&request.source).map_err(|e| e.to_string())
        }
        Revision::Review { end, position } => {
            if position > end || end > request.source.revision {
                return Err("Invalid fixed review projection".into());
            }
            if position == request.source.revision {
                return WorldRenderer::new(&request.source).map_err(|e| e.to_string());
            }
            let scene = request.source.replay_to(position).map_err(|e| e.to_string())?;
            WorldRenderer::new(&scene).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wakeup_tests {
    use super::*;
    use photocraft_engine::scene::{OwnerId, shared::DeviceId};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use std::time::Duration;

    #[test]
    fn preparation_worker_invokes_wakeup_without_holding_mailbox_lock() {
        let canvas = CanvasId::new(&"a".repeat(32)).unwrap();
        let owner = OwnerId::new(&"b".repeat(32)).unwrap();
        let device = DeviceId::new(&"c".repeat(32)).unwrap();
        let world = Arc::new(WorldState::new(canvas, owner, "Wakeup prep".into()).unwrap());
        let wakes = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::sync_channel::<()>(8);
        let wakes_cb = Arc::clone(&wakes);
        let worker = Worker::start_with_wakeup(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::Relaxed);
            let _ = tx.try_send(());
        }))
        .unwrap();
        assert!(worker.has_wakeup());
        let req_key = Key {
            scope: Scope { activation: 1, account: Account { endpoint: "https://example.invalid".into(), profile: owner, device }, canvas },
            revision: Revision::Live { canonical: 0, display: 0, pending: 0 },
        };
        worker.request(req_key.clone(), world).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).expect("Presentation::worker must invoke wakeup on completion");
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        let completed = worker.take().expect("completed result must already be stored before wakeup fires");
        assert_eq!(completed.key, req_key);
        assert!(completed.result.is_ok());
    }
}

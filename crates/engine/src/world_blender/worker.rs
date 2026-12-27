use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex},
};

use photocraft_paint::{BrushSettings, SmudgeSettings, StrokePoint};
use photocraft_scene::Viewport;
use photocraft_scene::shared::media::MediaFrame;

use super::{BlenderCaptureSpec, FinishedBlendPatch, LiveBlendSnapshot, WorldBlenderSession, error};
use crate::Result;
use crate::world_tiles::WorldSceneIndex;

const MAX_PENDING_POINTS: usize = 4096;

/// Thread-safe asset resolver callback passed to [`AsyncWorldBlender::start`].
pub type BlenderAssetResolver = Arc<dyn Fn(&MediaFrame) -> Result<Vec<u8>> + Send + Sync>;

/// Snapshot request starting a bounded background blender capture + stroke worker.
pub struct AsyncBlenderRequest {
    pub index: Arc<WorldSceneIndex>,
    pub view: Viewport,
    pub pixels_per_point: f32,
    pub layer: u8,
    pub hidden_layers: u8,
    pub elapsed_ms: u64,
    pub brush: BrushSettings,
    pub smudge: SmudgeSettings,
    pub fg_color: [f32; 4],
    pub resolve_asset: BlenderAssetResolver,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AsyncBlenderStatus {
    Initializing,
    Ready,
    Finishing,
    Finished,
    Failed(String),
    Cancelled,
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use super::{
        AsyncBlenderRequest, AsyncBlenderStatus, BlenderCaptureSpec, Condvar, FinishedBlendPatch, LiveBlendSnapshot, MAX_PENDING_POINTS, Mutex, SmudgeSettings,
        StrokePoint, VecDeque, WorldBlenderSession, error,
    };
    use crate::Result;
    use crate::world_media::WorldRenderer;
    use photocraft_paint::BrushSettings;
    use photocraft_scene::shared::media::MediaFrame;
    use photocraft_scene::shared::{LAYER_COUNT, PatchId};
    use photocraft_scene::spatial::WorldRect;
    use photocraft_scene::{CanvasId, OwnerId};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::JoinHandle;

    struct WorkerMailbox {
        status: AsyncBlenderStatus,
        pending_points: VecDeque<StrokePoint>,
        latest_snapshot: Option<Arc<LiveBlendSnapshot>>,
        error: Option<String>,
        finish_req: Option<(PatchId, CanvasId, OwnerId)>,
        finish_result: Option<Result<Option<FinishedBlendPatch>>>,
        cancelled: bool,
    }

    struct Shared {
        mailbox: Mutex<WorkerMailbox>,
        wake: Condvar,
        done: Condvar,
        ui_wakeup: photocraft_room_client::WakeupNotifier,
    }

    fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, WorkerMailbox> {
        shared.mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    enum WorkerStartSource {
        Scene(AsyncBlenderRequest),
        Buffers {
            layer: u8,
            target_premul: Vec<[f32; 4]>,
            sample_premul: Option<Vec<[f32; 4]>>,
            brush: BrushSettings,
            smudge: SmudgeSettings,
            fg_color: [f32; 4],
        },
    }

    /// Bounded background blender capture, dab execution, and PNG/SHA-256 worker.
    pub struct AsyncWorldBlender {
        layer: u8,
        spec: BlenderCaptureSpec,
        shared: Arc<Shared>,
        last_polled_rev: AtomicU64,
        thread: Option<JoinHandle<()>>,
    }

    impl AsyncWorldBlender {
        pub fn start(req: AsyncBlenderRequest) -> Result<Self> {
            if usize::from(req.layer) >= LAYER_COUNT {
                return Err(error("Layer index must be between 0 and 7"));
            }
            let spec = BlenderCaptureSpec::from_viewport(&req.view, req.pixels_per_point)?;
            let layer = req.layer;
            Self::spawn_with(layer, spec, WorkerStartSource::Scene(req))
        }

        pub fn start_with_buffers(
            layer: u8,
            spec: BlenderCaptureSpec,
            target_premul: Vec<[f32; 4]>,
            sample_premul: Option<Vec<[f32; 4]>>,
            brush: &BrushSettings,
            smudge: SmudgeSettings,
            fg_color: [f32; 4],
        ) -> Result<Self> {
            if usize::from(layer) >= LAYER_COUNT {
                return Err(error("Layer index must be between 0 and 7"));
            }
            let expected = (spec.pixel_w as usize).checked_mul(spec.pixel_h as usize).ok_or_else(|| error("Blender capture pixel count overflow"))?;
            if target_premul.len() != expected {
                return Err(error("Blender initial buffer length does not match dimensions"));
            }
            if sample_premul.as_ref().is_some_and(|s| s.len() != expected) {
                return Err(error("Blender sample_source length does not match dimensions"));
            }
            Self::spawn_with(layer, spec, WorkerStartSource::Buffers { layer, target_premul, sample_premul, brush: brush.clone(), smudge, fg_color })
        }

        fn spawn_with(layer: u8, spec: BlenderCaptureSpec, source: WorkerStartSource) -> Result<Self> {
            let shared = Arc::new(Shared {
                mailbox: Mutex::new(WorkerMailbox {
                    status: AsyncBlenderStatus::Initializing,
                    pending_points: VecDeque::new(),
                    latest_snapshot: None,
                    error: None,
                    finish_req: None,
                    finish_result: None,
                    cancelled: false,
                }),
                wake: Condvar::new(),
                done: Condvar::new(),
                ui_wakeup: photocraft_room_client::WakeupNotifier::default(),
            });
            let worker_shared = Arc::clone(&shared);
            let worker_spec = spec.clone();
            let thread = std::thread::Builder::new()
                .name("komaphone-blender".into())
                .spawn(move || run_worker(worker_shared, worker_spec, source))
                .map_err(|e| error(format!("Failed to start blender worker: {e}")))?;
            Ok(Self { layer, spec, shared, last_polled_rev: AtomicU64::new(0), thread: Some(thread) })
        }

        pub fn layer(&self) -> u8 {
            self.layer
        }

        pub fn set_wakeup(&self, wakeup: Arc<dyn Fn() + Send + Sync>) {
            self.shared.ui_wakeup.set(Some(wakeup));
            let has_ready = {
                let mailbox = lock(&self.shared);
                mailbox.latest_snapshot.is_some() || mailbox.error.is_some() || mailbox.finish_result.is_some()
            };
            if has_ready {
                self.shared.ui_wakeup.wake();
            }
        }

        pub fn capture_spec(&self) -> &BlenderCaptureSpec {
            &self.spec
        }

        pub fn push_screen_points(&self, points: &[StrokePoint]) -> bool {
            if points.is_empty() {
                return true;
            }
            let mut mailbox = lock(&self.shared);
            if mailbox.cancelled || mailbox.finish_req.is_some() || matches!(mailbox.status, AsyncBlenderStatus::Failed(_) | AsyncBlenderStatus::Finished) {
                return false;
            }
            for &pt in points {
                if mailbox.pending_points.len() >= MAX_PENDING_POINTS {
                    let drop_n = mailbox.pending_points.len().saturating_sub(MAX_PENDING_POINTS.saturating_sub(1));
                    mailbox.pending_points.drain(..drop_n);
                }
                mailbox.pending_points.push_back(pt);
            }
            self.shared.wake.notify_one();
            true
        }

        pub fn poll_latest_preview(&self) -> Option<Arc<LiveBlendSnapshot>> {
            let snap = lock(&self.shared).latest_snapshot.clone()?;
            let prev = self.last_polled_rev.load(Ordering::Relaxed);
            if snap.rev > prev {
                self.last_polled_rev.store(snap.rev, Ordering::Relaxed);
                Some(snap)
            } else {
                None
            }
        }

        pub fn latest_preview(&self) -> Option<Arc<LiveBlendSnapshot>> {
            lock(&self.shared).latest_snapshot.clone()
        }

        pub fn status(&self) -> AsyncBlenderStatus {
            lock(&self.shared).status.clone()
        }

        pub fn take_error(&self) -> Option<String> {
            lock(&self.shared).error.take()
        }

        pub fn request_finish(&self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<()> {
            let mut mailbox = lock(&self.shared);
            if mailbox.cancelled {
                return Err(error("Blender session cancelled"));
            }
            if let Some(msg) = &mailbox.error {
                return Err(error(msg.clone()));
            }
            if mailbox.finish_req.is_none() {
                mailbox.finish_req = Some((id, canvas, owner));
                if matches!(mailbox.status, AsyncBlenderStatus::Ready) {
                    mailbox.status = AsyncBlenderStatus::Finishing;
                }
                self.shared.wake.notify_one();
            }
            Ok(())
        }

        pub fn poll_finish(&self) -> Option<Result<Option<FinishedBlendPatch>>> {
            lock(&self.shared).finish_result.take()
        }

        pub fn finish(mut self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<Option<FinishedBlendPatch>> {
            self.request_finish(id, canvas, owner)?;
            let res = {
                let mut mailbox = lock(&self.shared);
                while mailbox.finish_result.is_none() && !mailbox.cancelled {
                    mailbox = self.shared.done.wait(mailbox).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                mailbox.finish_result.take().unwrap_or_else(|| Err(error("Blender worker terminated without result")))
            };
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            res
        }

        pub fn cancel(&self) {
            let mut mailbox = lock(&self.shared);
            mailbox.cancelled = true;
            mailbox.pending_points.clear();
            mailbox.status = AsyncBlenderStatus::Cancelled;
            self.shared.wake.notify_one();
            self.shared.done.notify_all();
        }
    }

    impl Drop for AsyncWorldBlender {
        fn drop(&mut self) {
            self.cancel();
            // Detach worker thread when dropped without finish so UI thread drop is never blocked
            // waiting on an in-flight capture render.
            let _ = self.thread.take();
        }
    }

    fn init_session(spec: BlenderCaptureSpec, source: WorkerStartSource) -> Result<WorldBlenderSession> {
        match source {
            WorkerStartSource::Scene(req) => {
                let lock_alpha = req.index.world().layers.get(usize::from(req.layer)).is_some_and(|l| l.lock_alpha);
                let mut renderer = WorldRenderer::from_index(req.index);
                let mut resolve = |frame: &MediaFrame| -> Result<Vec<u8>> { (req.resolve_asset)(frame) };
                let target_premul = renderer.render_capture_premul(&spec.capture_view, req.elapsed_ms, 1u8 << req.layer, false, false, &mut resolve)?;
                let sample_premul = if req.smudge.sample_all_layers {
                    Some(renderer.render_capture_premul(&spec.capture_view, req.elapsed_ms, !req.hidden_layers, false, true, &mut resolve)?)
                } else {
                    None
                };
                Ok(WorldBlenderSession::new_hidpi(req.layer, spec, target_premul, sample_premul, &req.brush, req.smudge, req.fg_color)?
                    .with_lock_alpha(lock_alpha))
            }
            WorkerStartSource::Buffers { layer, target_premul, sample_premul, brush, smudge, fg_color } => {
                WorldBlenderSession::new_hidpi(layer, spec, target_premul, sample_premul, &brush, smudge, fg_color)
            }
        }
    }

    fn run_worker(shared: Arc<Shared>, spec: BlenderCaptureSpec, source: WorkerStartSource) {
        let mut session = match init_session(spec, source) {
            Ok(s) => s,
            Err(e) => {
                let msg = e.to_string();
                {
                    let mut mailbox = lock(&shared);
                    mailbox.error = Some(msg.clone());
                    mailbox.status = AsyncBlenderStatus::Failed(msg.clone());
                    if mailbox.finish_req.is_some() && mailbox.finish_result.is_none() {
                        mailbox.finish_result = Some(Err(error(msg)));
                    }
                    shared.done.notify_all();
                }
                shared.ui_wakeup.wake();
                return;
            }
        };

        let initialized_cancelled = {
            let mut mailbox = lock(&shared);
            if mailbox.cancelled {
                shared.done.notify_all();
                true
            } else {
                if mailbox.finish_req.is_some() {
                    mailbox.status = AsyncBlenderStatus::Finishing;
                } else {
                    mailbox.status = AsyncBlenderStatus::Ready;
                }
                false
            }
        };
        if initialized_cancelled {
            return;
        }
        shared.ui_wakeup.wake();

        let mut rev = 0u64;
        let mut total_dirty: Option<WorldRect> = None;
        let mut dirty_stamps: Vec<(WorldRect, u64)> = Vec::new();
        let mut batch = Vec::with_capacity(64);

        loop {
            let finish_req = {
                let mut mailbox = lock(&shared);
                while mailbox.pending_points.is_empty() && mailbox.finish_req.is_none() && !mailbox.cancelled {
                    mailbox = shared.wake.wait(mailbox).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if mailbox.cancelled {
                    shared.done.notify_all();
                    return;
                }
                batch.clear();
                batch.extend(mailbox.pending_points.drain(..));
                if batch.is_empty() { mailbox.finish_req } else { None }
            };

            if !batch.is_empty() {
                if let Some(dirty) = session.push_screen_points(&batch) {
                    rev = rev.saturating_add(1);
                    total_dirty = Some(match total_dirty {
                        Some(existing) => existing.union(&dirty),
                        None => dirty,
                    });
                    if dirty_stamps.len() >= 128 {
                        if let Some(total) = total_dirty {
                            dirty_stamps.clear();
                            dirty_stamps.push((total, rev));
                        }
                    } else {
                        dirty_stamps.push((dirty, rev));
                    }
                    if let Some(snapshot) = session.live_preview_snapshot(rev, total_dirty, dirty_stamps.clone()) {
                        let published = {
                            let mut mailbox = lock(&shared);
                            if mailbox.cancelled {
                                shared.done.notify_all();
                                return;
                            }
                            mailbox.latest_snapshot = Some(Arc::new(snapshot));
                            true
                        };
                        if published {
                            shared.ui_wakeup.wake();
                        }
                    }
                }
                continue;
            }

            if let Some((id, canvas, owner)) = finish_req {
                let result = session.finish_with_decoded(id, canvas, owner);
                {
                    let mut mailbox = lock(&shared);
                    match &result {
                        Ok(_) => mailbox.status = AsyncBlenderStatus::Finished,
                        Err(e) => {
                            let msg = e.to_string();
                            mailbox.error = Some(msg.clone());
                            mailbox.status = AsyncBlenderStatus::Failed(msg);
                        }
                    }
                    mailbox.finish_result = Some(result);
                    shared.done.notify_all();
                }
                shared.ui_wakeup.wake();
                return;
            }
        }
    }

    #[cfg(test)]
    mod wakeup_tests {
        use super::*;
        use photocraft_scene::{Viewport, coordinates};
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        #[test]
        fn set_wakeup_fires_immediately_without_holding_mailbox_when_result_already_published() {
            let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
            let owner = OwnerId::new(&"2".repeat(32)).unwrap();
            let patch_id = PatchId::new(&"3".repeat(32)).unwrap();
            let view = Viewport { camera: coordinates::home(canvas), width: 64, height: 64 };
            let spec = BlenderCaptureSpec::from_viewport(&view, 1.0).unwrap();
            let pixels = vec![[0.5, 0.2, 0.1, 1.0]; (spec.pixel_w as usize) * (spec.pixel_h as usize)];
            let brush = BrushSettings::default();
            let smudge = SmudgeSettings::default();

            // Start blender with NO wakeup installed yet, push a stroke and finish it BEFORE `set_wakeup`.
            let blender = AsyncWorldBlender::start_with_buffers(0, spec, pixels, None, &brush, smudge, [1.0, 0.0, 0.0, 1.0]).unwrap();
            assert!(blender.push_screen_points(&[StrokePoint::new(10.0, 10.0, 1.0), StrokePoint::new(20.0, 20.0, 1.0)]));
            blender.request_finish(patch_id, canvas, owner).unwrap();

            // Wait until the worker finishes publishing `finish_result` while `ui_wakeup` is still None.
            let deadline = Instant::now() + Duration::from_secs(5);
            while blender.status() != AsyncBlenderStatus::Finished {
                assert!(Instant::now() < deadline, "blender worker did not finish in time: {:?}", blender.status());
                std::thread::sleep(Duration::from_millis(5));
            }

            // Installing `set_wakeup` must immediately fire for the pre-published `finish_result`,
            // and re-acquiring `shared.mailbox` inside the callback proves no lock is held during wake.
            let wakes = Arc::new(AtomicUsize::new(0));
            let wakes_cb = Arc::clone(&wakes);
            let shared_cb = Arc::clone(&blender.shared);
            blender.set_wakeup(Arc::new(move || {
                let guard = lock(&shared_cb);
                assert!(guard.finish_result.is_some());
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }));
            assert_eq!(wakes.load(Ordering::Relaxed), 1, "set_wakeup must immediately wake UI when finish_result is already ready");
            let finished = blender.poll_finish().expect("finish_result must still be available to drain").unwrap();
            assert!(finished.is_some());
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use super::{
        AsyncBlenderRequest, AsyncBlenderStatus, BlenderCaptureSpec, FinishedBlendPatch, LiveBlendSnapshot, MAX_PENDING_POINTS, SmudgeSettings, StrokePoint,
        WorldBlenderSession, error,
    };
    use crate::Result;
    use photocraft_paint::BrushSettings;
    use photocraft_scene::shared::PatchId;
    use photocraft_scene::spatial::WorldRect;
    use photocraft_scene::{CanvasId, OwnerId};
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    /// Synchronous bounded fallback of [`AsyncWorldBlender`] for `wasm32-unknown-unknown`.
    pub struct AsyncWorldBlender {
        layer: u8,
        spec: BlenderCaptureSpec,
        session: RefCell<Option<WorldBlenderSession>>,
        status: RefCell<AsyncBlenderStatus>,
        rev: Cell<u64>,
        last_polled_rev: Cell<u64>,
        total_dirty: RefCell<Option<WorldRect>>,
        dirty_stamps: RefCell<Vec<(WorldRect, u64)>>,
        latest_snapshot: RefCell<Option<Arc<LiveBlendSnapshot>>>,
        finish_result: RefCell<Option<Result<Option<FinishedBlendPatch>>>>,
        error: RefCell<Option<String>>,
    }

    impl AsyncWorldBlender {
        pub fn start(req: AsyncBlenderRequest) -> Result<Self> {
            let _ = req;
            Err(error("Shared canvas blender capture requires the native app"))
        }

        pub fn start_with_buffers(
            layer: u8,
            spec: BlenderCaptureSpec,
            target_premul: Vec<[f32; 4]>,
            sample_premul: Option<Vec<[f32; 4]>>,
            brush: &BrushSettings,
            smudge: SmudgeSettings,
            fg_color: [f32; 4],
        ) -> Result<Self> {
            let session = WorldBlenderSession::new_hidpi(layer, spec.clone(), target_premul, sample_premul, brush, smudge, fg_color)?;
            Ok(Self {
                layer,
                spec,
                session: RefCell::new(Some(session)),
                status: RefCell::new(AsyncBlenderStatus::Ready),
                rev: Cell::new(0),
                last_polled_rev: Cell::new(0),
                total_dirty: RefCell::new(None),
                dirty_stamps: RefCell::new(Vec::new()),
                latest_snapshot: RefCell::new(None),
                finish_result: RefCell::new(None),
                error: RefCell::new(None),
            })
        }

        pub fn layer(&self) -> u8 {
            self.layer
        }

        pub fn set_wakeup(&self, _wakeup: Arc<dyn Fn() + Send + Sync>) {}

        pub fn capture_spec(&self) -> &BlenderCaptureSpec {
            &self.spec
        }

        pub fn push_screen_points(&self, points: &[StrokePoint]) -> bool {
            let mut guard = self.session.borrow_mut();
            let Some(session) = guard.as_mut() else {
                return false;
            };
            if points.is_empty() {
                return true;
            }
            let bounded = if points.len() > MAX_PENDING_POINTS { &points[points.len() - MAX_PENDING_POINTS..] } else { points };
            if let Some(dirty) = session.push_screen_points(bounded) {
                let next_rev = self.rev.get().saturating_add(1);
                self.rev.set(next_rev);
                let total = {
                    let mut td = self.total_dirty.borrow_mut();
                    let next = match *td {
                        Some(existing) => existing.union(&dirty),
                        None => dirty,
                    };
                    *td = Some(next);
                    next
                };
                let stamps = {
                    let mut st = self.dirty_stamps.borrow_mut();
                    if st.len() >= 128 {
                        st.clear();
                        st.push((total, next_rev));
                    } else {
                        st.push((dirty, next_rev));
                    }
                    st.clone()
                };
                if let Some(snap) = session.live_preview_snapshot(next_rev, Some(total), stamps) {
                    *self.latest_snapshot.borrow_mut() = Some(Arc::new(snap));
                }
            }
            true
        }

        pub fn poll_latest_preview(&self) -> Option<Arc<LiveBlendSnapshot>> {
            let snap = self.latest_snapshot.borrow().clone()?;
            let prev = self.last_polled_rev.get();
            if snap.rev > prev {
                self.last_polled_rev.set(snap.rev);
                Some(snap)
            } else {
                None
            }
        }

        pub fn latest_preview(&self) -> Option<Arc<LiveBlendSnapshot>> {
            self.latest_snapshot.borrow().clone()
        }

        pub fn status(&self) -> AsyncBlenderStatus {
            self.status.borrow().clone()
        }

        pub fn take_error(&self) -> Option<String> {
            self.error.borrow_mut().take()
        }

        pub fn request_finish(&self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<()> {
            let Some(session) = self.session.borrow_mut().take() else {
                return Err(error("Blender session already finished or cancelled"));
            };
            let res = session.finish_with_decoded(id, canvas, owner);
            match &res {
                Ok(_) => *self.status.borrow_mut() = AsyncBlenderStatus::Finished,
                Err(e) => {
                    let msg = e.to_string();
                    *self.error.borrow_mut() = Some(msg.clone());
                    *self.status.borrow_mut() = AsyncBlenderStatus::Failed(msg);
                }
            }
            *self.finish_result.borrow_mut() = Some(res);
            Ok(())
        }

        pub fn poll_finish(&self) -> Option<Result<Option<FinishedBlendPatch>>> {
            self.finish_result.borrow_mut().take()
        }

        pub fn finish(self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<Option<FinishedBlendPatch>> {
            self.request_finish(id, canvas, owner)?;
            self.poll_finish().unwrap_or_else(|| Err(error("Blender session finished without result")))
        }

        pub fn cancel(&self) {
            *self.session.borrow_mut() = None;
            *self.status.borrow_mut() = AsyncBlenderStatus::Cancelled;
        }
    }
}

pub use imp::AsyncWorldBlender;

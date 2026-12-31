use super::{Thumbnail, error};
use crate::{Result, world_media};
use photocraft_room_client::{Transport, world_queue::WorldScope, world_worker::WorldAccess};
use photocraft_scene::{CanvasId, Viewport, shared::WorldState, world_protocol::CanvasSummary};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const WIDTH: u32 = 160;
const HEIGHT: u32 = 100;
const CACHE_SCHEMA: u32 = 3;
const MEMORY_ITEMS: usize = 32;
const JOBS: usize = 8;
const DISK_ITEMS: usize = 256;
const DISK_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CACHE_FILE: u64 = 512 * 1024;
const MEDIA_BYTES: u64 = 32 * 1024 * 1024;
const OBSERVE_DEBOUNCE: Duration = Duration::from_millis(750);
const MAX_LOCAL_STREAK: u8 = 2;
const MAX_FRAME_SCAN: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    scope: WorldScope,
    info: CanvasSummary,
}
impl Key {
    fn id(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self).map_err(error)?)))
    }
}
enum JobSource {
    Shared(WorldAccess),
    Local { root: PathBuf },
}
struct Job {
    key: Key,
    generation: u64,
    job_source: JobSource,
    source: Option<Arc<WorldState>>,
    disk_checked: bool,
}
struct Completed {
    key: Key,
    generation: u64,
    has_visible_ink: bool,
    result: std::result::Result<Thumbnail, String>,
}
#[derive(Default)]
struct Mailbox {
    generation: u64,
    allowed: BTreeMap<CanvasId, Key>,
    requests: VecDeque<Job>,
    in_flight: Option<(CanvasId, u64, u64, bool)>,
    completed: VecDeque<Completed>,
    closed: bool,
}
type ScopeCanvasKey = (String, photocraft_scene::OwnerId, photocraft_scene::shared::DeviceId, CanvasId);
fn scope_canvas_key(scope: &WorldScope, canvas: CanvasId) -> ScopeCanvasKey {
    (scope.endpoint.clone(), scope.profile, scope.device, canvas)
}
#[derive(Clone)]
struct DiskEntry {
    key: Key,
    path: PathBuf,
}
#[derive(Default)]
struct DiskIndex {
    scanned_root: Option<PathBuf>,
    known_paths: BTreeSet<PathBuf>,
    latest_by_canvas: BTreeMap<ScopeCanvasKey, DiskEntry>,
}
impl DiskIndex {
    fn record(&mut self, key: Key, path: PathBuf) -> Option<PathBuf> {
        self.known_paths.insert(path.clone());
        let map_key = scope_canvas_key(&key.scope, key.info.canvas);
        let replace = self
            .latest_by_canvas
            .get(&map_key)
            .is_none_or(|existing| (key.info.epoch, key.info.revision) >= (existing.key.info.epoch, existing.key.info.revision));
        if replace { self.latest_by_canvas.insert(map_key, DiskEntry { key, path: path.clone() }).map(|old| old.path).filter(|old| *old != path) } else { None }
    }
    fn evict_path(&mut self, path: &Path) {
        self.known_paths.remove(path);
        self.latest_by_canvas.retain(|_, entry| entry.path != path);
    }
    fn scan_new_files(&mut self, root: &Path) {
        if self.scanned_root.as_deref() != Some(root) {
            self.known_paths.clear();
            self.latest_by_canvas.clear();
            self.scanned_root = Some(root.to_path_buf());
        }
        let Ok(entries) = std::fs::read_dir(root) else { return };
        for (count, entry) in entries.enumerate() {
            if count >= 1024 {
                break;
            }
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.strip_suffix(".thumb").is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
                continue;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            if self.known_paths.contains(&path) {
                continue;
            }
            self.known_paths.insert(path.clone());
            match read_cache_meta(&path) {
                Ok(Some(key)) => {
                    let _ = self.record(key, path);
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = std::fs::remove_file(&path);
                    self.evict_path(&path);
                }
            }
        }
    }
}
#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    wake: Condvar,
    disk_index: Mutex<DiskIndex>,
    ui_wakeup: photocraft_room_client::WakeupNotifier,
}
fn lock(shared: &Shared) -> MutexGuard<'_, Mailbox> {
    shared.mailbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn lock_disk(shared: &Shared) -> MutexGuard<'_, DiskIndex> {
    shared.disk_index.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn canonicalize_cache_root(root: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(root).map_err(error)?;
    std::fs::canonicalize(root).map_err(error)
}
fn current(shared: &Shared, key: &Key, generation: u64) -> bool {
    let state = lock(shared);
    !state.closed && state.generation == generation && state.allowed.get(&key.info.canvas).is_some_and(|allowed| same_grant(key, allowed))
}
struct Worker {
    shared: Arc<Shared>,
}
impl Worker {
    #[cfg(test)]
    fn start(path: PathBuf, certificate: Option<Vec<u8>>) -> Result<Self> {
        Self::start_with_wakeup(path, certificate, photocraft_room_client::WakeupNotifier::default())
    }
    fn start_with_wakeup(path: PathBuf, certificate: Option<Vec<u8>>, ui_wakeup: photocraft_room_client::WakeupNotifier) -> Result<Self> {
        let shared = Arc::new(Shared { ui_wakeup, ..Shared::default() });
        let thread = Arc::clone(&shared);
        std::thread::Builder::new().name("komaphone-world-thumbnails".into()).spawn(move || work(thread, path, certificate)).map_err(error)?;
        Ok(Self { shared })
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = lock(&self.shared);
        state.closed = true;
        state.requests.clear();
        self.shared.wake.notify_one();
    }
}
#[derive(Clone, Default)]
enum SourceMode {
    #[default]
    Shared,
    Local {
        root: PathBuf,
        scope: WorldScope,
    },
}
#[derive(Default)]
pub(super) struct State {
    worker: Option<Worker>,
    access: Option<WorldAccess>,
    source_mode: SourceMode,
    catalog: BTreeMap<CanvasId, Key>,
    memory: BTreeMap<CanvasId, (Key, Arc<Thumbnail>)>,
    lru: VecDeque<CanvasId>,
    pending: BTreeMap<CanvasId, Key>,
    failures: BTreeMap<CanvasId, (Instant, String)>,
    last_observe_at: BTreeMap<CanvasId, Instant>,
    debounced: BTreeMap<CanvasId, Option<Arc<WorldState>>>,
    active_canvas: Option<CanvasId>,
    wakeup: photocraft_room_client::WakeupNotifier,
}
fn same_grant(stored: &Key, current: &Key) -> bool {
    stored.scope == current.scope
        && stored.info.canvas == current.info.canvas
        && stored.info.owner == current.info.owner
        && stored.info.epoch == current.info.epoch
        && stored.info.initial_name == current.info.initial_name
        && stored.info.import_origin == current.info.import_origin
        && stored.info.revision <= current.info.revision
}
fn same_local_revision(stored: &Key, current: &Key) -> bool {
    same_grant(stored, current) && stored.info.revision == current.info.revision
}
fn is_blank_thumbnail(thumb: &Thumbnail) -> bool {
    thumb.rgba.as_chunks::<4>().0.iter().all(|&px| px == [255, 255, 255, 255])
}

impl State {
    pub fn is_started(&self) -> bool {
        self.worker.is_some()
    }
    pub fn start(&mut self, path: PathBuf, certificate: Option<Vec<u8>>) -> Result<()> {
        if self.worker.is_some() {
            return Err(error("Canvas thumbnails already configured"));
        }
        let canonical = canonicalize_cache_root(&path)?;
        self.worker = Some(Worker::start_with_wakeup(canonical, certificate, self.wakeup.clone())?);
        Ok(())
    }
    pub fn set_wakeup(&self, wakeup: photocraft_room_client::WakeupCallback) {
        self.wakeup.set(Some(wakeup));
    }
    pub fn next_debounce_remaining(&self) -> Option<Duration> {
        let mut earliest: Option<Duration> = None;
        for canvas in self.debounced.keys() {
            if self.pending.contains_key(canvas) {
                continue;
            }
            let rem = self
                .last_observe_at
                .get(canvas)
                .map_or(Duration::from_millis(1), |at| OBSERVE_DEBOUNCE.saturating_sub(at.elapsed()).max(Duration::from_millis(1)));
            earliest = Some(earliest.map_or(rem, |prev| prev.min(rem)));
        }
        earliest
    }
    /// Clears all presentation and cancels work. The separately managed opaque
    /// credential handoff survives the Session event's presentation reset.
    pub fn reset(&mut self) {
        self.catalog.clear();
        self.memory.clear();
        self.lru.clear();
        self.pending.clear();
        self.failures.clear();
        self.last_observe_at.clear();
        self.debounced.clear();
        self.active_canvas = None;
        if let Some(worker) = &self.worker {
            let mut state = lock(&worker.shared);
            state.generation = state.generation.saturating_add(1);
            state.allowed.clear();
            state.requests.clear();
            state.completed.clear();
        }
    }
    pub fn access(&mut self, access: Option<&WorldAccess>) {
        if matches!(self.source_mode, SourceMode::Shared) && self.access.as_ref().map(WorldAccess::scope) != access.map(WorldAccess::scope) {
            self.reset();
        }
        self.access = access.map(WorldAccess::copy_for_worker);
    }
    pub fn set_local(&mut self, root: PathBuf, scope: WorldScope) {
        let same = matches!(&self.source_mode, SourceMode::Local { root: r, scope: s } if *r == root && *s == scope);
        if !same {
            self.source_mode = SourceMode::Local { root, scope };
            self.reset();
        }
    }
    pub fn set_shared(&mut self) {
        if !matches!(self.source_mode, SourceMode::Shared) {
            self.source_mode = SourceMode::Shared;
            self.reset();
        }
    }
    fn job_source(&self) -> Option<JobSource> {
        match &self.source_mode {
            SourceMode::Shared => self.access.as_ref().map(|a| JobSource::Shared(a.copy_for_worker())),
            SourceMode::Local { root, .. } => Some(JobSource::Local { root: root.clone() }),
        }
    }
    fn reconcile(&mut self) {
        self.memory.retain(|canvas, (key, _)| self.catalog.get(canvas).is_some_and(|cur| same_grant(key, cur)));
        self.pending.retain(|canvas, key| self.catalog.get(canvas).is_some_and(|cur| same_grant(key, cur)));
        self.failures.retain(|canvas, _| self.catalog.contains_key(canvas));
        self.last_observe_at.retain(|canvas, _| self.catalog.contains_key(canvas));
        self.debounced.retain(|canvas, _| self.catalog.contains_key(canvas));
        self.lru.retain(|canvas| self.memory.contains_key(canvas));
        if let Some(worker) = &self.worker {
            let mut state = lock(&worker.shared);
            state.allowed.clone_from(&self.catalog);
            state.requests.retain(|job| self.catalog.get(&job.key.info.canvas).is_some_and(|cur| same_grant(&job.key, cur)));
            state.completed.retain(|job| self.catalog.get(&job.key.info.canvas).is_some_and(|cur| same_grant(&job.key, cur)));
            worker.shared.wake.notify_one();
        }
    }
    pub fn catalog(&mut self, items: &[CanvasSummary]) {
        let previous = self.catalog.clone();
        self.catalog = match &self.source_mode {
            SourceMode::Shared => {
                let Some(access) = &self.access else {
                    self.reset();
                    return;
                };
                items.iter().take(16_384).map(|info| (info.canvas, Key { scope: access.scope().clone(), info: info.clone() })).collect()
            }
            SourceMode::Local { scope, .. } => items.iter().map(|info| (info.canvas, Key { scope: scope.clone(), info: info.clone() })).collect(),
        };
        for (canvas, key) in &self.catalog {
            if previous.get(canvas).is_some_and(|old| old.info.revision < key.info.revision) {
                self.failures.remove(canvas);
            }
        }
        self.reconcile();
    }
    pub fn observe(&mut self, info: &CanvasSummary, source: Option<Arc<WorldState>>) {
        if let Some(prev) = self.active_canvas
            && prev != info.canvas
        {
            self.flush(prev);
        }
        self.active_canvas = Some(info.canvas);
        if let Some(key) = self.catalog.get_mut(&info.canvas)
            && key.info.epoch == info.epoch
            && key.info.revision < info.revision
            && key.info.owner == info.owner
        {
            key.info = info.clone();
            let key = key.clone();
            self.failures.remove(&info.canvas);
            let now = Instant::now();
            let in_burst = self.pending.contains_key(&info.canvas) || self.last_observe_at.get(&info.canvas).is_some_and(|at| at.elapsed() < OBSERVE_DEBOUNCE);
            self.last_observe_at.insert(info.canvas, now);
            if in_burst {
                let valid = source.filter(|w| w.canvas == info.canvas && w.revision >= info.revision && w.owner == info.owner);
                self.debounced.insert(info.canvas, valid);
            }
            if let Some(worker) = &self.worker {
                let mut state = lock(&worker.shared);
                // Keep in-flight forward renders alive (`same_grant`) instead of cancelling every edit!
                state.allowed.insert(info.canvas, key);
                worker.shared.wake.notify_one();
            }
        }
    }
    fn key_matches_memory(&self, stored: &Key, key: &Key) -> bool {
        match self.source_mode {
            SourceMode::Shared => stored == key,
            SourceMode::Local { .. } => same_local_revision(stored, key),
        }
    }
    pub fn flush(&mut self, canvas: CanvasId) {
        let retained = self.debounced.remove(&canvas).flatten();
        let Some(key) = self.catalog.get(&canvas).cloned() else { return };
        if self.memory.get(&canvas).is_some_and(|(stored, _)| self.key_matches_memory(stored, &key)) {
            return;
        }
        let valid_source = retained.filter(|w| w.canvas == canvas && w.revision >= key.info.revision && w.owner == key.info.owner);
        if self.pending.get(&canvas).is_some_and(|p| same_grant(p, &key)) {
            if let Some(world) = valid_source {
                self.upgrade_pending_job(key, world);
            }
            return;
        }
        self.enqueue_job(key, valid_source);
    }
    fn insert_job_prioritized(requests: &mut VecDeque<Job>, job: Job) {
        if job.source.is_some() {
            let pos = requests.iter().position(|existing| existing.source.is_none()).unwrap_or(requests.len());
            requests.insert(pos, job);
        } else {
            requests.push_back(job);
        }
    }
    fn enqueue_job(&mut self, key: Key, source: Option<Arc<WorldState>>) {
        let canvas = key.info.canvas;
        let (Some(worker), Some(job_source)) = (&self.worker, self.job_source()) else { return };
        let mut state = lock(&worker.shared);
        if state.requests.len() >= JOBS || state.completed.len() >= JOBS {
            return;
        }
        let generation = state.generation;
        Self::insert_job_prioritized(&mut state.requests, Job { key: key.clone(), generation, job_source, source, disk_checked: false });
        self.pending.insert(canvas, key);
        worker.shared.wake.notify_one();
    }
    fn upgrade_pending_job(&mut self, key: Key, world: Arc<WorldState>) {
        let canvas = key.info.canvas;
        let (Some(worker), Some(job_source)) = (&self.worker, self.job_source()) else { return };
        let mut state = lock(&worker.shared);
        if let Some(idx) = state.requests.iter().position(|job| job.key.info.canvas == canvas) {
            if let Some(mut job) = state.requests.remove(idx) {
                let already_current =
                    job.source.as_ref().is_some_and(|existing| existing.revision >= world.revision && job.key.info.revision >= key.info.revision);
                if !already_current {
                    job.key = key.clone();
                    job.generation = state.generation;
                    job.source = Some(world);
                    job.disk_checked = false;
                }
                Self::insert_job_prioritized(&mut state.requests, job);
                self.pending.insert(canvas, key);
                worker.shared.wake.notify_one();
            }
        } else if state.in_flight.is_some_and(|(c, rev, job_gen, _)| c == canvas && job_gen == state.generation && rev >= key.info.revision) {
            // An equally fresh or newer job for this canvas is already executing; do not enqueue a duplicate.
        } else if state.requests.len() < JOBS && state.completed.len() < JOBS {
            let generation = state.generation;
            let job = Job { key: key.clone(), generation, job_source, source: Some(world), disk_checked: false };
            Self::insert_job_prioritized(&mut state.requests, job);
            self.pending.insert(canvas, key);
            worker.shared.wake.notify_one();
        }
    }
    fn insert_memory(&mut self, key: Key, image: Arc<Thumbnail>) {
        let canvas = key.info.canvas;
        self.lru.retain(|id| *id != canvas);
        self.lru.push_back(canvas);
        self.memory.insert(canvas, (key, image));
        while self.memory.len() > MEMORY_ITEMS {
            if let Some(old) = self.lru.pop_front() {
                self.memory.remove(&old);
            } else {
                break;
            }
        }
    }
    pub fn contains(&self, canvas: CanvasId) -> bool {
        self.catalog.contains_key(&canvas)
    }
    pub fn is_pending(&self, canvas: CanvasId) -> bool {
        self.catalog.get(&canvas).is_some_and(|key| self.pending.get(&canvas).is_some_and(|p| same_grant(p, key)))
    }
    pub fn remove(&mut self, canvas: CanvasId) {
        self.catalog.remove(&canvas);
        if self.active_canvas == Some(canvas) {
            self.active_canvas = None;
        }
        self.reconcile();
    }
    pub fn error(&self, canvas: CanvasId) -> Option<&str> {
        self.failures.get(&canvas).map(|(_, message)| message.as_str())
    }
    pub fn poll(&mut self) {
        let completed = {
            let Some(worker) = &self.worker else { return };
            let mut state = lock(&worker.shared);
            let generation = state.generation;
            let items = std::mem::take(&mut state.completed);
            worker.shared.wake.notify_one();
            (generation, items)
        };
        let (generation, items) = completed;
        for item in items {
            let canvas = item.key.info.canvas;
            let Some(cur_key) = self.catalog.get(&canvas).cloned() else {
                continue;
            };
            if item.generation != generation || !same_grant(&item.key, &cur_key) {
                continue;
            }
            if self.pending.get(&canvas).is_some_and(|p| same_grant(p, &item.key) && p.info.revision <= item.key.info.revision) {
                self.pending.remove(&canvas);
            }
            match item.result {
                Ok(image) => {
                    self.failures.remove(&canvas);
                    let keep_existing = self.memory.get(&canvas).is_some_and(|(stored, existing)| {
                        stored.info.revision > item.key.info.revision
                            || (existing.revision > 0
                                && !is_blank_thumbnail(existing)
                                && (image.revision == 0
                                    || (is_blank_thumbnail(&image)
                                        && (image.revision < cur_key.info.revision
                                            || (item.has_visible_ink && item.key.info.revision <= cur_key.info.revision)))))
                    });
                    if keep_existing {
                        continue;
                    }
                    self.insert_memory(item.key, Arc::new(image));
                }
                Err(message) => {
                    if self.memory.get(&canvas).is_none_or(|(stored, _)| stored.info.revision < item.key.info.revision) {
                        self.failures.insert(canvas, (Instant::now(), message));
                    }
                }
            }
        }
        let ready_debounced: Vec<Key> = self
            .debounced
            .keys()
            .filter(|canvas| !self.pending.contains_key(*canvas) && self.last_observe_at.get(*canvas).is_none_or(|at| at.elapsed() >= OBSERVE_DEBOUNCE))
            .filter_map(|canvas| self.catalog.get(canvas).cloned())
            .collect();
        for key in ready_debounced {
            let canvas = key.info.canvas;
            let retained =
                self.debounced.remove(&canvas).flatten().filter(|w| w.canvas == canvas && w.revision >= key.info.revision && w.owner == key.info.owner);
            if !self.memory.get(&canvas).is_some_and(|(stored, _)| self.key_matches_memory(stored, &key)) {
                self.enqueue_job(key, retained);
            }
        }
    }
    pub fn get(&mut self, canvas: CanvasId, source: Option<Arc<WorldState>>) -> Result<Option<Arc<Thumbnail>>> {
        let Some(key) = self.catalog.get(&canvas).cloned() else { return Ok(None) };
        if key.info.revision == 0 {
            let thumb = Arc::new(Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![255u8; (WIDTH * HEIGHT * 4) as usize], revision: 0 });
            self.failures.remove(&canvas);
            self.debounced.remove(&canvas);
            self.pending.remove(&canvas);
            self.insert_memory(key, Arc::clone(&thumb));
            return Ok(Some(thumb));
        }
        let valid_source = source.filter(|world| world.canvas == canvas && world.revision >= key.info.revision && world.owner == key.info.owner);
        if let Some((stored, image)) = self.memory.get(&canvas)
            && self.key_matches_memory(stored, &key)
        {
            self.failures.remove(&canvas);
            self.debounced.remove(&canvas);
            self.lru.retain(|id| *id != canvas);
            self.lru.push_back(canvas);
            return Ok(Some(Arc::clone(image)));
        }
        let fallback = self.memory.get(&canvas).and_then(|(stored, image)| same_grant(stored, &key).then(|| Arc::clone(image)));
        if let Some((at, message)) = self.failures.get(&canvas).cloned() {
            if valid_source.is_some() {
                self.failures.remove(&canvas);
            } else if at.elapsed() < Duration::from_secs(10) {
                let stale_blank_rev0 = key.info.revision > 0 && fallback.as_ref().is_none_or(|img| img.revision == 0 || is_blank_thumbnail(img));
                if stale_blank_rev0 {
                    return Err(error(message));
                }
                return Ok(fallback);
            }
        }
        if self.pending.get(&canvas).is_some_and(|p| same_grant(p, &key)) {
            if let Some(world) = valid_source {
                self.upgrade_pending_job(key, world);
            }
            return Ok(fallback);
        }
        let mut effective_source = valid_source;
        if self.debounced.contains_key(&canvas) {
            if self.last_observe_at.get(&canvas).is_some_and(|at| at.elapsed() < OBSERVE_DEBOUNCE) {
                if effective_source.is_some() {
                    self.debounced.insert(canvas, effective_source);
                }
                return Ok(fallback);
            }
            let retained =
                self.debounced.remove(&canvas).flatten().filter(|w| w.canvas == canvas && w.revision >= key.info.revision && w.owner == key.info.owner);
            effective_source = effective_source.or(retained);
        }
        self.enqueue_job(key, effective_source);
        Ok(fallback)
    }
}
fn pop_next_job(requests: &mut VecDeque<Job>, local_streak: &mut u8) -> Option<Job> {
    let pop_idx = if *local_streak >= MAX_LOCAL_STREAK { requests.iter().position(|j| j.source.is_none()).unwrap_or(0) } else { 0 };
    let job = requests.remove(pop_idx)?;
    if job.source.is_some() {
        *local_streak = local_streak.saturating_add(1);
    } else {
        *local_streak = 0;
    }
    Some(job)
}
enum DiskProbe {
    Exact(Thumbnail),
    Stale(Box<Key>, Thumbnail),
    Miss,
}

fn probe_disk_cache(root: &Path, shared: &Shared, job: &Job) -> DiskProbe {
    match &job.job_source {
        JobSource::Local { root: local_root } => {
            let thumb_path = photocraft_room_client::local_world::thumb_path(local_root, job.key.info.canvas);
            match read_local_cache(&thumb_path, &job.key) {
                Ok(LocalCacheHit::Exact(image)) => DiskProbe::Exact(image),
                Ok(LocalCacheHit::Stale(stale_key, stale_image)) => DiskProbe::Stale(stale_key, stale_image),
                Ok(LocalCacheHit::Miss) => DiskProbe::Miss,
                Err(_) => {
                    let _ = std::fs::remove_file(&thumb_path);
                    DiskProbe::Miss
                }
            }
        }
        JobSource::Shared(_) => {
            let Ok(root) = canonicalize_cache_root(root) else {
                return DiskProbe::Miss;
            };
            let Ok(id) = job.key.id() else {
                return DiskProbe::Miss;
            };
            let exact_path = root.join(format!("{id}.thumb"));
            match read_cache(&exact_path, &job.key) {
                Ok(Some(image)) => {
                    lock_disk(shared).record(job.key.clone(), exact_path);
                    return DiskProbe::Exact(image);
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = std::fs::remove_file(&exact_path);
                    lock_disk(shared).evict_path(&exact_path);
                }
            }
            let stale_entry = {
                let mut index = lock_disk(shared);
                let scope_key = scope_canvas_key(&job.key.scope, job.key.info.canvas);
                if !index.latest_by_canvas.contains_key(&scope_key)
                    || index.latest_by_canvas.get(&scope_key).is_some_and(|e| e.key.info.revision < job.key.info.revision)
                {
                    index.scan_new_files(&root);
                }
                index.latest_by_canvas.get(&scope_key).filter(|entry| same_grant(&entry.key, &job.key)).cloned()
            };
            if let Some(entry) = stale_entry {
                match read_cache(&entry.path, &entry.key) {
                    Ok(Some(stale_image)) => return DiskProbe::Stale(Box::new(entry.key), stale_image),
                    Ok(None) => {
                        lock_disk(shared).evict_path(&entry.path);
                    }
                    Err(_) => {
                        let _ = std::fs::remove_file(&entry.path);
                        lock_disk(shared).evict_path(&entry.path);
                    }
                }
            }
            DiskProbe::Miss
        }
    }
}

fn work(shared: Arc<Shared>, root: PathBuf, certificate: Option<Vec<u8>>) {
    let mut local_streak = 0u8;
    let mut shared_transport: Option<Transport> = None;
    loop {
        let mut job = {
            let mut state = lock(&shared);
            while (state.requests.is_empty() || state.completed.len() >= JOBS) && !state.closed {
                state = shared.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if state.closed {
                return;
            }
            let next_job = if let Some(idx) = state.requests.iter().position(|j| !j.disk_checked) {
                state.requests.remove(idx)
            } else {
                pop_next_job(&mut state.requests, &mut local_streak)
            };
            let Some(job) = next_job else { continue };
            state.in_flight = Some((job.key.info.canvas, job.key.info.revision, job.generation, job.source.is_some()));
            job
        };
        if !current(&shared, &job.key, job.generation) {
            lock(&shared).in_flight = None;
            continue;
        }
        if !job.disk_checked {
            job.disk_checked = true;
            match probe_disk_cache(&root, &shared, &job) {
                DiskProbe::Exact(thumb) => {
                    let has_visible_ink = !is_blank_thumbnail(&thumb);
                    let published = {
                        let mut state = lock(&shared);
                        state.in_flight = None;
                        if !state.closed
                            && state.generation == job.generation
                            && state.allowed.get(&job.key.info.canvas).is_some_and(|allowed| same_grant(&job.key, allowed))
                            && state.completed.len() < JOBS
                        {
                            state.completed.push_back(Completed { key: job.key, generation: job.generation, has_visible_ink, result: Ok(thumb) });
                            true
                        } else {
                            false
                        }
                    };
                    if published {
                        shared.ui_wakeup.wake();
                    }
                    continue;
                }
                DiskProbe::Stale(stale_key, stale_thumb) => {
                    let has_visible_ink = !is_blank_thumbnail(&stale_thumb);
                    let (published, remaining_job) = {
                        let mut state = lock(&shared);
                        let valid = !state.closed
                            && state.generation == job.generation
                            && state.allowed.get(&job.key.info.canvas).is_some_and(|allowed| same_grant(&job.key, allowed));
                        let published = if valid && state.completed.len() < JOBS {
                            state.completed.push_back(Completed { key: *stale_key, generation: job.generation, has_visible_ink, result: Ok(stale_thumb) });
                            true
                        } else {
                            false
                        };
                        let defer_for_probes_or_room = state.requests.iter().any(|r| !r.disk_checked) || state.completed.len() >= JOBS;
                        if !valid {
                            state.in_flight = None;
                            (published, None)
                        } else if defer_for_probes_or_room {
                            state.in_flight = None;
                            if !state.requests.iter().any(|r| r.key.info.canvas == job.key.info.canvas) {
                                State::insert_job_prioritized(&mut state.requests, job);
                            }
                            (published, None)
                        } else {
                            (published, Some(job))
                        }
                    };
                    if published {
                        shared.ui_wakeup.wake();
                    }
                    let Some(kept) = remaining_job else {
                        continue;
                    };
                    job = kept;
                }
                DiskProbe::Miss => {
                    let remaining_job = {
                        let mut state = lock(&shared);
                        let valid = !state.closed
                            && state.generation == job.generation
                            && state.allowed.get(&job.key.info.canvas).is_some_and(|allowed| same_grant(&job.key, allowed));
                        if !valid {
                            state.in_flight = None;
                            None
                        } else if state.requests.iter().any(|r| !r.disk_checked) {
                            state.in_flight = None;
                            if !state.requests.iter().any(|r| r.key.info.canvas == job.key.info.canvas) {
                                State::insert_job_prioritized(&mut state.requests, job);
                            }
                            None
                        } else {
                            Some(job)
                        }
                    };
                    let Some(kept) = remaining_job else {
                        continue;
                    };
                    job = kept;
                }
            }
        }
        if matches!(job.job_source, JobSource::Shared(_)) && shared_transport.is_none() {
            shared_transport = Transport::new(certificate.as_deref()).ok();
        }
        let outcome = prepare(&root, &shared, &job, certificate.as_deref(), shared_transport.as_ref()).map_err(|e| e.to_string());
        let (has_visible_ink, result) = match outcome {
            Ok((thumb, has_ink)) => (has_ink, Ok(thumb)),
            Err(e) => (false, Err(e)),
        };
        let published = {
            let mut state = lock(&shared);
            state.in_flight = None;
            if !state.closed
                && state.generation == job.generation
                && state.allowed.get(&job.key.info.canvas).is_some_and(|allowed| same_grant(&job.key, allowed))
            {
                // Completed outcomes are small decoded previews; the UI drains this
                // bounded mailbox, never a whole scene or a secret-bearing job.
                if state.completed.len() < JOBS {
                    state.completed.push_back(Completed { key: job.key, generation: job.generation, has_visible_ink, result });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if published {
            shared.ui_wakeup.wake();
        }
    }
}
fn prepare(root: &Path, shared: &Shared, job: &Job, certificate: Option<&[u8]>, transport: Option<&Transport>) -> Result<(Thumbnail, bool)> {
    let mut alive = || current(shared, &job.key, job.generation);
    if !alive() {
        return Err(error("Thumbnail cancelled"));
    }
    match &job.job_source {
        JobSource::Local { root: local_root } => prepare_local(local_root, shared, job, &mut alive),
        JobSource::Shared(access) => prepare_shared(root, shared, job, access, certificate, transport, &mut alive),
    }
}
fn prepare_local(local_root: &Path, shared: &Shared, job: &Job, alive: &mut dyn FnMut() -> bool) -> Result<(Thumbnail, bool)> {
    let thumb_path = photocraft_room_client::local_world::thumb_path(local_root, job.key.info.canvas);
    match read_local_cache(&thumb_path, &job.key) {
        Ok(LocalCacheHit::Exact(image)) => {
            let has_ink = !is_blank_thumbnail(&image);
            return Ok((image, has_ink));
        }
        Ok(LocalCacheHit::Stale(_, _) | LocalCacheHit::Miss) => {}
        Err(_) => {
            let _ = std::fs::remove_file(&thumb_path);
        }
    }
    let loaded;
    let source = match job
        .source
        .as_ref()
        .filter(|world| world.canvas == job.key.info.canvas && world.revision >= job.key.info.revision && world.owner == job.key.info.owner)
    {
        Some(world) => world.as_ref(),
        None => {
            loaded = photocraft_room_client::local_world::load_canvas_state(local_root, job.key.info.canvas).map_err(error)?;
            &loaded
        }
    };
    if job.key.info.revision > 0 && source.revision < job.key.info.revision {
        return Err(error("Thumbnail source history is incomplete"));
    }
    if source.initial_name() != job.key.info.initial_name {
        return Err(error("Thumbnail source identity differs from its catalog"));
    }
    let has_visible_ink = !collect_visible_bounds(source)?.is_empty();
    let mut bytes = 0u64;
    let thumbnail = render_scene(
        source,
        &mut |frame| {
            bytes = bytes.saturating_add(frame.byte_len);
            if bytes > MEDIA_BYTES {
                return Err(error("Thumbnail media exceeds its 32 MiB preview budget; open the canvas"));
            }
            if !current(shared, &job.key, job.generation) {
                return Err(error("Thumbnail cancelled"));
            }
            photocraft_room_client::local_world::read_blob(local_root, source.canvas, frame.hash)
                .map_err(error)?
                .ok_or_else(|| error("Local thumbnail media blob is missing on disk"))
        },
        alive,
    )?;
    let encoded = encode_cache_bytes(&job.key, &thumbnail)?;
    photocraft_room_client::local_world::write_file_atomic(&thumb_path, &encoded).map_err(error)?;
    if !alive() {
        return Err(error("Thumbnail scope changed before publication"));
    }
    Ok((thumbnail, has_visible_ink))
}
fn prepare_shared(
    root: &Path,
    shared: &Shared,
    job: &Job,
    access: &WorldAccess,
    certificate: Option<&[u8]>,
    transport: Option<&Transport>,
    alive: &mut dyn FnMut() -> bool,
) -> Result<(Thumbnail, bool)> {
    let root = canonicalize_cache_root(root)?;
    let path = root.join(format!("{}.thumb", job.key.id()?));
    match read_cache(&path, &job.key) {
        Ok(Some(image)) => {
            lock_disk(shared).record(job.key.clone(), path);
            let has_ink = !is_blank_thumbnail(&image);
            return Ok((image, has_ink));
        }
        Ok(None) => {}
        Err(_) => {
            std::fs::remove_file(&path).map_err(error)?;
            lock_disk(shared).evict_path(&path);
        }
    }
    let reader = match transport {
        Some(t) => access.thumbnail_reader_with_transport(t),
        None => access.thumbnail_reader(certificate).map_err(error)?,
    };
    let loaded;
    let source = match job
        .source
        .as_ref()
        .filter(|world| world.canvas == job.key.info.canvas && world.revision >= job.key.info.revision && world.owner == job.key.info.owner)
    {
        Some(world) => world.as_ref(),
        None => {
            loaded = reader.scene(&job.key.info, alive).map_err(error)?;
            &loaded
        }
    };
    if job.key.info.revision > 0 && source.revision < job.key.info.revision {
        return Err(error("Thumbnail source history is incomplete"));
    }
    if (source.revision == job.key.info.revision && source.name != job.key.info.name) || source.replay_to(0).map_err(error)?.name != job.key.info.initial_name {
        return Err(error("Thumbnail source identity differs from its catalog"));
    }
    let has_visible_ink = !collect_visible_bounds(source)?.is_empty();
    let mut bytes = 0u64;
    let thumbnail = render_scene(
        source,
        &mut |frame| {
            bytes = bytes.saturating_add(frame.byte_len);
            if bytes > MEDIA_BYTES {
                return Err(error("Thumbnail media exceeds its 32 MiB preview budget; open the canvas"));
            }
            reader.frame(source.canvas, frame, &mut || current(shared, &job.key, job.generation)).map_err(error)
        },
        alive,
    )?;
    write_cache_indexed(&root, &path, &job.key, &thumbnail, Some(&shared.disk_index))?;
    if !alive() {
        return Err(error("Thumbnail scope changed before publication"));
    }
    Ok((thumbnail, has_visible_ink))
}
fn stroke_is_visible_on_white(stroke: &photocraft_scene::Stroke) -> bool {
    if stroke.erase || stroke.points.is_empty() {
        return false;
    }
    let alpha = stroke.effective_opacity();
    if !alpha.is_finite() || alpha <= 0.0 {
        return false;
    }
    let rgb = stroke.color.rgba;
    if rgb.iter().any(|c| !c.is_finite()) {
        return false;
    }
    let max_channel_dist = (1.0 - rgb[0].clamp(0.0, 1.0)).abs().max((1.0 - rgb[1].clamp(0.0, 1.0)).abs()).max((1.0 - rgb[2].clamp(0.0, 1.0)).abs());
    max_channel_dist * alpha.clamp(0.0, 1.0) > 0.02
}

fn layer_is_visible(source: &WorldState, layer: u8) -> bool {
    source.layers.get(usize::from(layer)).is_some_and(|l| l.opacity > 0.0)
}

fn collect_visible_bounds(source: &WorldState) -> Result<Vec<(photocraft_scene::spatial::WorldRect, u64)>> {
    let total = source.strokes.len().saturating_add(source.media.len()).saturating_add(source.patches.len());
    let stride = (total / MAX_FRAME_SCAN).max(1);
    let mut bounds = Vec::with_capacity(total.min(MAX_FRAME_SCAN));
    for (idx, shared) in source.strokes.values().enumerate() {
        if idx % stride != 0 {
            continue;
        }
        if !shared.visible || !layer_is_visible(source, shared.stroke.layer) || !stroke_is_visible_on_white(&shared.stroke) {
            continue;
        }
        let rect = photocraft_scene::spatial::stroke_world_rect(&shared.stroke).map_err(error)?;
        bounds.push((rect, shared.changed_revision.max(shared.created_revision)));
    }
    for (idx, shared) in source.media.values().enumerate() {
        if idx % stride != 0 || !shared.visible || !layer_is_visible(source, shared.media.layer) {
            continue;
        }
        let rect = photocraft_scene::spatial::media_world_rect(&shared.media).map_err(error)?;
        bounds.push((rect, shared.changed_revision.max(shared.created_revision)));
    }
    for (idx, shared) in source.patches.values().enumerate() {
        if idx % stride != 0 || !shared.visible || !layer_is_visible(source, shared.patch.layer) {
            continue;
        }
        let rect = photocraft_scene::spatial::patch_world_rect(&shared.patch).map_err(error)?;
        bounds.push((rect, shared.changed_revision.max(shared.created_revision)));
    }
    Ok(bounds)
}

fn compute_thumbnail_viewport(source: &WorldState) -> Result<Viewport> {
    use photocraft_scene::{MAX_DEPTH, Point, Wide, coordinates};
    const VIEW_W: u32 = 640;
    const VIEW_H: u32 = 400;
    let items = collect_visible_bounds(source)?;
    let Some(first) = items.first().copied() else {
        let mut camera = coordinates::home(source.canvas);
        camera.zoom = coordinates::MIN_ROOT_ZOOM;
        return Ok(Viewport { camera, width: VIEW_W, height: VIEW_H });
    };
    let mut target_rect = first.0;
    for &(rect, _) in items.iter().skip(1) {
        target_rect = target_rect.union(&rect);
    }
    let d0_unit = coordinates::local_unit(0).map_err(error)? as f64;
    let max_tpp = d0_unit / coordinates::MIN_OVERVIEW_ZOOM;

    let limit = coordinates::extent().map_err(error)?;
    let mid_x = target_rect.min_x.saturating_add(target_rect.max_x.saturating_sub(target_rect.min_x) / 2).clamp(-limit, limit - 1);
    let mid_y = target_rect.min_y.saturating_add(target_rect.max_y.saturating_sub(target_rect.min_y) / 2).clamp(-limit, limit - 1);
    let padded_w = (target_rect.max_x.saturating_sub(target_rect.min_x) as f64).max(1.0) * 1.2;
    let padded_h = (target_rect.max_y.saturating_sub(target_rect.min_y) as f64).max(1.0) * 1.2;
    let dmax_unit = coordinates::local_unit(MAX_DEPTH).map_err(error)? as f64;
    let min_tpp = (dmax_unit / (coordinates::MAX_LOCAL_ZOOM * 0.5)).max(1.0);
    let tpp = (padded_w / f64::from(VIEW_W)).max(padded_h / f64::from(VIEW_H)).clamp(min_tpp, max_tpp);

    let mut depth = 0u8;
    for d in 0..=MAX_DEPTH {
        if (coordinates::local_unit(d).map_err(error)? as f64) >= tpp {
            depth = d;
        } else {
            break;
        }
    }
    let unit_d = coordinates::local_unit(depth).map_err(error)? as f64;
    let min_zoom = if depth == 0 { coordinates::MIN_OVERVIEW_ZOOM } else { 1.0 };
    let zoom = (unit_d / tpp).clamp(min_zoom, coordinates::MAX_LOCAL_ZOOM * 0.99);
    let camera = coordinates::target_overview(source.canvas, Point { x: Wide(mid_x), y: Wide(mid_y) }, depth, zoom).map_err(error)?;
    Ok(Viewport { camera, width: VIEW_W, height: VIEW_H })
}

fn render_scene(
    source: &WorldState,
    resolve: &mut dyn FnMut(&photocraft_scene::shared::media::MediaFrame) -> Result<Vec<u8>>,
    alive: &mut dyn FnMut() -> bool,
) -> Result<Thumbnail> {
    let mut renderer = world_media::WorldRenderer::new(source)?;
    let view = compute_thumbnail_viewport(source)?;
    let image = renderer.render_overview_with(&view, 0, resolve, alive)?;
    if !alive() {
        return Err(error("Thumbnail scope changed"));
    }
    let full = image::RgbaImage::from_raw(image.width, image.height, world_media::rgba8(&image)?).ok_or_else(|| error("Thumbnail pixel shape"))?;
    let rgba = image::imageops::resize(&full, WIDTH, HEIGHT, image::imageops::FilterType::Triangle).into_raw();
    Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba, revision: source.revision })
}

/// An index candidate is not necessarily visible in a small preview: deep art
/// can intersect Home while occupying much less than one output pixel.
#[cfg(test)]
fn visible_at_thumbnail_scale(renderer: &mut world_media::WorldRenderer, view: &Viewport) -> Result<bool> {
    for object in renderer.visible_content(view)? {
        match object {
            world_media::VisibleObject::Stroke(shared) => {
                if !stroke_is_visible_on_white(&shared.stroke) {
                    continue;
                }
                let Some(projected) = photocraft_scene::render::project(&shared.stroke, view).map_err(error)? else { continue };
                let reach = shared.stroke.brush.as_ref().map_or(1.0, |brush| brush.reach_factor());
                for (shapes, padding) in [(&projected.paths, f64::from(projected.width) * 0.5 * reach), (&projected.fills, 0.0)] {
                    let mut min = [f64::INFINITY; 2];
                    let mut max = [f64::NEG_INFINITY; 2];
                    for &[x, y] in shapes.iter().flatten() {
                        min[0] = min[0].min(f64::from(x));
                        min[1] = min[1].min(f64::from(y));
                        max[0] = max[0].max(f64::from(x));
                        max[1] = max[1].max(f64::from(y));
                    }
                    if thumbnail_footprint(min, max, padding, view) {
                        return Ok(true);
                    }
                }
            }
            world_media::VisibleObject::Media(shared) => {
                let media = &shared.media;
                let start =
                    photocraft_scene::coordinates::point_to_screen(view, photocraft_scene::coordinates::point(&media.anchor, media.offset).map_err(error)?)
                        .map_err(error)?;
                let end = photocraft_scene::coordinates::point_to_screen(
                    view,
                    photocraft_scene::coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(error)?,
                )
                .map_err(error)?;
                if thumbnail_footprint(start, end, 0.0, view) {
                    return Ok(true);
                }
            }
            world_media::VisibleObject::Patch(shared) => {
                let patch = &shared.patch;
                let start =
                    photocraft_scene::coordinates::point_to_screen(view, photocraft_scene::coordinates::point(&patch.anchor, patch.offset).map_err(error)?)
                        .map_err(error)?;
                let end = photocraft_scene::coordinates::point_to_screen(
                    view,
                    photocraft_scene::coordinates::point(&patch.anchor, [patch.offset[0] + patch.width, patch.offset[1] + patch.height]).map_err(error)?,
                )
                .map_err(error)?;
                if thumbnail_footprint(start, end, 0.0, view) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}
#[cfg(test)]
fn thumbnail_footprint(min: [f64; 2], max: [f64; 2], padding: f64, view: &Viewport) -> bool {
    if min.into_iter().chain(max).any(|value| !value.is_finite()) {
        return false;
    }
    let width = ((max[0] + padding).min(f64::from(view.width)) - (min[0] - padding).max(0.0)).max(0.0) * f64::from(WIDTH) / f64::from(view.width);
    let height = ((max[1] + padding).min(f64::from(view.height)) - (min[1] - padding).max(0.0)).max(0.0) * f64::from(HEIGHT) / f64::from(view.height);
    // A tiny indexed derivative should trigger native-depth framing, rather
    // than turning a canvas that contains drawing into an apparently blank card.
    width.max(height) >= 2.0 && width * height >= 2.0
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    schema: u32,
    key: Key,
    hash: String,
    png: Vec<u8>,
}
fn read_cache_meta(path: &Path) -> Result<Option<Key>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE + 1).read_to_end(&mut bytes).map_err(error)?;
    if bytes.len() as u64 > MAX_CACHE_FILE {
        return Err(error("Thumbnail cache exceeds its file limit"));
    }
    let saved: Cache = serde_json::from_slice(&bytes).map_err(error)?;
    if saved.schema != CACHE_SCHEMA || saved.png.len() > 128 * 1024 || saved.hash != format!("{:x}", Sha256::digest(&saved.png)) {
        return Err(error("Thumbnail cache identity/checksum mismatch"));
    }
    Ok(Some(saved.key))
}
enum LocalCacheHit {
    Exact(Thumbnail),
    Stale(Box<Key>, Thumbnail),
    Miss,
}
fn decode_cached_png(png: &[u8], revision: u64) -> Result<Thumbnail> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(WIDTH);
    limits.max_image_height = Some(HEIGHT);
    limits.max_alloc = Some(1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(error)?.into_rgba8();
    if image.width() != WIDTH || image.height() != HEIGHT {
        return Err(error("Thumbnail cache dimensions"));
    }
    Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: image.into_raw(), revision })
}
fn read_local_cache(path: &Path, key: &Key) -> Result<LocalCacheHit> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LocalCacheHit::Miss),
        Err(e) => return Err(error(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE + 1).read_to_end(&mut bytes).map_err(error)?;
    if bytes.len() as u64 > MAX_CACHE_FILE {
        return Err(error("Thumbnail cache exceeds its file limit"));
    }
    let saved: Cache = serde_json::from_slice(&bytes).map_err(error)?;
    if saved.schema != CACHE_SCHEMA || saved.png.len() > 128 * 1024 || saved.hash != format!("{:x}", Sha256::digest(&saved.png)) {
        return Err(error("Thumbnail cache identity/checksum mismatch"));
    }
    if same_local_revision(&saved.key, key) {
        Ok(LocalCacheHit::Exact(decode_cached_png(&saved.png, key.info.revision)?))
    } else if same_grant(&saved.key, key) {
        let rev = saved.key.info.revision;
        Ok(LocalCacheHit::Stale(Box::new(saved.key), decode_cached_png(&saved.png, rev)?))
    } else {
        Ok(LocalCacheHit::Miss)
    }
}
fn encode_cache_bytes(key: &Key, image: &Thumbnail) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(&image.rgba, WIDTH, HEIGHT, image::ExtendedColorType::Rgba8).map_err(error)?;
    let hash = format!("{:x}", Sha256::digest(&png));
    let bytes = serde_json::to_vec(&Cache { schema: CACHE_SCHEMA, key: key.clone(), hash, png }).map_err(error)?;
    if bytes.len() as u64 > MAX_CACHE_FILE {
        return Err(error("Thumbnail encoded cache limit"));
    }
    Ok(bytes)
}
pub(super) fn encode_local_thumbnail_bytes(
    scope: &WorldScope,
    info: &CanvasSummary,
    world: &WorldState,
    blobs: &BTreeMap<photocraft_scene::shared::media::AssetHash, Vec<u8>>,
) -> Result<Vec<u8>> {
    let key = Key { scope: scope.clone(), info: info.clone() };
    let thumb = if world.revision == 0 {
        Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![255u8; (WIDTH * HEIGHT * 4) as usize], revision: 0 }
    } else {
        render_scene(world, &mut |frame| blobs.get(&frame.hash).cloned().ok_or_else(|| error("Missing verified blob for thumbnail rendering")), &mut || true)?
    };
    encode_cache_bytes(&key, &thumb)
}
fn read_cache(path: &Path, key: &Key) -> Result<Option<Thumbnail>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE + 1).read_to_end(&mut bytes).map_err(error)?;
    if bytes.len() as u64 > MAX_CACHE_FILE {
        return Err(error("Thumbnail cache exceeds its file limit"));
    }
    let saved: Cache = serde_json::from_slice(&bytes).map_err(error)?;
    if saved.schema != CACHE_SCHEMA || saved.key != *key || saved.png.len() > 128 * 1024 || saved.hash != format!("{:x}", Sha256::digest(&saved.png)) {
        return Err(error("Thumbnail cache identity/checksum mismatch"));
    }
    Ok(Some(decode_cached_png(&saved.png, key.info.revision)?))
}
#[cfg(test)]
fn write_cache(root: &Path, path: &Path, key: &Key, image: &Thumbnail) -> Result<()> {
    write_cache_indexed(root, path, key, image, None)
}
fn write_cache_indexed(root: &Path, path: &Path, key: &Key, image: &Thumbnail, index: Option<&Mutex<DiskIndex>>) -> Result<()> {
    let bytes = encode_cache_bytes(key, image)?;
    make_room_indexed(root, bytes.len() as u64, index)?;
    let mut temporary = tempfile::NamedTempFile::new_in(root).map_err(error)?;
    temporary.write_all(&bytes).map_err(error)?;
    temporary.as_file().sync_all().map_err(error)?;
    let record_and_evict_prev = |index: Option<&Mutex<DiskIndex>>| {
        if let Some(index) = index {
            let replaced = {
                let mut guard = index.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let old = guard.record(key.clone(), path.to_path_buf());
                if let Some(ref old_path) = old {
                    guard.known_paths.remove(old_path);
                }
                old
            };
            if let Some(old_path) = replaced {
                let _ = std::fs::remove_file(old_path);
            }
        }
    };
    match temporary.persist_noclobber(path) {
        Ok(_) => {
            record_and_evict_prev(index);
            Ok(())
        }
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            record_and_evict_prev(index);
            Ok(())
        }
        Err(e) => Err(error(e.error)),
    }
}
#[cfg(test)]
fn make_room(root: &Path, incoming: u64) -> Result<()> {
    make_room_indexed(root, incoming, None)
}
fn make_room_indexed(root: &Path, incoming: u64, index: Option<&Mutex<DiskIndex>>) -> Result<()> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for (count, entry) in std::fs::read_dir(root).map_err(error)?.enumerate() {
        if count >= 1024 {
            return Err(error("Thumbnail cache directory inventory limit"));
        }
        let entry = entry.map_err(error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.strip_suffix(".thumb").is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
            continue;
        }
        if !entry.file_type().map_err(error)?.is_file() {
            continue;
        }
        let metadata = entry.metadata().map_err(error)?;
        bytes = bytes.saturating_add(metadata.len());
        files.push((metadata.modified().map_err(error)?, entry.path(), metadata.len()));
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut count = files.len();
    for (_, path, length) in files {
        if count < DISK_ITEMS && bytes.saturating_add(incoming) <= DISK_BYTES {
            break;
        }
        std::fs::remove_file(&path).map_err(error)?;
        if let Some(index) = index {
            index.lock().unwrap_or_else(std::sync::PoisonError::into_inner).evict_path(&path);
        }
        bytes = bytes.saturating_sub(length);
        count = count.saturating_sub(1);
    }
    if bytes.saturating_add(incoming) > DISK_BYTES {
        return Err(error("Thumbnail cache capacity"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod wave1_tests {
    use super::*;
    use photocraft_scene::{
        OwnerId, RegionKey, Srgba, Stroke, StrokeId,
        shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp},
    };

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }
    fn make_key(number: u64) -> Key {
        let canvas = CanvasId::new(&hex(1)).unwrap();
        let profile = OwnerId::new(&hex(u128::from(number))).unwrap();
        Key {
            scope: WorldScope::new("https://example.invalid", profile, DeviceId::new(&hex(u128::from(number) + 100)).unwrap()).unwrap(),
            info: CanvasSummary {
                canvas,
                owner: profile,
                name: "Artwork".into(),
                import_origin: None,
                initial_name: "Artwork".into(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
            },
        }
    }
    fn append_stroke(world: &mut WorldState, writer: u128, stroke: Stroke) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(DeviceId::new(&hex(100 + writer)).unwrap()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(70_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: OwnerId::new(&hex(10 + writer)).unwrap(),
                    device: DeviceId::new(&hex(100 + writer)).unwrap(),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke },
                },
            })
            .unwrap();
    }
    fn simple_stroke(id: u128, writer: u128, canvas: CanvasId, pts: Vec<[f64; 2]>, rgba: [f32; 4], erase: bool) -> Stroke {
        Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas,
            owner: OwnerId::new(&hex(10 + writer)).unwrap(),
            revision: 0,
            anchor: RegionKey::default(),
            points: pts,
            width: 40.0,
            color: Srgba { rgba },
            erase,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }
    }

    #[test]
    fn contrast_visibility_ignores_white_faint_and_eraser_while_framing_off_home_art() {
        let cid = CanvasId::new(&hex(1)).unwrap();
        let mut world = WorldState::new(cid, OwnerId::new(&hex(11)).unwrap(), "Framing".into()).unwrap();
        // 1. Lowest UUID stroke is pure white at (0,0) — MUST NOT anchor framing!
        append_stroke(&mut world, 1, simple_stroke(1, 1, cid, vec![[0.0, 0.0], [50.0, 0.0]], [1.0, 1.0, 1.0, 1.0], false));
        // 2. Eraser-only stroke far away — MUST NOT anchor framing!
        append_stroke(&mut world, 1, simple_stroke(2, 1, cid, vec![[-8000.0, -8000.0]], [0.0, 0.0, 0.0, 1.0], true));
        // 3. Faint near-white stroke — `max_channel_dist * alpha <= 0.02` -> ignored!
        append_stroke(&mut world, 1, simple_stroke(3, 1, cid, vec![[2000.0, -2000.0]], [0.99, 0.99, 0.99, 1.0], false));
        // 4. Highest UUID stroke is bright red way off-home at (5000, 5000) -> MUST be framed cleanly!
        append_stroke(&mut world, 1, simple_stroke(0xFFFF_FFFF, 1, cid, vec![[4950.0, 5000.0], [5050.0, 5000.0]], [1.0, 0.0, 0.0, 1.0], false));

        assert!(!stroke_is_visible_on_white(&world.strokes[&StrokeId::new(&hex(1)).unwrap()].stroke));
        assert!(!stroke_is_visible_on_white(&world.strokes[&StrokeId::new(&hex(2)).unwrap()].stroke));
        assert!(!stroke_is_visible_on_white(&world.strokes[&StrokeId::new(&hex(3)).unwrap()].stroke));
        assert!(stroke_is_visible_on_white(&world.strokes[&StrokeId::new(&hex(0xFFFF_FFFF)).unwrap()].stroke));

        let thumb = render_scene(&world, &mut |_| Err(error("no media")), &mut || true).unwrap();
        assert!(
            thumb.rgba.as_chunks::<4>().0.iter().any(|px| px[0] > 200 && px[1] < 100 && px[2] < 100),
            "thumbnail must frame off-home red ink rather than (0,0) white/faint strokes"
        );
    }

    #[test]
    fn thumbnail_uses_shared_paper_chronological_eraser() {
        let cid = CanvasId::new(&hex(1)).unwrap();
        let mut world = WorldState::new(cid, OwnerId::new(&hex(11)).unwrap(), "Shared Eraser".into()).unwrap();
        // Author 1 draws blue stroke at (0,0), Author 2 erases center on shared paper.
        append_stroke(&mut world, 1, simple_stroke(1, 1, cid, vec![[-80.0, 0.0], [80.0, 0.0]], [0.0, 0.0, 1.0, 1.0], false));
        append_stroke(&mut world, 2, simple_stroke(2, 2, cid, vec![[0.0, -40.0], [0.0, 40.0]], [0.0, 0.0, 0.0, 1.0], true));

        let thumb = render_scene(&world, &mut |_| Err(error("no media")), &mut || true).unwrap();
        let center_off = ((HEIGHT as usize / 2) * WIDTH as usize + (WIDTH as usize / 2)) * 4;
        let center = &thumb.rgba[center_off..center_off + 4];
        assert!(center[0] > 220 && center[1] > 220 && center[2] > 220, "shared eraser must erase author 1's ink to white paper: {center:?}");
    }

    fn make_access(root: &Path) -> WorldAccess {
        #[derive(Default)]
        struct Credentials(Mutex<BTreeMap<(String, String), String>>);
        impl photocraft_room_client::CredentialStore for Credentials {
            fn get(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
                Ok(self.0.lock().unwrap().get(&(namespace.into(), key.into())).cloned())
            }
            fn set(&self, namespace: &str, key: &str, secret: &str) -> photocraft_room_client::Result<()> {
                self.0.lock().unwrap().insert((namespace.into(), key.into()), secret.into());
                Ok(())
            }
            fn remove(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<()> {
                self.0.lock().unwrap().remove(&(namespace.into(), key.into()));
                Ok(())
            }
        }
        let mut room = photocraft_room_client::Outbox::open(root.join("room.sqlite"), Box::<Credentials>::default()).unwrap();
        room.configure("https://example.invalid", "Thumbnail test").unwrap();
        let pair = room.next().unwrap().unwrap();
        room.acknowledge(&pair, &photocraft_party::protocol::RpcResponse::Paired { participant: room.status().profile.unwrap() }).unwrap();
        WorldAccess::from_room(&room).unwrap().unwrap()
    }

    #[test]
    fn observe_debounces_burst_without_cancelling_inflight_and_flushes_on_switch() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let shared = Arc::new(Shared::default());
        let mut state = State { worker: Some(Worker { shared: Arc::clone(&shared) }), ..Default::default() };
        state.access(Some(&access));

        let mut k1 = make_key(1);
        k1.scope = access.scope().clone();
        k1.info.owner = k1.scope.profile;
        k1.info.revision = 1;
        let c1 = k1.info.canvas;

        let mut k2 = make_key(2);
        k2.scope = access.scope().clone();
        k2.info.owner = k2.scope.profile;
        k2.info.canvas = CanvasId::new(&hex(2)).unwrap();
        k2.info.revision = 1;
        let c2 = k2.info.canvas;

        state.catalog(&[k1.info.clone(), k2.info.clone()]);
        let generation = lock(&shared).generation;

        // First render starts for rev 1.
        assert!(state.get(c1, None).unwrap().is_none());
        assert!(state.is_pending(c1));
        assert!(current(&shared, &k1, generation));

        // Rapid observe edits to rev 2 and rev 3 while rev 1 is in-flight:
        // 1. MUST NOT cancel rev 1 in-flight!
        // 2. MUST coalesce rev 2 & rev 3 under debounce!
        let mut info2 = k1.info.clone();
        info2.revision = 2;
        state.observe(&info2, None);
        assert!(current(&shared, &k1, generation), "forward observe must let in-flight rev 1 finish");
        assert!(state.is_pending(c1));

        let mut info3 = k1.info.clone();
        info3.revision = 3;
        state.observe(&info3, None);
        assert!(state.debounced.contains_key(&c1));

        // Rev 1 finishes and is accepted without Loading flash.
        let non_blank = vec![120u8; (WIDTH * HEIGHT * 4) as usize];
        lock(&shared).completed.push_back(Completed {
            key: k1.clone(),
            generation,
            has_visible_ink: true,
            result: Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: non_blank, revision: 1 }),
        });
        state.poll();
        assert_eq!(state.get(c1, None).unwrap().unwrap().revision, 1);
        assert!(!state.is_pending(c1), "coalesced rev 3 must wait for 750ms debounce during active editing");

        // Reading c2's thumbnail must NOT flush c1's debounced rev 3 (avoids sidebar scroll/render churn).
        let _ = state.get(c2, None).unwrap();
        assert!(!state.is_pending(c1), "get(c2) must not flush c1's debounced update");

        // Switching active observed canvas to c2 immediately flushes c1's pending debounced rev 3!
        state.observe(&k2.info, None);
        assert!(state.is_pending(c1), "switching away from c1 via observe must flush debounced rev 3 immediately");
    }

    #[test]
    fn get_surfaces_errors_instead_of_stale_blank_rev0_and_protects_nonblank_cache() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let shared = Arc::new(Shared::default());
        let mut state = State { worker: Some(Worker { shared: Arc::clone(&shared) }), ..Default::default() };
        state.access(Some(&access));

        let mut k = make_key(1);
        k.scope = access.scope().clone();
        k.info.owner = k.scope.profile;
        k.info.revision = 0;
        let canvas = k.info.canvas;
        state.catalog(std::slice::from_ref(&k.info));
        let generation = lock(&shared).generation;

        // Seed stale blank Rev 0 thumbnail.
        let blank_rgba = vec![255u8; (WIDTH * HEIGHT * 4) as usize];
        lock(&shared).completed.push_back(Completed {
            key: k.clone(),
            generation,
            has_visible_ink: false,
            result: Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: blank_rgba, revision: 0 }),
        });
        state.poll();

        // Canvas advances to rev 2 and prepare fails: `get()` MUST return Err instead of stale blank Rev 0!
        let mut rev2_info = k.info.clone();
        rev2_info.revision = 2;
        state.observe(&rev2_info, None);
        let mut rev2_key = k.clone();
        rev2_key.info = rev2_info;
        lock(&shared).completed.push_back(Completed { key: rev2_key.clone(), generation, has_visible_ink: false, result: Err("network error".into()) });
        state.poll();
        assert!(state.get(canvas, None).is_err(), "errors at rev > 0 must NOT be masked by stale blank Rev 0 fallback");

        // Now deliver healthy non-blank rev 2 thumbnail: failures clear immediately.
        let art_rgba = vec![64u8; (WIDTH * HEIGHT * 4) as usize];
        lock(&shared).completed.push_back(Completed {
            key: rev2_key.clone(),
            generation,
            has_visible_ink: true,
            result: Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: art_rgba.clone(), revision: 2 }),
        });
        state.poll();
        assert!(state.error(canvas).is_none(), "healthy completion must clear failures immediately");
        assert_eq!(state.get(canvas, None).unwrap().unwrap().rgba, art_rgba);

        // Incomplete catch-up blank Rev 0 render MUST NOT overwrite non-blank cached thumbnail!
        let mut rev3_info = rev2_key.info.clone();
        rev3_info.revision = 3;
        state.observe(&rev3_info, None);
        lock(&shared).completed.push_back(Completed {
            key: rev2_key,
            generation,
            has_visible_ink: true,
            result: Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![255u8; (WIDTH * HEIGHT * 4) as usize], revision: 0 }),
        });
        state.poll();
        let kept = state.get(canvas, None).unwrap().unwrap();
        assert_eq!(kept.revision, 2);
        assert_eq!(kept.rgba, art_rgba);
    }

    #[test]
    fn disk_thumb_resolves_asynchronously_ahead_of_queued_network_job_without_ui_blocking() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let cache_dir = root.path().join("thumbs");
        let mut state = State::default();
        state.start(cache_dir.clone(), None).unwrap();
        state.access(Some(&access));

        let mut k1 = make_key(1);
        k1.scope = access.scope().clone();
        k1.info.owner = k1.scope.profile;
        k1.info.revision = 1;
        let c1 = k1.info.canvas;

        let mut k2 = make_key(2);
        k2.scope = access.scope().clone();
        k2.info.owner = k2.scope.profile;
        k2.info.canvas = CanvasId::new(&hex(2)).unwrap();
        k2.info.revision = 4;
        let c2 = k2.info.canvas;

        state.catalog(&[k1.info.clone(), k2.info.clone()]);
        let shared = Arc::clone(&state.worker.as_ref().unwrap().shared);
        let generation = lock(&shared).generation;

        // Pause the worker thread via completed mailbox backpressure while we enqueue c1 (network miss)
        // ahead of c2 (cached on disk), and also verify State::get NEVER blocks on disk I/O.
        {
            let mut mailbox = lock(&shared);
            for idx in 0..JOBS {
                mailbox.completed.push_back(Completed {
                    key: k1.clone(),
                    generation: generation.saturating_add(99), // stale generation so poll drops it
                    has_visible_ink: false,
                    result: Err(format!("stall {idx}")),
                });
            }
        }
        let c2_rgba = vec![77u8; (WIDTH * HEIGHT * 4) as usize];
        let canonical = canonicalize_cache_root(&cache_dir).unwrap();
        let c2_path = canonical.join(format!("{}.thumb", k2.id().unwrap()));
        write_cache(&canonical, &c2_path, &k2, &Thumbnail { width: WIDTH, height: HEIGHT, rgba: c2_rgba.clone(), revision: 4 }).unwrap();

        // Both calls return None immediately without reading disk on the UI thread.
        assert!(state.get(c1, None).unwrap().is_none());
        assert!(state.get(c2, None).unwrap().is_none());
        assert!(lock_disk(&shared).scanned_root.is_none(), "UI thread State::get must never scan DiskIndex");

        // Drain the backpressure entries; now queue c1 (network miss) then c2 (disk hit).
        state.poll();
        assert!(state.get(c1, None).unwrap().is_none());
        assert!(state.get(c2, None).unwrap().is_none());

        // Worker thread probes c2 from disk and delivers exact 160x100 thumbnail via poll().
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut hit = None;
        while Instant::now() < deadline {
            state.poll();
            if let Some(img) = state.get(c2, None).unwrap() {
                hit = Some(img);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let hit = hit.expect("worker must deliver exact disk-cached .thumb asynchronously");
        assert_eq!(hit.revision, 4);
        assert_eq!(hit.rgba, c2_rgba);
        assert!(!state.is_pending(c2));
    }

    #[test]
    fn stale_while_revalidate_serves_latest_cached_rev_per_canvas() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let cache_dir = root.path().join("thumbs");
        let mut state = State::default();
        state.start(cache_dir.clone(), None).unwrap();
        state.access(Some(&access));

        let mut k1 = make_key(1);
        k1.scope = access.scope().clone();
        k1.info.owner = k1.scope.profile;
        k1.info.revision = 1;
        let canvas = k1.info.canvas;

        let mut k3 = k1.clone();
        k3.info.revision = 3;

        let canonical = canonicalize_cache_root(&cache_dir).unwrap();
        let rev1_rgba = vec![33u8; (WIDTH * HEIGHT * 4) as usize];
        let rev3_rgba = vec![99u8; (WIDTH * HEIGHT * 4) as usize];
        write_cache(
            &canonical,
            &canonical.join(format!("{}.thumb", k1.id().unwrap())),
            &k1,
            &Thumbnail { width: WIDTH, height: HEIGHT, rgba: rev1_rgba, revision: 1 },
        )
        .unwrap();
        write_cache(
            &canonical,
            &canonical.join(format!("{}.thumb", k3.id().unwrap())),
            &k3,
            &Thumbnail { width: WIDTH, height: HEIGHT, rgba: rev3_rgba.clone(), revision: 3 },
        )
        .unwrap();
        // Plant a corrupt .thumb file to verify worker-side DiskIndex scan cleans it up.
        let corrupt_path = canonical.join(format!("{:064x}.thumb", 0xbad_cafe_u64));
        std::fs::write(&corrupt_path, b"not valid json").unwrap();

        // Catalog advances to rev 5 (no rev 5 `.thumb` on disk yet).
        let mut info5 = k1.info.clone();
        info5.revision = 5;
        state.catalog(std::slice::from_ref(&info5));

        // Frame 0 on UI thread returns None immediately without synchronous disk scan!
        assert!(state.get(canvas, None).unwrap().is_none(), "cold State::get must return None immediately without blocking on DiskIndex");
        assert!(state.is_pending(canvas), "rev 5 revalidation must be scheduled in background");

        // Worker scans DiskIndex off the UI thread, cleans corrupt file, and delivers stale rev 3.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut stale = None;
        while Instant::now() < deadline {
            state.poll();
            if let Some(img) = state.get(canvas, None).unwrap() {
                stale = Some(img);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let stale = stale.expect("worker must deliver latest cached rev 3 stale fallback");
        assert_eq!(stale.revision, 3);
        assert_eq!(stale.rgba, rev3_rgba);
        assert!(!corrupt_path.exists(), "worker DiskIndex scan must remove corrupt .thumb files");

        // Revision rollback below cached rev 3 MUST NOT serve stale rev 3.
        let mut info2 = k1.info.clone();
        info2.revision = 2;
        state.catalog(std::slice::from_ref(&info2));
        assert!(state.get(canvas, None).unwrap().is_none(), "rollback below cached rev must not serve newer cached thumbnail");

        // Epoch bump MUST NOT serve stale epoch-1 thumbnail.
        let mut info_epoch2 = info5.clone();
        info_epoch2.epoch = 2;
        state.catalog(std::slice::from_ref(&info_epoch2));
        assert!(state.get(canvas, None).unwrap().is_none(), "epoch bump must isolate cached thumbnails");

        // All disk entries stay strictly `.thumb` within `make_room` bounds (zero orphan files).
        let shared = Arc::clone(&state.worker.as_ref().unwrap().shared);
        for n in 0..DISK_ITEMS {
            std::fs::write(canonical.join(format!("{n:064x}.thumb")), [0u8]).unwrap();
        }
        make_room_indexed(&canonical, 1024, Some(&shared.disk_index)).unwrap();
        let disk_count = std::fs::read_dir(&canonical).unwrap().count();
        assert!(disk_count < DISK_ITEMS);
        let non_thumb = std::fs::read_dir(&canonical).unwrap().filter_map(|e| e.ok()).filter(|e| !e.file_name().to_string_lossy().ends_with(".thumb")).count();
        assert_eq!(non_thumb, 0, "stale-while-revalidate must leave zero orphan non-.thumb files");
    }

    #[test]
    fn pending_none_source_upgrades_when_active_canonical_arrives() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let shared = Arc::new(Shared::default());
        let mut state = State { worker: Some(Worker { shared: Arc::clone(&shared) }), ..Default::default() };
        state.access(Some(&access));

        let mut k_net = make_key(1);
        k_net.scope = access.scope().clone();
        k_net.info.owner = k_net.scope.profile;
        k_net.info.canvas = CanvasId::new(&hex(1)).unwrap();
        k_net.info.revision = 1;
        let c_net = k_net.info.canvas;

        let mut k1 = make_key(2);
        k1.scope = access.scope().clone();
        k1.info.owner = k1.scope.profile;
        k1.info.canvas = CanvasId::new(&hex(2)).unwrap();
        k1.info.revision = 1;
        let c1 = k1.info.canvas;

        state.catalog(&[k_net.info.clone(), k1.info.clone()]);

        // Both start as network-only jobs (`source: None`), with c_net ahead of c1.
        assert!(state.get(c_net, None).unwrap().is_none());
        assert!(state.get(c1, None).unwrap().is_none());
        assert_eq!(lock(&shared).requests.len(), 2);
        assert_eq!(lock(&shared).requests[0].key.info.canvas, c_net);
        assert!(lock(&shared).requests[1].source.is_none());

        // Active canonical WorldState arrives for c1 while c1 is still pending with source: None.
        let mut scene = WorldState::new(c1, k1.info.owner, k1.info.name.clone()).unwrap();
        let mut stroke = simple_stroke(50, 1, c1, vec![[-40.0, 0.0], [40.0, 0.0]], [1.0, 0.0, 0.0, 1.0], false);
        stroke.owner = k1.info.owner;
        scene
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&hex(70_001)).unwrap(),
                    canvas: c1,
                    author: k1.info.owner,
                    device: k1.scope.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke },
                },
            })
            .unwrap();
        assert!(state.get(c1, Some(Arc::new(scene))).unwrap().is_none());

        // Pending job for c1 must be upgraded in-place (not duplicated) AND prioritized ahead of c_net!
        let upgraded = {
            let mut mailbox = lock(&shared);
            assert_eq!(mailbox.requests.len(), 2, "upgrading pending job must not duplicate queue entries");
            assert_eq!(mailbox.requests[0].key.info.canvas, c1, "local rasterization must be prioritized ahead of slow network jobs");
            assert!(mailbox.requests[0].source.is_some(), "pending job source must upgrade from None to Some(world_state)");
            assert_eq!(mailbox.requests[1].key.info.canvas, c_net);
            assert!(mailbox.requests[1].source.is_none());
            mailbox.requests.pop_front().unwrap()
        };

        // Running `prepare` on the upgraded job renders locally with zero network access.
        let (thumb, has_ink) = prepare(root.path(), &shared, &upgraded, None, None).unwrap();
        assert!(has_ink);
        assert_eq!(thumb.revision, 1);
        assert!(thumb.rgba.as_chunks::<4>().0.iter().any(|px| px[0] > 200 && px[1] < 100 && px[2] < 100));
    }

    #[test]
    fn ew21_rev0_instant_white_inflight_dedup_fair_sched_retained_source_and_gte_prepare() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let shared = Arc::new(Shared::default());
        let mut state = State { worker: Some(Worker { shared: Arc::clone(&shared) }), ..Default::default() };
        state.access(Some(&access));

        let mut k0 = make_key(1);
        k0.scope = access.scope().clone();
        k0.info.owner = k0.scope.profile;
        k0.info.revision = 0;
        let c0 = k0.info.canvas;

        let mut k1 = k0.clone();
        k1.info.canvas = CanvasId::new(&hex(2)).unwrap();
        k1.info.revision = 1;
        let c1 = k1.info.canvas;

        let mut k2 = k0.clone();
        k2.info.canvas = CanvasId::new(&hex(3)).unwrap();
        k2.info.revision = 1;

        state.catalog(&[k0.info.clone(), k1.info.clone(), k2.info.clone()]);

        // 1. Rev 0 synthesizes instant 160x100 white thumbnail with zero queued worker job.
        let blank = state.get(c0, None).unwrap().expect("rev 0 must synthesize instant thumbnail");
        assert_eq!((blank.width, blank.height, blank.revision), (WIDTH, HEIGHT, 0));
        assert!(is_blank_thumbnail(&blank));
        assert!(!state.is_pending(c0));
        assert!(lock(&shared).requests.is_empty());

        // 2. `in_flight` prevents `upgrade_pending_job` from enqueuing a duplicate when worker popped c1.
        assert!(state.get(c1, None).unwrap().is_none());
        let mut scene1 = WorldState::new(c1, k1.info.owner, k1.info.name.clone()).unwrap();
        let mut s1 = simple_stroke(1, 1, c1, vec![[0.0, 0.0], [20.0, 0.0]], [1.0, 0.0, 0.0, 1.0], false);
        s1.owner = k1.info.owner;
        scene1
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&hex(80_001)).unwrap(),
                    canvas: c1,
                    author: k1.info.owner,
                    device: k1.scope.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: s1 },
                },
            })
            .unwrap();
        let scene1_arc = Arc::new(scene1.clone());
        {
            let mut mb = lock(&shared);
            let popped = mb.requests.pop_front().unwrap();
            mb.in_flight = Some((popped.key.info.canvas, popped.key.info.revision, popped.generation, false));
        }
        assert!(state.get(c1, Some(Arc::clone(&scene1_arc))).unwrap().is_none());
        assert!(lock(&shared).requests.is_empty(), "upgrade_pending_job must not duplicate an in-flight canvas job of equal/newer revision");
        lock(&shared).in_flight = None;

        // 3. `prepare()` accepts `world.revision >= job.key.info.revision` (aligned with `get()`).
        let mut scene2 = scene1;
        let mut s2 = simple_stroke(2, 1, c1, vec![[0.0, 10.0], [20.0, 10.0]], [0.0, 1.0, 0.0, 1.0], false);
        s2.owner = k1.info.owner;
        scene2
            .apply(&AcceptedOp {
                revision: 2,
                op: WorldOp {
                    id: OpId::new(&hex(80_002)).unwrap(),
                    canvas: c1,
                    author: k1.info.owner,
                    device: k1.scope.device,
                    sequence: 2,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: s2 },
                },
            })
            .unwrap();
        let scene2_arc = Arc::new(scene2);
        let job_gte = Job {
            key: k1.clone(),
            generation: lock(&shared).generation,
            job_source: JobSource::Shared(access.copy_for_worker()),
            source: Some(Arc::clone(&scene2_arc)),
            disk_checked: false,
        };
        let transport = Transport::new(None).unwrap();
        let (thumb_gte, _) = prepare(root.path(), &shared, &job_gte, None, Some(&transport)).unwrap();
        assert_eq!(thumb_gte.revision, 2);

        // 4. `observe()` retains `Arc<WorldState>` through debounce into `flush()`.
        let mut info2 = k1.info.clone();
        info2.revision = 2;
        state.pending.remove(&c1);
        state.last_observe_at.insert(c1, Instant::now());
        state.observe(&info2, Some(Arc::clone(&scene2_arc)));
        state.flush(c1);
        let flushed = lock(&shared).requests.pop_front().expect("flush must enqueue debounced c1");
        assert!(flushed.source.is_some(), "flushed debounced job must retain Arc<WorldState>");

        // 5. Fair scheduling serves a waiting `source: None` job after `MAX_LOCAL_STREAK` local jobs.
        let mut q = VecDeque::new();
        for _ in 0..3 {
            q.push_back(Job {
                key: k1.clone(),
                generation: 0,
                job_source: JobSource::Shared(access.copy_for_worker()),
                source: Some(Arc::clone(&scene1_arc)),
                disk_checked: true,
            });
        }
        q.push_back(Job { key: k2.clone(), generation: 0, job_source: JobSource::Shared(access.copy_for_worker()), source: None, disk_checked: true });
        let mut streak = 0u8;
        assert!(pop_next_job(&mut q, &mut streak).unwrap().source.is_some());
        assert!(pop_next_job(&mut q, &mut streak).unwrap().source.is_some());
        assert!(pop_next_job(&mut q, &mut streak).unwrap().source.is_none(), "network job must not be starved past MAX_LOCAL_STREAK");
        assert_eq!(streak, 0);
    }

    #[test]
    fn ew21_disk_cache_evicts_previous_revision_per_canvas_and_ew22_blocks_equal_rev_blank() {
        let root = tempfile::tempdir().unwrap();
        let access = make_access(root.path());
        let shared = Arc::new(Shared::default());
        let mut k1 = make_key(1);
        k1.scope = access.scope().clone();
        k1.info.owner = k1.scope.profile;
        k1.info.revision = 1;
        let mut k2 = k1.clone();
        k2.info.revision = 2;

        let p1 = root.path().join(format!("{}.thumb", k1.id().unwrap()));
        let p2 = root.path().join(format!("{}.thumb", k2.id().unwrap()));
        let art = Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![80u8; (WIDTH * HEIGHT * 4) as usize], revision: 1 };
        let art2 = Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![40u8; (WIDTH * HEIGHT * 4) as usize], revision: 2 };
        write_cache_indexed(root.path(), &p1, &k1, &art, Some(&shared.disk_index)).unwrap();
        assert!(p1.exists());
        write_cache_indexed(root.path(), &p2, &k2, &art2, Some(&shared.disk_index)).unwrap();
        assert!(p2.exists());
        assert!(!p1.exists(), "writing rev 2 for same canvas must evict previous rev 1 file");

        // EW-22: blank completion at equal revision must NOT overwrite non-blank thumbnail while visible ink remains.
        let mut state = State { worker: Some(Worker { shared: Arc::clone(&shared) }), ..Default::default() };
        state.access(Some(&access));
        state.catalog(std::slice::from_ref(&k2.info));
        let generation = lock(&shared).generation;
        lock(&shared).completed.push_back(Completed { key: k2.clone(), generation, has_visible_ink: true, result: Ok(art2.clone()) });
        state.poll();
        lock(&shared).completed.push_back(Completed {
            key: k2,
            generation,
            has_visible_ink: true,
            result: Ok(Thumbnail { width: WIDTH, height: HEIGHT, rgba: vec![255u8; (WIDTH * HEIGHT * 4) as usize], revision: 2 }),
        });
        state.poll();
        let kept = state.get(k1.info.canvas, None).unwrap().unwrap();
        assert_eq!(kept.rgba, art2.rgba, "blank thumbnail at equal revision must not overwrite non-blank artwork when visible ink remains");
    }

    #[test]
    fn sk_d10_wide_canvas_thumbnail_frames_below_min_root_zoom() {
        let canvas = CanvasId::new(&hex(42)).unwrap();
        let author = OwnerId::new(&hex(43)).unwrap();
        let device = DeviceId::new(&hex(44)).unwrap();
        let mut world = WorldState::new(canvas, author, "Wide".into()).unwrap();
        let mut left = simple_stroke(1, 1, canvas, vec![[-8000.0, 0.0], [-7900.0, 0.0]], [1.0, 0.0, 0.0, 1.0], false);
        left.owner = author;
        left.width = 400.0;
        let mut right = simple_stroke(2, 1, canvas, vec![[7900.0, 0.0], [8000.0, 0.0]], [0.0, 0.0, 1.0, 1.0], false);
        right.owner = author;
        right.width = 400.0;
        for (rev, stroke) in [(1, left), (2, right)] {
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex(90_000 + u128::from(rev))).unwrap(),
                        canvas,
                        author,
                        device,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        let view = compute_thumbnail_viewport(&world).unwrap();
        assert_eq!(view.camera.region.depth, 0);
        assert!(
            view.camera.zoom < photocraft_scene::coordinates::MIN_ROOT_ZOOM,
            "wide canvas thumbnail must zoom below MIN_ROOT_ZOOM, got {}",
            view.camera.zoom
        );
        let thumb = render_scene(&world, &mut |_| Err(error("no media")), &mut || true).unwrap();
        assert_eq!((thumb.width, thumb.height), (WIDTH, HEIGHT));
        assert!(!is_blank_thumbnail(&thumb), "wide overview thumbnail must render artwork");
    }
}

//! Native unlimited on-PC Local Canvases bridge connecting `Session` to `LocalWorldWorker`.
use super::{Account, CopyToLocalDone, CopyToLocalStatus, Session, Viewer, WorldMode, apply_optimistic_edit, error, new_op_id};
use crate::Result;
use photocraft_room_client::{
    local_world::{LocalCommand, LocalEvent, LocalWorldWorker},
    world_queue::{ViewerState, WorldScope},
};
use photocraft_scene::{
    CanvasId,
    shared::{Edit, RasterPatch, WorldState, media::AssetHash},
    world_protocol as wire,
};
use std::{
    path::PathBuf,
    sync::{Arc, mpsc::SyncSender},
};

pub(crate) type LocalImportReply = SyncSender<std::result::Result<wire::CanvasSummary, String>>;

pub(super) struct CopyCommit {
    pub(super) sequence: u64,
    pub(super) source_canvas: CanvasId,
    pub(super) target_name: String,
}

impl Session {
    pub fn enable_local_worlds(&mut self, dir: PathBuf) -> Result<()> {
        if self.worlds.local_configured {
            return Err(error("Local canvas storage is already configured"));
        }
        let worker = LocalWorldWorker::start(dir).map_err(error)?;
        let (profile, device) = worker.identity();
        let root = worker.root().to_path_buf();
        if !self.worlds.assets.is_started() {
            self.enable_world_assets(root.join(".assets-cache"))?;
        }
        if !self.worlds.thumbnails.is_started() {
            self.enable_world_thumbnails(root.join(".thumbnails-cache"), None)?;
        }
        if let Some(wakeup) = self.worlds.wakeup.get() {
            worker.set_wakeup(wakeup);
        }
        self.worlds.local_account = Some(Account { endpoint: "local".into(), profile, device });
        self.worlds.local_root = Some(root);
        self.worlds.local_worker = Some(worker);
        self.worlds.local_worker_stopped = false;
        self.worlds.local_configured = true;
        if self.worlds.is_local() {
            self.sync_thumbnail_mode();
        }
        Ok(())
    }

    pub(super) fn sync_thumbnail_mode(&mut self) {
        match self.worlds.mode {
            WorldMode::Shared => self.thumbnail_set_shared(),
            WorldMode::Local => {
                if let (Some(root), Some(account)) = (self.worlds.local_root.clone(), self.worlds.local_account.as_ref()) {
                    let scope = WorldScope { endpoint: account.endpoint.clone(), profile: account.profile, device: account.device };
                    self.thumbnail_set_local(root, scope);
                }
            }
        }
    }

    pub(super) fn local_world_request(&mut self, action: wire::Action) -> Result<u64> {
        if self.worlds.requests.len() >= 128 {
            return Err(error("Local canvas requests are busy; try again shortly"));
        }
        let cmd = match &action {
            wire::Action::List { .. } => LocalCommand::List,
            wire::Action::Trash { .. } => LocalCommand::Trash,
            wire::Action::Create { canvas, name } => LocalCommand::Create { canvas: *canvas, name: name.clone() },
            wire::Action::Delete { canvas, expected_epoch } => LocalCommand::Delete { canvas: *canvas, expected_epoch: *expected_epoch },
            wire::Action::RestoreOriginal { canvas, expected_epoch } => LocalCommand::RestoreOriginal { canvas: *canvas, expected_epoch: *expected_epoch },
            wire::Action::FetchMedia { canvas, hash, offset } => LocalCommand::FetchMedia { canvas: *canvas, hash: *hash, offset: *offset },
            _ => return Err(error("This action is only available for Shared Canvases")),
        };
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.send(cmd).map_err(error)?;
        self.worlds.requests.insert(sequence, action.clone());
        if !matches!(action, wire::Action::FetchMedia { .. }) {
            self.worlds.error = None;
        }
        Ok(sequence)
    }

    pub(super) fn local_open(&mut self, canvas: CanvasId) -> Result<()> {
        if self.worlds.view_needs_save() {
            self.world_save_view()?;
        }
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.send(LocalCommand::Open(canvas)).map_err(error)?;
        self.worlds.requests.insert(sequence, wire::Action::Info { canvas });
        self.worlds.selected = Some(canvas);
        self.worlds.active = None;
        self.worlds.prepared_index = None;
        self.worlds.saved_view = None;
        self.worlds.tour_playback = None;
        self.worlds.flight = None;
        self.worlds.invitation = None;
        self.worlds.invite_preview = None;
        self.worlds.optimistic_edits.retain(|(_, c, _, _)| *c != canvas);
        self.worlds.assets.reset();
        self.worlds.peers.clear();
        self.worlds.peers_received = None;
        self.worlds.members.clear();
        self.worlds.error = None;
        self.worlds.activation = self.worlds.activation.saturating_add(1);
        self.worlds.record_local_mru(canvas);
        Ok(())
    }

    pub(super) fn local_ensure_full_history(&mut self, canvas: CanvasId) -> Result<bool> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.load_full_history(canvas).map_err(error)?;
        self.worlds.history_backfill = Some((canvas, sequence));
        Ok(true)
    }

    pub(super) fn local_edit(&mut self, canvas: CanvasId, action: Edit) -> Result<()> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let optimistic = matches!(
            action,
            Edit::AddStroke { .. }
                | Edit::SetStrokeVisible { .. }
                | Edit::SetMediaVisible { .. }
                | Edit::SetPatchVisible { .. }
                | Edit::UpdateLayer { .. }
                | Edit::ReorderLayers { .. }
        );
        if optimistic {
            let op_id = new_op_id()?;
            let sequence = worker.edit_with_id(canvas, op_id, action.clone()).map_err(error)?;
            self.worlds.pending.insert(sequence);
            self.worlds.optimistic_edits.push_back((sequence, canvas, op_id, action.clone()));
            if let (Some(account), Some(active)) = (self.worlds.local_account.clone(), self.worlds.active.as_mut())
                && active.info.canvas == canvas
            {
                apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, op_id, &action);
                self.worlds.prepared_index = None;
            }
        } else {
            let sequence = worker.send(LocalCommand::Edit { canvas, action }).map_err(error)?;
            self.worlds.pending.insert(sequence);
        }
        self.worlds.record_local_mru(canvas);
        Ok(())
    }

    pub(super) fn local_add_patch(&mut self, canvas: CanvasId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<()> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let op_id = new_op_id()?;
        let sequence = worker.add_patch_with_id(canvas, op_id, patch.clone(), blobs).map_err(error)?;
        self.worlds.pending.insert(sequence);
        let action = Edit::AddPatch { patch: Box::new(patch) };
        self.worlds.optimistic_edits.push_back((sequence, canvas, op_id, action.clone()));
        if let (Some(account), Some(active)) = (self.worlds.local_account.clone(), self.worlds.active.as_mut())
            && active.info.canvas == canvas
        {
            apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, op_id, &action);
            self.worlds.prepared_index = None;
        }
        self.worlds.record_local_mru(canvas);
        Ok(())
    }

    pub(super) fn local_save_view(&mut self, canvas: CanvasId, state: ViewerState, viewer: Viewer) -> Result<()> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.save_view(canvas, state).map_err(error)?;
        self.worlds.view_pending.insert(sequence, (canvas, viewer));
        self.worlds.pending.insert(sequence);
        Ok(())
    }

    pub(super) fn local_request_patch_blob(&mut self, canvas: CanvasId, hash: AssetHash) -> Result<Option<Arc<Vec<u8>>>> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.read_patch_blob(canvas, hash).map_err(error)?;
        let key = (canvas, hash);
        self.worlds.pending_patch_blobs.insert(key);
        self.worlds.patch_blob_requests.insert(sequence, key);
        Ok(None)
    }

    pub(super) fn local_purge_trashed(&mut self, canvas: CanvasId) -> Result<u64> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.send(LocalCommand::PurgeTrashed { canvas }).map_err(error)?;
        self.worlds.error = None;
        Ok(sequence)
    }

    pub(crate) fn local_submit_copy_commit(
        &mut self,
        source_canvas: CanvasId,
        target_name: String,
        world: Box<WorldState>,
        view: ViewerState,
        blobs: Vec<(AssetHash, Vec<u8>)>,
        thumb: Option<Vec<u8>>,
    ) -> Result<()> {
        let worker = self.worlds.local_worker.as_ref().ok_or_else(|| error("Local canvas worker unavailable"))?;
        let sequence = worker.send(LocalCommand::ImportCanvas { world, view: Some(view), blobs, thumb }).map_err(error)?;
        self.worlds.copy_commit = Some(CopyCommit { sequence, source_canvas, target_name: target_name.clone() });
        if let Some(status) = &mut self.worlds.copy_to_local {
            status.busy = true;
            status.message = "Saving local canvas on PC…".into();
        }
        Ok(())
    }

    pub(crate) fn local_submit_restore_import(
        &mut self,
        world: Box<WorldState>,
        view: Option<ViewerState>,
        blobs: Vec<(AssetHash, Vec<u8>)>,
        thumb: Option<Vec<u8>>,
        reply: LocalImportReply,
    ) -> Result<()> {
        let worker = match self.worlds.local_worker.as_ref() {
            Some(worker) => worker,
            None => {
                let msg = "Local canvas worker unavailable".to_owned();
                let _ = reply.send(Err(msg.clone()));
                return Err(error(msg));
            }
        };
        let sequence = match worker.send(LocalCommand::ImportCanvas { world, view, blobs, thumb }) {
            Ok(sequence) => sequence,
            Err(err) => {
                let msg = err.to_string();
                let _ = reply.send(Err(msg.clone()));
                return Err(error(msg));
            }
        };
        self.worlds.local_import_reply = Some((sequence, reply));
        Ok(())
    }

    pub(super) fn try_dispatch_pending_copy_to_local(&mut self) {
        let Some(pending) = self.worlds.pending_copy.clone() else {
            return;
        };
        if self.worlds.is_local() || !self.worlds.connected() {
            self.worlds.pending_copy = None;
            if let Some(status) = &mut self.worlds.copy_to_local {
                status.busy = false;
                status.error = Some("Shared canvas session changed before copy began".into());
                status.message = "Shared canvas session changed before copy began".into();
            }
            return;
        }
        let Some(active) = self.worlds.active.as_ref().filter(|a| a.info.canvas == pending.source_canvas) else {
            return;
        };
        if active.pending > 0 || self.worlds.has_pending_edits() {
            return;
        }
        let catalog_rev = self.worlds.items.iter().find(|item| item.canvas == pending.source_canvas).map_or(active.canonical.revision, |item| item.revision);
        if active.canonical.revision < catalog_rev {
            if let Some(status) = &mut self.worlds.copy_to_local {
                status.message = format!("Syncing latest canvas history ({} → {catalog_rev})…", active.canonical.revision);
            }
            return;
        }
        if !active.canonical.has_full_history() {
            if let Some(status) = &mut self.worlds.copy_to_local {
                status.message = "Loading full canvas history…".into();
            }
            if !self.worlds.world_history_loading(pending.source_canvas)
                && let Err(err) = self.world_ensure_full_history(pending.source_canvas)
            {
                self.worlds.pending_copy = None;
                self.worlds.copy_to_local = Some(CopyToLocalStatus {
                    source_canvas: pending.source_canvas,
                    target_name: pending.target_name,
                    busy: false,
                    completed: 0,
                    total: 0,
                    message: err.to_string(),
                    done: None,
                    error: Some(err.to_string()),
                });
            }
            return;
        }
        self.worlds.pending_copy = None;
        if let Err(err) = self.world_start_copy_to_local_job(pending.source_canvas, pending.local_canvas, pending.target_name.clone()) {
            self.worlds.copy_to_local = Some(CopyToLocalStatus {
                source_canvas: pending.source_canvas,
                target_name: pending.target_name,
                busy: false,
                completed: 0,
                total: 0,
                message: err.to_string(),
                done: None,
                error: Some(err.to_string()),
            });
        }
    }

    pub(super) fn poll_local_worlds(&mut self) {
        loop {
            let polled = self.worlds.local_worker.as_ref().map(LocalWorldWorker::poll);
            match polled {
                Some(Ok(event)) => self.local_world_event(event),
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    if !self.worlds.local_worker_stopped {
                        self.local_world_event(LocalEvent::Stopped { message: String::new() });
                    }
                    break;
                }
                _ => break,
            }
        }
        self.try_dispatch_pending_copy_to_local();
    }

    fn local_world_event(&mut self, event: LocalEvent) {
        match event {
            LocalEvent::Stopped { message } => self.local_event_stopped(message),
            LocalEvent::Canvas { sequence, info } => self.local_event_canvas(sequence, info),
            LocalEvent::Error { sequence, message } => self.local_event_error(sequence, message),
            LocalEvent::Canvases { sequence, items } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.requests.remove(&sequence);
                self.worlds.fresh_catalog = true;
                self.worlds.items = items;
                self.worlds.sort_canvases();
                self.thumbnail_catalog_changed();
            }
            LocalEvent::Trash { sequence, items } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.requests.remove(&sequence);
                self.worlds.trash = items;
            }
            LocalEvent::Deleted { sequence, canvas } => self.local_event_deleted(sequence, canvas),
            LocalEvent::Purged { sequence, canvas } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.requests.remove(&sequence);
                self.worlds.trash.retain(|item| item.canvas != canvas);
                self.thumbnail_remove(canvas);
                self.worlds.notice = Some("Local canvas permanently deleted from this PC.".into());
            }
            LocalEvent::State { info, canonical, display, view } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.requests.retain(|_, action| !matches!(action, wire::Action::Info { canvas } if *canvas == info.canvas));
                if !self.worlds.items.iter().any(|item| item.canvas == info.canvas) {
                    self.worlds.items.push(info.clone());
                    self.worlds.sort_canvases();
                    self.thumbnail_catalog_changed();
                }
                self.world_event_state(info, canonical, display, 0, view, None);
            }
            LocalEvent::Saved { sequence, operation } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.optimistic_edits.retain(|(seq, _, _, _)| *seq != sequence);
                if !self.worlds.pending.remove(&sequence) {
                    return;
                }
                if let Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } = operation.action {
                    self.worlds.record_durable_stroke(operation.canvas, stroke.id);
                }
                self.worlds.error = None;
            }
            LocalEvent::ViewSaved { sequence, .. } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.pending.remove(&sequence);
                if let Some((canvas, viewer)) = self.worlds.view_pending.remove(&sequence)
                    && self.worlds.active.as_ref().is_some_and(|active| active.info.canvas == canvas)
                {
                    self.worlds.saved_view = Some((canvas, viewer));
                }
            }
            LocalEvent::PatchBlob { sequence, canvas, hash, bytes } => {
                if !self.worlds.is_local() {
                    return;
                }
                self.worlds.patch_blob_requests.remove(&sequence);
                self.worlds.pending_patch_blobs.remove(&(canvas, hash));
                self.worlds.cache_patch_blob(canvas, hash, bytes);
            }
            LocalEvent::MediaChunk { sequence, bytes, total } => {
                if !self.worlds.is_local() {
                    return;
                }
                let req = self.worlds.requests.remove(&sequence);
                self.world_asset_response(sequence, req.as_ref(), &wire::Response::MediaChunk { bytes, total });
            }
        }
    }

    fn local_event_stopped(&mut self, message: String) {
        self.worlds.local_worker_stopped = true;
        let formatted = if message.trim().is_empty() {
            "Local canvas storage stopped; restart Komaphone".to_owned()
        } else {
            format!("Local canvas storage stopped: {message}; restart Komaphone")
        };
        if let Some(commit) = self.worlds.copy_commit.take() {
            self.worlds.copy_to_local = Some(CopyToLocalStatus {
                source_canvas: commit.source_canvas,
                target_name: commit.target_name,
                busy: false,
                completed: 0,
                total: 0,
                message: formatted.clone(),
                done: None,
                error: Some(formatted.clone()),
            });
        }
        if let Some((_, reply)) = self.worlds.local_import_reply.take() {
            let _ = reply.send(Err(formatted.clone()));
        }
        if self.worlds.is_local() {
            self.worlds.error = Some(formatted);
            self.worlds.pending.clear();
            self.worlds.view_pending.clear();
            self.worlds.optimistic_edits.clear();
            self.worlds.pending_patch_blobs.clear();
            self.worlds.patch_blob_requests.clear();
            self.worlds.requests.clear();
            self.worlds.auto_open.clear();
            self.worlds.history_backfill = None;
        }
    }

    fn local_event_canvas(&mut self, sequence: u64, info: wire::CanvasSummary) {
        if self.worlds.copy_commit.as_ref().is_some_and(|commit| commit.sequence == sequence)
            && let Some(commit) = self.worlds.copy_commit.take()
        {
            self.worlds.copy_to_local = Some(CopyToLocalStatus {
                source_canvas: commit.source_canvas,
                target_name: info.name.clone(),
                busy: false,
                completed: 1,
                total: 1,
                message: format!("Copied \"{}\" to Local Canvases", info.name),
                done: Some(CopyToLocalDone { source_canvas: commit.source_canvas, local_canvas: info.canvas, name: info.name.clone() }),
                error: None,
            });
            if self.worlds.is_local() {
                self.upsert_local_catalog_item(info);
            }
            return;
        }
        if self.worlds.local_import_reply.as_ref().is_some_and(|(seq, _)| *seq == sequence)
            && let Some((_, reply)) = self.worlds.local_import_reply.take()
        {
            let _ = reply.send(Ok(info.clone()));
            if self.worlds.is_local() {
                self.upsert_local_catalog_item(info);
            }
            return;
        }
        if !self.worlds.is_local() {
            return;
        }
        let req = self.worlds.requests.remove(&sequence);
        let is_restore = matches!(req, Some(wire::Action::RestoreOriginal { .. }));
        if is_restore {
            self.worlds.trash.retain(|item| item.canvas != info.canvas);
        }
        let should_open = self.worlds.auto_open.remove(&sequence) || is_restore;
        let canvas_id = info.canvas;
        self.upsert_local_catalog_item(info);
        if should_open {
            let _ = self.world_open(canvas_id);
        }
    }

    fn upsert_local_catalog_item(&mut self, info: wire::CanvasSummary) {
        if let Some(old) = self.worlds.items.iter_mut().find(|old| old.canvas == info.canvas) {
            *old = info;
        } else {
            self.worlds.items.push(info);
        }
        self.worlds.sort_canvases();
        self.thumbnail_catalog_changed();
    }

    fn local_event_deleted(&mut self, sequence: u64, canvas: CanvasId) {
        if !self.worlds.is_local() {
            return;
        }
        self.worlds.requests.remove(&sequence);
        self.worlds.items.retain(|item| item.canvas != canvas);
        self.worlds.local_mru_ms.remove(&canvas);
        self.worlds.optimistic_edits.retain(|(_, c, _, _)| *c != canvas);
        self.worlds.patch_blobs.retain(|(c, _), _| *c != canvas);
        self.worlds.patch_blobs_order.retain(|(c, _)| *c != canvas);
        self.worlds.patch_blobs_bytes = self.worlds.patch_blobs.values().map(|b| b.len()).sum();
        self.worlds.pending_patch_blobs.retain(|(c, _)| *c != canvas);
        self.worlds.patch_blob_requests.retain(|_, (c, _)| *c != canvas);
        if self.worlds.history_backfill.is_some_and(|(c, _)| c == canvas) {
            self.worlds.history_backfill = None;
        }
        self.thumbnail_remove(canvas);
        if self.worlds.selected == Some(canvas) {
            self.worlds.active = None;
            self.worlds.prepared_index = None;
            self.worlds.selected = None;
            self.worlds.tour_playback = None;
            self.worlds.flight = None;
            self.worlds.assets.reset();
            self.worlds.activation = self.worlds.activation.saturating_add(1);
        }
        let _ = self.local_world_request(wire::Action::Trash { after: None, limit: wire::MAX_PAGE });
        self.worlds.notice = Some("Local canvas moved to Trash. You can restore it or delete it permanently from Trash.".into());
    }

    fn local_event_error(&mut self, sequence: u64, message: String) {
        if self.worlds.copy_commit.as_ref().is_some_and(|commit| commit.sequence == sequence)
            && let Some(commit) = self.worlds.copy_commit.take()
        {
            self.worlds.copy_to_local = Some(CopyToLocalStatus {
                source_canvas: commit.source_canvas,
                target_name: commit.target_name,
                busy: false,
                completed: 0,
                total: 0,
                message: message.clone(),
                done: None,
                error: Some(message),
            });
            return;
        }
        if self.worlds.local_import_reply.as_ref().is_some_and(|(seq, _)| *seq == sequence)
            && let Some((_, reply)) = self.worlds.local_import_reply.take()
        {
            let _ = reply.send(Err(message));
            return;
        }
        if !self.worlds.is_local() {
            return;
        }
        self.world_event_error(sequence, message);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::worlds::Canvas;
    use photocraft_party::protocol::RpcResponse;
    use photocraft_room_client::{
        CredentialStore, Outbox,
        world_worker::{Event as RemoteEvent, WorldAccess},
    };
    use photocraft_scene::{
        OwnerId, RegionKey, Srgba,
        shared::{AcceptedOp, DeviceId, OpId, PatchId, PatchKind, WorldOp},
    };
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct MemCredentials(Mutex<BTreeMap<(String, String), String>>);
    impl CredentialStore for MemCredentials {
        fn get(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(&(namespace.into(), key.into())).cloned())
        }
        fn set(&self, namespace: &str, key: &str, value: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().insert((namespace.into(), key.into()), value.into());
            Ok(())
        }
        fn remove(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().remove(&(namespace.into(), key.into()));
            Ok(())
        }
    }

    fn make_remote_access(root: &Path, name: &str) -> WorldAccess {
        let mut room = Outbox::open(root.join(format!("{name}.db")), Box::<MemCredentials>::default()).unwrap();
        room.configure("http://127.0.0.1:1", name).unwrap();
        let pair = room.next().unwrap().unwrap();
        let profile = room.status().profile.unwrap();
        room.acknowledge(&pair, &RpcResponse::Paired { participant: profile }).unwrap();
        WorldAccess::from_room(&room).unwrap().unwrap()
    }

    fn poll_until(session: &mut Session, mut pred: impl FnMut(&Session) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            session.poll_worlds();
            if pred(session) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        session.poll_worlds();
        assert!(pred(session), "condition timed out (error={:?})", session.worlds.error);
    }

    #[test]
    fn activation_handoff_and_remote_events_are_isolated_from_active_local_mode() {
        let root = tempfile::tempdir().unwrap();
        let access_a = make_remote_access(root.path(), "RemoteA");
        let mut session = Session::new();
        session.enable_worlds(root.path().join("world-queue.sqlite3"), Default::default()).unwrap();
        session.enable_local_worlds(root.path().join("local-canvases")).unwrap();

        session.set_world_mode(WorldMode::Local).unwrap();
        let created = session.execute("komaphone.world.create", json!({"name": "Local Safe"})).unwrap();
        let local_id = CanvasId::new(created["canvas"].as_str().unwrap()).unwrap();
        poll_until(&mut session, |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == local_id));
        let activation_before = session.worlds.activation;

        // Remote sign-in while Local Canvas is open: `worlds.account` updates, Local stays intact!
        session.world_access(Some(access_a.copy_for_worker())).unwrap();
        poll_until(&mut session, |s| s.worlds.account.as_ref().is_some_and(|a| a.profile == access_a.scope().profile));
        assert!(session.worlds.is_local());
        assert_eq!(session.worlds.activation, activation_before);
        assert_eq!(session.worlds.active.as_ref().unwrap().info.canvas, local_id);
        assert_eq!(session.worlds.active_account(), session.worlds.local_account.as_ref());

        // Stale remote catalog event or remote worker stop must NOT wipe or error Local mode!
        let foreign_summary = wire::CanvasSummary {
            canvas: CanvasId::new(&format!("{:032x}", 777)).unwrap(),
            owner: access_a.scope().profile,
            name: "Foreign Cloud".into(),
            import_origin: None,
            initial_name: "Foreign Cloud".into(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
        };
        session.world_event(RemoteEvent::CachedCanvases { items: vec![foreign_summary] });
        assert!(!session.worlds.items.iter().any(|i| i.name == "Foreign Cloud"));
        assert_eq!(session.worlds.active.as_ref().unwrap().info.canvas, local_id);

        // Remote suspend + sign-out while Local Canvas is open: `worlds.account` becomes None, Local stays intact!
        session.suspend_world_access();
        session.world_access(None).unwrap();
        poll_until(&mut session, |s| s.worlds.account.is_none());
        assert!(session.worlds.is_local());
        assert_eq!(session.worlds.activation, activation_before);
        assert_eq!(session.worlds.active.as_ref().unwrap().info.canvas, local_id);
        assert!(session.worlds.error.is_none());

        // Remote worker stop surfaces only when switching to Shared mode, never interrupting Local mode!
        session.world_event(RemoteEvent::Stopped { message: "simulated remote halt".into() });
        assert!(session.worlds.error.is_none());
        assert!(!session.worlds.worker_stopped());
        // Transient local error still clears on LocalEvent::State even while remote worker is stopped,
        // and reopening a Local canvas drains its pending open entry in `worlds.requests`.
        session.worlds.error = Some("transient local error".into());
        session.world_open(local_id).unwrap();
        poll_until(&mut session, |s| s.worlds.active.as_ref().is_some_and(|a| a.info.canvas == local_id));
        assert!(session.worlds.error.is_none());
        assert_eq!(session.worlds.requests_pending(), 0);
        session.set_world_mode(WorldMode::Shared).unwrap();
        assert!(session.worlds.worker_stopped());
        assert!(session.worlds.error.as_deref().is_some_and(|e| e.contains("simulated remote halt")));
    }

    #[test]
    fn copy_to_local_downloads_uncached_patch_blob_via_fetch_media_and_supports_cancel() {
        let root = tempfile::tempdir().unwrap();
        let local_dir = root.path().join("local-canvases");
        let mut session = Session::new();
        session.enable_worlds(root.path().join("world-queue.sqlite3"), Default::default()).unwrap();
        session.enable_local_worlds(local_dir.clone()).unwrap();

        let owner = OwnerId::new(&format!("{:032x}", 501)).unwrap();
        let dev = DeviceId::new(&format!("{:032x}", 502)).unwrap();
        let src_canvas = CanvasId::new(&format!("{:032x}", 503)).unwrap();
        let (mask_png, mask_hash) = crate::world_flood_fill::encode_gray8_png(&[255u8; 16], 4, 4).unwrap();
        let patch_id = PatchId::new(&format!("{:032x}", 504)).unwrap();

        let mut world = WorldState::new(src_canvas, owner, "Uncached Fill".into()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&format!("{:032x}", 505)).unwrap(),
                    canvas: src_canvas,
                    author: owner,
                    device: dev,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::AddPatch {
                        patch: Box::new(RasterPatch {
                            id: patch_id,
                            canvas: src_canvas,
                            owner,
                            layer: 0,
                            anchor: RegionKey::default(),
                            offset: [0.0, 0.0],
                            width: 8.0,
                            height: 8.0,
                            pixel_w: 4,
                            pixel_h: 4,
                            kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 0.7, 0.3, 1.0] }, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
                            preserve_alpha: false,
                        }),
                    },
                },
            })
            .unwrap();
        let world_arc = Arc::new(world);
        let summary = wire::CanvasSummary {
            canvas: src_canvas,
            owner,
            name: "Uncached Fill".into(),
            import_origin: None,
            initial_name: "Uncached Fill".into(),
            revision: 1,
            epoch: 1,
            updated_ms: 500,
        };
        session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: dev });
        session.worlds.items = vec![summary.clone()];
        session.worlds.selected = Some(src_canvas);
        session.worlds.active = Some(Canvas {
            info: summary,
            canonical: Arc::clone(&world_arc),
            display: Arc::clone(&world_arc),
            pending: 0,
            viewer: Viewer { camera: photocraft_scene::coordinates::home(src_canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
            notice: None,
        });

        // 1. First test cancellation while copyToLocal is waiting for uncached FetchMedia blob.
        let _ = session.world_copy_to_local(src_canvas, Some("Cancelled Copy".into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            session.poll_world_assets();
            if session.worlds.requests.values().any(|a| matches!(a, wire::Action::FetchMedia { hash, .. } if *hash == mask_hash)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            session.worlds.requests.values().any(|a| matches!(a, wire::Action::FetchMedia { hash, .. } if *hash == mask_hash)),
            "copyToLocal must request uncached RasterPatch blob via FetchMedia"
        );
        session.world_cancel_copy_to_local().unwrap();
        poll_until(&mut session, |s| s.worlds.copy_to_local.as_ref().is_some_and(|st| !st.busy));
        assert!(session.worlds.copy_to_local.as_ref().unwrap().done.is_none());

        // 2. Now run copyToLocal again and deliver verified FetchMedia chunk to complete atomically!
        session.worlds.clear_copy_to_local();
        session.worlds.requests.clear();
        let (local_id, _) = session.world_copy_to_local(src_canvas, Some("Fetched Copy".into())).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            session.poll_world_assets();
            session.poll_local_worlds();
            if let Some((seq, req)) = session
                .worlds
                .requests
                .iter()
                .find(|(_, a)| matches!(a, wire::Action::FetchMedia { canvas, hash, .. } if *canvas == src_canvas && *hash == mask_hash))
                .map(|(s, a)| (*s, a.clone()))
            {
                session.worlds.requests.remove(&seq);
                session.world_asset_response(seq, Some(&req), &wire::Response::MediaChunk { bytes: mask_png.clone(), total: mask_png.len() as u64 });
            }
            if session.worlds.copy_to_local.as_ref().is_some_and(|st| !st.busy) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let done = session.worlds.copy_to_local.as_ref().unwrap().done.clone().expect("copyToLocal must finish after verified FetchMedia");
        assert_eq!(done.local_canvas, local_id);
        assert_eq!(done.name, "Fetched Copy");
        assert_eq!(photocraft_room_client::local_world::read_blob(&local_dir, local_id, mask_hash).unwrap().as_deref(), Some(mask_png.as_slice()));
    }
}

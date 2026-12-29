//! One bounded archive upload at a time through the existing authenticated worker.
use super::{Command, Event, ExportStatus, Scope, WorldExport, WorldFileAccess, current, error};
use crate::{Result, Session, world_media};
use photocraft_scene::{
    shared::{OpId, WorldState, archive_import::MAX_CHUNK_BYTES},
    world_protocol as wire,
};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

pub(super) struct Job {
    pub scope: Scope,
    action: WorldExport,
    files: Option<Arc<dyn WorldFileAccess>>,
    cancel: Arc<AtomicBool>,
    commit_started: AtomicBool,
}

pub(super) fn start(session: &mut Session, action: WorldExport, files: Option<Arc<dyn WorldFileAccess>>) -> Result<()> {
    let WorldExport::Restore { canvas, .. } = &action else { return Err(error("Expected archive restore")) };
    if !session.worlds.ready() {
        return Err(error(if session.worlds.is_local() { "Local canvas storage is unavailable" } else { "Sign in to restore an archive as a private canvas" }));
    }
    if session.worlds.assets.export.as_ref().is_some_and(|status| status.busy) || session.worlds.copy_to_local.as_ref().is_some_and(|status| status.busy) {
        return Err(error("A world export, restore, or local copy is already running"));
    }
    let account = session.worlds.active_account().cloned().ok_or_else(|| error("Sign in before restoring an archive"))?;
    let local_root = if session.worlds.is_local() {
        Some(session.worlds.local_root().ok_or_else(|| error("Local canvas storage is unavailable"))?.to_path_buf())
    } else {
        None
    };
    // A restored destination has no live canvas yet. When a canvas is open,
    // retain its cache scope so ordinary repaint requests cannot cancel import.
    let scope_canvas = session.worlds.active.as_ref().map_or(*canvas, |active| active.info.canvas);
    let assets = &mut session.worlds.assets;
    if assets.inner.scope.as_ref().is_some_and(|scope| scope.account != account || scope.canvas != scope_canvas || scope.local_root != local_root) {
        assets.reset();
    }
    let scope = Scope { account, canvas: scope_canvas, generation: assets.inner.generation, local_root };
    assets.inner.scope = Some(scope.clone());
    let cancel = Arc::new(AtomicBool::new(false));
    assets.inner.send(Command::Import(Job { scope, action, files, cancel: Arc::clone(&cancel), commit_started: AtomicBool::new(false) }))?;
    assets.inner.export_cancel = Some(cancel);
    assets.error = None;
    assets.export = Some(ExportStatus { busy: true, completed: 0, total: 0, message: "Validating portable archive…".into() });
    Ok(())
}
impl Job {
    fn alive(&self, generation: &AtomicU64) -> bool {
        current(&self.scope, generation) && !self.cancel.load(Ordering::Acquire)
    }
    fn check(&self, generation: &AtomicU64) -> Result<()> {
        if self.alive(generation) { Ok(()) } else { Err(error("Archive restore cancelled; original files are unchanged")) }
    }
    fn request(
        &self,
        action: wire::Action,
        events: &SyncSender<Event>,
        generation: &AtomicU64,
        wakeup: &photocraft_room_client::WakeupNotifier,
    ) -> Result<wire::Response> {
        self.check(generation)?;
        let committing = matches!(action, wire::Action::ImportCommit { .. });
        if committing {
            self.commit_started.store(true, Ordering::Release);
        }
        let (reply, receive) = mpsc::sync_channel(1);
        events.send(Event::Import { scope: self.scope.clone(), action: Box::new(action), reply, cancel: Arc::clone(&self.cancel) }).map_err(error)?;
        wakeup.wake();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            self.check(generation)?;
            match receive.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(message)) => {
                    return Err(error(if committing {
                        format!("Restore confirmation failed: {message}. Check the destination canvas before retrying with the same destination ID")
                    } else {
                        message
                    }));
                }
                Err(RecvTimeoutError::Disconnected) => return Err(error("Restore account changed or request ended; original archive is unchanged")),
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(RecvTimeoutError::Timeout) => return Err(error("Restore confirmation timed out; inspect the destination before retrying its same ID")),
            }
        }
    }
    fn progress(
        &self,
        events: &SyncSender<Event>,
        wakeup: &photocraft_room_client::WakeupNotifier,
        completed: u64,
        total: u64,
        message: String,
        busy: bool,
    ) -> Result<()> {
        events
            .send(Event::Progress {
                scope: self.scope.clone(),
                status: ExportStatus { busy, completed: u32::try_from(completed).map_err(error)?, total: u32::try_from(total).map_err(error)?, message },
            })
            .map_err(error)?;
        wakeup.wake();
        Ok(())
    }
}

fn uploaded(response: wire::Response, id: OpId, object: &wire::ImportObject, minimum: u64, total: u64) -> Result<u64> {
    match response {
        wire::Response::ImportProgress { id: returned, object: returned_object, received, total: returned_total }
            if returned == id && &returned_object == object && received >= minimum && received <= total && returned_total == total =>
        {
            Ok(received)
        }
        _ => Err(error("Service returned an invalid archive upload offset or object")),
    }
}
fn completed(info: &wire::CanvasSummary, expected: &WorldState) -> Result<()> {
    if info.canvas != expected.canvas
        || info.owner != expected.owner
        || info.revision < expected.revision
        || info.import_origin != expected.import_origin
        || info.initial_name != expected.replay_to(0).map_err(error)?.name
        || info.epoch == 0
    {
        return Err(error("Service restored a different canvas or archive origin"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn upload_file(
    job: &Job,
    path: &Path,
    object: wire::ImportObject,
    id: OpId,
    total: u64,
    offset: u64,
    events: &SyncSender<Event>,
    generation: &AtomicU64,
) -> Result<()> {
    upload_file_with_wakeup(job, path, object, id, total, offset, events, generation, &photocraft_room_client::WakeupNotifier::default())
}

#[allow(clippy::too_many_arguments)]
fn upload_file_with_wakeup(
    job: &Job,
    path: &Path,
    object: wire::ImportObject,
    id: OpId,
    total: u64,
    mut offset: u64,
    events: &SyncSender<Event>,
    generation: &AtomicU64,
    wakeup: &photocraft_room_client::WakeupNotifier,
) -> Result<()> {
    let mut file = world_media::archive_regular_file(path)?;
    if file.metadata().map_err(error)?.len() != total {
        return Err(error("Archive object changed before upload"));
    }
    let mut bytes = vec![0_u8; MAX_CHUNK_BYTES];
    while offset < total {
        job.check(generation)?;
        let length = usize::try_from((total - offset).min(MAX_CHUNK_BYTES as u64)).map_err(error)?;
        file.seek(SeekFrom::Start(offset)).map_err(error)?;
        let chunk = bytes.get_mut(..length).ok_or_else(|| error("Invalid upload chunk length"))?;
        file.read_exact(chunk).map_err(error)?;
        let response = job.request(wire::Action::ImportChunk { id, object: object.clone(), offset, bytes: chunk.to_vec() }, events, generation, wakeup)?;
        offset = uploaded(response, id, &object, offset.saturating_add(length as u64), total)?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn run(job: Job, events: &SyncSender<Event>, generation: &AtomicU64) -> Result<()> {
    run_with_wakeup(job, events, generation, &photocraft_room_client::WakeupNotifier::default())
}

pub(super) fn run_with_wakeup(job: Job, events: &SyncSender<Event>, generation: &AtomicU64, wakeup: &photocraft_room_client::WakeupNotifier) -> Result<()> {
    let result = run_inner(&job, events, generation, wakeup);
    if result.is_err()
        && job.scope.local_root.is_none()
        && current(&job.scope, generation)
        && !job.commit_started.load(Ordering::Acquire)
        && let WorldExport::Restore { canvas, .. } = &job.action
        && let Ok(id) = OpId::new(canvas.as_str())
    {
        // Best effort only. A switched account must never send cleanup using its
        // new credentials; server expiry also bounds abandoned staging.
        let (reply, receive) = mpsc::sync_channel(1);
        if events
            .send(Event::Import {
                scope: job.scope.clone(),
                action: Box::new(wire::Action::ImportCancel { id }),
                reply,
                cancel: Arc::new(AtomicBool::new(false)),
            })
            .is_ok()
        {
            wakeup.wake();
            let _ = receive.recv_timeout(Duration::from_secs(2));
        }
    }
    result
}

fn run_inner(job: &Job, events: &SyncSender<Event>, generation: &AtomicU64, wakeup: &photocraft_room_client::WakeupNotifier) -> Result<()> {
    job.check(generation)?;
    let mut prepared = job.files.as_ref().map(|files| files.prepare(&job.action)).transpose()?;
    let action = prepared.as_ref().map_or_else(|| job.action.clone(), |files| files.action());
    if action.clone().with_path(PathBuf::new()) != job.action.clone().with_path(PathBuf::new()) {
        return Err(error("File adapter changed the requested restore destination"));
    }
    let WorldExport::Restore { path, canvas } = action else { return Err(error("Expected archive restore")) };
    let upload = world_media::inspect_archive_for_upload(&path, &mut || job.alive(generation))?;
    let expected = upload.world.import_to(canvas, job.scope.account.profile).map_err(error)?;
    if job.scope.local_root.is_some() {
        return run_local_restore(job, LocalRestorePayload { path: &path, canvas, upload, expected, prepared }, events, generation, wakeup);
    }
    let id = OpId::new(canvas.as_str()).map_err(error)?;
    job.check(generation)?;
    let begin = job.request(
        wire::Action::ImportBegin {
            id,
            new_canvas: canvas,
            manifest_sha256: upload.manifest_hash,
            manifest_bytes: upload.manifest_bytes,
            total_bytes: upload.total_bytes,
        },
        events,
        generation,
        wakeup,
    )?;
    if let wire::Response::Canvas { info } = &begin {
        completed(info, &expected)?;
    } else {
        let offset = uploaded(begin, id, &wire::ImportObject::Manifest {}, 0, upload.manifest_bytes)?;
        upload_file_with_wakeup(job, &path.join("world.json"), wire::ImportObject::Manifest {}, id, upload.manifest_bytes, offset, events, generation, wakeup)?;
        let mut sent = upload.manifest_bytes;
        for frame in &upload.assets {
            upload_file_with_wakeup(
                job,
                &path.join(format!("{}.png", frame.hash.as_str())),
                wire::ImportObject::Asset { hash: frame.hash },
                id,
                frame.byte_len,
                0,
                events,
                generation,
                wakeup,
            )?;
            sent = sent.saturating_add(frame.byte_len);
            job.progress(events, wakeup, sent, upload.total_bytes, "Uploading verified archive objects…".into(), true)?;
        }
        // After this request is queued the UI disallows cancellation: a network
        // failure cannot prove whether the atomic service commit took place.
        match job.request(wire::Action::ImportCommit { id }, events, generation, wakeup)? {
            wire::Response::Canvas { info } => completed(&info, &expected)?,
            _ => return Err(error("Invalid final archive restore response; inspect the destination before retrying")),
        }
    }
    if let Some(files) = &mut prepared {
        files.finish()?;
    }
    job.progress(
        events,
        wakeup,
        upload.total_bytes,
        upload.total_bytes,
        format!("Restored private canvas {}; original archive is unchanged", canvas.as_str()),
        false,
    )
}

struct LocalRestorePayload<'a> {
    path: &'a Path,
    canvas: photocraft_scene::CanvasId,
    upload: world_media::ArchiveUpload,
    expected: WorldState,
    prepared: Option<Box<dyn super::PreparedWorldFiles>>,
}

fn run_local_restore(
    job: &Job,
    mut payload: LocalRestorePayload<'_>,
    events: &SyncSender<Event>,
    generation: &AtomicU64,
    wakeup: &photocraft_room_client::WakeupNotifier,
) -> Result<()> {
    let LocalRestorePayload { path, canvas, upload, expected, prepared } = &mut payload;
    let mut blobs = Vec::with_capacity(upload.assets.len());
    let mut blob_map = std::collections::BTreeMap::new();
    let inventory = upload.world.archive_asset_inventory().map_err(error)?;
    let mut read_total = upload.manifest_bytes;
    for frame in &upload.assets {
        job.check(generation)?;
        let role = inventory.get(&frame.hash).map(|(_, _, _, role)| *role).ok_or_else(|| error("Missing archive asset role"))?;
        let mut file = world_media::archive_regular_file(&path.join(format!("{}.png", frame.hash.as_str())))?;
        if file.metadata().map_err(error)?.len() != frame.byte_len {
            return Err(error("Archive object changed before local import"));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(frame.byte_len).map_err(error)?);
        file.read_to_end(&mut bytes).map_err(error)?;
        world_media::decode_asset_png(frame, &bytes, role)?;
        read_total = read_total.saturating_add(frame.byte_len);
        blob_map.insert(frame.hash, bytes.clone());
        blobs.push((frame.hash, bytes));
        job.progress(events, wakeup, read_total, upload.total_bytes, "Importing verified archive objects on PC…".into(), true)?;
    }
    let local_scope = photocraft_room_client::world_queue::WorldScope {
        endpoint: job.scope.account.endpoint.clone(),
        profile: job.scope.account.profile,
        device: job.scope.account.device,
    };
    let summary = wire::CanvasSummary {
        canvas: expected.canvas,
        owner: expected.owner,
        name: expected.name.clone(),
        import_origin: expected.import_origin.clone(),
        initial_name: expected.initial_name().to_owned(),
        revision: expected.revision,
        epoch: 1,
        updated_ms: 0,
    };
    let thumb = crate::world_thumbnails::encode_local_thumbnail_bytes(&local_scope, &summary, expected, &blob_map).ok();
    job.check(generation)?;
    job.commit_started.store(true, Ordering::Release);
    let (reply, receive) = mpsc::sync_channel(1);
    events
        .send(Event::LocalImport {
            scope: job.scope.clone(),
            world: Box::new(expected.clone()),
            view: None,
            blobs,
            thumb,
            reply,
            cancel: Arc::clone(&job.cancel),
        })
        .map_err(error)?;
    wakeup.wake();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        job.check(generation)?;
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(info)) => {
                completed(&info, expected)?;
                break;
            }
            Ok(Err(message)) => return Err(error(message)),
            Err(RecvTimeoutError::Disconnected) => return Err(error("Local restore ended before completion; original archive is unchanged")),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(RecvTimeoutError::Timeout) => return Err(error("Local archive restore timed out")),
        }
    }
    if let Some(files) = prepared.as_mut() {
        files.finish()?;
    }
    job.progress(
        events,
        wakeup,
        upload.total_bytes,
        upload.total_bytes,
        format!("Restored local canvas {}; original archive is unchanged", canvas.as_str()),
        false,
    )
}

#[cfg(test)]
mod tests;

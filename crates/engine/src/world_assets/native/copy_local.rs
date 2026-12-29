//! Non-destructive background `Copy to Local` pipeline reusing `world_assets`'s
//! verified media/patch download cache without blocking the UI thread.
use super::{
    Command, Download, Event, MAX_CACHE_BYTES, MAX_CACHE_FILES, Scope, Ticket, cache_path, current, emit_event, error, load_with_wakeup, read_with_role,
    same_frame, scope,
};
use crate::{Result, Session, world_media};
use photocraft_room_client::world_queue::{ViewerState, WorldScope};
use photocraft_scene::{
    CanvasId, OwnerId,
    shared::{
        WorldState,
        media::{AssetHash, MediaFrame},
        patch::PatchAssetRole,
    },
    world_protocol as wire,
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::SyncSender,
    },
};

pub(super) struct CopyJob {
    pub(super) scope: Scope,
    pub(super) world: Arc<WorldState>,
    pub(super) viewer: crate::worlds::Viewer,
    pub(super) signed_in_profile: OwnerId,
    pub(super) local_account: crate::worlds::Account,
    pub(super) new_canvas: CanvasId,
    pub(super) target_name: String,
    pub(super) cancel: Arc<AtomicBool>,
}

pub(super) struct PendingCopyJob {
    pub(super) job: CopyJob,
    pub(super) frames: Vec<MediaFrame>,
    pub(super) roles: BTreeMap<AssetHash, PatchAssetRole>,
    pub(super) next: usize,
}

pub(super) fn alive(job: &CopyJob, generation: &AtomicU64) -> bool {
    current(&job.scope, generation) && !job.cancel.load(Ordering::Acquire)
}

pub(super) fn start(session: &mut Session, source_canvas: CanvasId, local_canvas: CanvasId, target_name: String) -> Result<()> {
    if session.worlds.is_local() {
        return Err(error("Switch to Shared canvases to copy a shared canvas to Local"));
    }
    let scope = scope(session)?;
    if scope.canvas != source_canvas {
        return Err(error("Open the matching shared canvas before copying to Local"));
    }
    let local_account = session.worlds.local_account.clone().ok_or_else(|| error("Local canvas storage is unavailable"))?;
    let active = session.worlds.active.as_ref().ok_or_else(|| error("Open a shared canvas first"))?;
    let cancel = Arc::new(AtomicBool::new(false));
    let job = CopyJob {
        scope: scope.clone(),
        world: Arc::clone(&active.canonical),
        viewer: active.viewer.clone(),
        signed_in_profile: scope.account.profile,
        local_account,
        new_canvas: local_canvas,
        target_name,
        cancel: Arc::clone(&cancel),
    };
    session.worlds.assets.inner.send(Command::CopyToLocal(Box::new(job)))?;
    session.worlds.assets.inner.copy_cancel = Some(cancel);
    Ok(())
}

pub(super) fn prepare(job: CopyJob) -> Result<PendingCopyJob> {
    job.world.validate().map_err(error)?;
    job.world.validate_complete_import().map_err(error)?;
    if !job.world.has_full_history() {
        return Err(error("Wait for full canvas history to load before copying to Local"));
    }
    if job.world.canvas != job.scope.canvas {
        return Err(error("Copy source belongs to another canvas"));
    }
    let inventory = job.world.archive_asset_inventory().map_err(error)?;
    let mut frames = BTreeMap::<AssetHash, MediaFrame>::new();
    let mut roles = BTreeMap::<AssetHash, PatchAssetRole>::new();
    let mut total = 0u64;
    for (hash, (byte_len, width, height, role)) in inventory {
        let frame = world_media::patch_asset_frame(hash, byte_len, width, height);
        if let Some(old) = frames.get(&hash) {
            if !same_frame(old, &frame) || roles.get(&hash) != Some(&role) {
                return Err(error("Conflicting accepted media descriptors"));
            }
        } else {
            total = total.saturating_add(byte_len);
            if total > MAX_CACHE_BYTES || frames.len() >= MAX_CACHE_FILES {
                return Err(error("Canvas assets exceed bounded copy transfer capacity"));
            }
            frames.insert(hash, frame);
            roles.insert(hash, role);
        }
    }
    Ok(PendingCopyJob { job, frames: frames.into_values().collect(), roles, next: 0 })
}

pub(super) fn advance(
    root: &Path,
    pending: &mut PendingCopyJob,
    downloads: &mut BTreeMap<AssetHash, Download>,
    events: &SyncSender<Event>,
    generation: &AtomicU64,
    wakeup: &photocraft_room_client::WakeupNotifier,
) -> Result<bool> {
    let job = &pending.job;
    if !alive(job, generation) {
        emit_event(events, wakeup, Event::CopyCancelled { scope: job.scope.clone(), source_canvas: job.scope.canvas, target_name: job.target_name.clone() })?;
        return Ok(true);
    }
    while let Some(frame) = pending.frames.get(pending.next) {
        let role = pending.roles.get(&frame.hash).copied().unwrap_or(PatchAssetRole::Rgba8);
        if read_with_role(&cache_path(root, &job.scope, frame)?, frame, role)?.is_none() {
            load_with_wakeup(root, Ticket { scope: job.scope.clone(), frame: frame.clone(), role, offset: 0 }, false, downloads, events, wakeup)?;
            emit_event(
                events,
                wakeup,
                Event::CopyProgress {
                    scope: job.scope.clone(),
                    source_canvas: job.scope.canvas,
                    target_name: job.target_name.clone(),
                    completed: pending.next as u32,
                    total: pending.frames.len() as u32,
                    message: "Downloading verified canvas blobs…".into(),
                },
            )?;
            return Ok(false);
        }
        pending.next = pending.next.saturating_add(1);
    }
    emit_event(
        events,
        wakeup,
        Event::CopyProgress {
            scope: job.scope.clone(),
            source_canvas: job.scope.canvas,
            target_name: job.target_name.clone(),
            completed: pending.frames.len() as u32,
            total: pending.frames.len() as u32,
            message: "Preparing local canvas…".into(),
        },
    )?;

    let mut blobs = Vec::with_capacity(pending.frames.len());
    let mut blob_map = BTreeMap::new();
    for frame in &pending.frames {
        if !alive(job, generation) {
            emit_event(
                events,
                wakeup,
                Event::CopyCancelled { scope: job.scope.clone(), source_canvas: job.scope.canvas, target_name: job.target_name.clone() },
            )?;
            return Ok(true);
        }
        let role = pending.roles.get(&frame.hash).copied().unwrap_or(PatchAssetRole::Rgba8);
        let bytes = read_with_role(&cache_path(root, &job.scope, frame)?, frame, role)?.ok_or_else(|| error("Verified canvas blob is not cached"))?;
        blob_map.insert(frame.hash, bytes.clone());
        blobs.push((frame.hash, bytes));
    }

    let copied = crate::worlds::local_copy::transform_world_for_local_copy(
        &job.world,
        job.signed_in_profile,
        job.local_account.profile,
        job.local_account.device,
        job.new_canvas,
        &job.target_name,
    )?;
    let remapped_viewer = crate::worlds::local_copy::remap_viewer_for_local_copy(&job.viewer, job.new_canvas, job.local_account.profile, copied.revision);
    let view = ViewerState {
        camera: remapped_viewer.camera,
        bookmarks: remapped_viewer.bookmarks,
        review: remapped_viewer.review,
        bookmarks_updated_ms: 0,
        prefs_dirty: false,
        hidden_layers: remapped_viewer.hidden_layers,
        active_layer: remapped_viewer.active_layer,
    };

    let local_scope = WorldScope { endpoint: job.local_account.endpoint.clone(), profile: job.local_account.profile, device: job.local_account.device };
    let summary = wire::CanvasSummary {
        canvas: copied.canvas,
        owner: copied.owner,
        name: copied.name.clone(),
        import_origin: copied.import_origin.clone(),
        initial_name: copied.initial_name().to_owned(),
        revision: copied.revision,
        epoch: 1,
        updated_ms: 0,
    };
    let thumb = crate::world_thumbnails::encode_local_thumbnail_bytes(&local_scope, &summary, &copied, &blob_map).ok();

    if !alive(job, generation) {
        emit_event(events, wakeup, Event::CopyCancelled { scope: job.scope.clone(), source_canvas: job.scope.canvas, target_name: job.target_name.clone() })?;
        return Ok(true);
    }

    emit_event(
        events,
        wakeup,
        Event::CopyReady {
            scope: job.scope.clone(),
            source_canvas: job.scope.canvas,
            target_name: job.target_name.clone(),
            world: Box::new(copied),
            view,
            blobs,
            thumb,
        },
    )?;
    Ok(true)
}

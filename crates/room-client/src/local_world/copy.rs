//! Pure deterministic preparation for copying a Shared Canvas to a brand-new Local Canvas.
//!
//! Solo canvases authored exclusively by the signed-in user are remapped cleanly to the local PC
//! `(OwnerId, DeviceId)` so the user owns them locally and undo/redo continues working seamlessly.
//! Multi-author or previously-imported canvases preserve `ImportOrigin` attribution via `WorldState::import_to`.
use crate::{Error, Result, world_queue::ViewerState};
use photocraft_scene::{
    CanvasId, OwnerId,
    shared::{AcceptedOp, DeviceId, Edit, MAX_EVENT_PAGE, OpId, ReviewState, WorldOp, WorldState},
};

fn source_events_all_by_owner(source: &WorldState, owner: OwnerId) -> Result<bool> {
    let mut after = 0u64;
    while after < source.revision {
        let page = source.events_after(after, MAX_EVENT_PAGE).map_err(|e| Error::Invalid(e.to_string()))?;
        if page.is_empty() {
            return Err(Error::Invalid("Source canvas history is incomplete".into()));
        }
        for ev in page {
            if ev.op.author != owner {
                return Ok(false);
            }
            after = ev.revision;
        }
    }
    Ok(true)
}

fn remap_solo_action(action: &mut Edit, new_canvas: CanvasId, local_profile: OwnerId) {
    match action {
        Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
            stroke.canvas = new_canvas;
            stroke.owner = local_profile;
        }
        Edit::PlaceMedia { media } => {
            media.canvas = new_canvas;
            media.owner = local_profile;
        }
        Edit::AddPatch { patch } => {
            patch.canvas = new_canvas;
            patch.owner = local_profile;
        }
        Edit::PutTour { tour, .. } => {
            tour.canvas = new_canvas;
            for stop in &mut tour.stops {
                stop.camera.canvas = new_canvas;
            }
        }
        Edit::SetStrokeVisible { .. }
        | Edit::SetMediaVisible { .. }
        | Edit::SetPatchVisible { .. }
        | Edit::Rename { .. }
        | Edit::RemoveTour { .. }
        | Edit::UpdateLayer { .. }
        | Edit::ReorderLayers { .. } => {}
    }
}

fn build_solo_remapped(source: &WorldState, new_canvas: CanvasId, local_profile: OwnerId, local_device: DeviceId) -> Result<WorldState> {
    let mut target =
        WorldState::with_limits(new_canvas, local_profile, source.initial_name().to_owned(), source.limits()).map_err(|e| Error::Invalid(e.to_string()))?;
    let mut after = 0u64;
    let mut seq = 0u64;
    while after < source.revision {
        let page = source.events_after(after, MAX_EVENT_PAGE).map_err(|e| Error::Invalid(e.to_string()))?;
        if page.is_empty() {
            return Err(Error::Invalid("Source canvas history has a gap".into()));
        }
        for original in page {
            seq = seq.checked_add(1).ok_or_else(|| Error::Invalid("Local copy sequence overflow".into()))?;
            let mut event = original.clone();
            event.op.canvas = new_canvas;
            event.op.author = local_profile;
            event.op.device = local_device;
            event.op.sequence = seq;
            event.op.authority_epoch = 1;
            remap_solo_action(&mut event.op.action, new_canvas, local_profile);
            target.apply(&event).map_err(|e| Error::Invalid(e.to_string()))?;
            after = original.revision;
        }
    }
    Ok(target)
}

fn remap_viewer_for_local(view: &ViewerState, new_canvas: CanvasId, local_profile: OwnerId, revision: u64) -> Result<ViewerState> {
    let mut camera = view.camera.clone();
    camera.canvas = new_canvas;
    let mut bookmarks = view.bookmarks.clone();
    for bm in &mut bookmarks {
        bm.camera.canvas = new_canvas;
    }
    let review = ReviewState::first_visit(new_canvas, local_profile, revision).ok();
    let remapped = ViewerState {
        camera,
        bookmarks,
        review,
        bookmarks_updated_ms: view.bookmarks_updated_ms,
        prefs_dirty: false,
        hidden_layers: view.hidden_layers,
        active_layer: view.active_layer,
    };
    remapped.validate(new_canvas, local_profile, revision)?;
    Ok(remapped)
}

/// Prepare a complete `WorldState` (and optional `ViewerState`) for atomic `LocalCommand::ImportCanvas`.
pub fn prepare_copy_world(
    source: &WorldState,
    new_canvas: CanvasId,
    local_profile: OwnerId,
    local_device: DeviceId,
    solo_source_owner: Option<OwnerId>,
    name_override: Option<String>,
    view: Option<&ViewerState>,
) -> Result<(WorldState, Option<ViewerState>)> {
    source.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    source.validate_complete_import().map_err(|e| Error::Invalid(e.to_string()))?;
    if !source.has_full_history() {
        return Err(Error::Invalid("Copying a canvas to Local requires full canvas history".into()));
    }
    if source.canvas == new_canvas {
        return Err(Error::Invalid("Local copy requires a fresh canvas identity".into()));
    }
    if let Some(name) = &name_override {
        photocraft_scene::validate_name(name).map_err(|e| Error::Invalid(e.to_string()))?;
    }

    let is_solo = match solo_source_owner {
        Some(owner) if source.owner == owner && source.import_origin.is_none() => source_events_all_by_owner(source, owner)?,
        _ => false,
    };

    let mut target = if is_solo {
        build_solo_remapped(source, new_canvas, local_profile, local_device)?
    } else {
        source.import_to(new_canvas, local_profile).map_err(|e| Error::Invalid(e.to_string()))?
    };

    if let Some(name) = name_override
        && name != target.name
    {
        let op_id = OpId::new(&crate::store::random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?;
        let sequence = target.next_sequence(local_device).map_err(|e| Error::Invalid(e.to_string()))?;
        let revision = target.revision.checked_add(1).ok_or_else(|| Error::Invalid("Canvas revision overflow".into()))?;
        let rename = AcceptedOp {
            revision,
            op: WorldOp {
                id: op_id,
                canvas: new_canvas,
                author: local_profile,
                device: local_device,
                sequence,
                authority_epoch: 1,
                action: Edit::Rename { name, expected_revision: target.metadata_revision },
            },
        };
        target.apply(&rename).map_err(|e| Error::Invalid(e.to_string()))?;
    }

    target.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    let remapped_view = view.map(|v| remap_viewer_for_local(v, new_canvas, local_profile, target.revision)).transpose()?;
    Ok((target, remapped_view))
}

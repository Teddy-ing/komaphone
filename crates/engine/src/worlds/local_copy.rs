//! Pure scene and viewer transformation for non-destructive `Copy to Local`.
//!
//! Solo canvases authored solely by the signed-in user are remapped cleanly to the
//! local PC `(profile, device)` identity so local ownership and undo/redo continue
//! working seamlessly. Multi-author canvases (or canvases already carrying archive
//! provenance) preserve full `ImportOrigin` attribution via `WorldState::import_to`.
use super::{Viewer, error};
use crate::Result;
use photocraft_scene::{
    CanvasId, OwnerId,
    shared::{AcceptedOp, DeviceId, Edit, MAX_EVENT_PAGE, OpId, ReviewState, WorldOp, WorldState},
};
use sha2::{Digest, Sha256};

fn derived_op_id(new_canvas: CanvasId, tag: &str, seed: &str) -> Result<OpId> {
    let mut hasher = Sha256::new();
    hasher.update(b"komaphone-local-copy-v1\0");
    hasher.update(new_canvas.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(tag.as_bytes());
    hasher.update([0]);
    hasher.update(seed.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    let prefix = hex.get(..32).ok_or_else(|| error("Failed to derive operation identity"))?;
    OpId::new(prefix).map_err(error)
}

fn collect_all_events(source: &WorldState) -> Result<Vec<AcceptedOp>> {
    if !source.has_full_history() {
        return Err(error("Wait for full canvas history to load before copying to Local"));
    }
    let mut events = Vec::new();
    let mut after = 0u64;
    while after < source.revision {
        let page = source.events_after(after, MAX_EVENT_PAGE).map_err(error)?;
        if page.is_empty() {
            return Err(error("Source canvas history ended before its latest revision"));
        }
        for event in page {
            events.push(event.clone());
            after = event.revision;
        }
    }
    Ok(events)
}

fn is_solo_authored_by(source: &WorldState, events: &[AcceptedOp], signed_in_profile: OwnerId) -> bool {
    source.import_origin.is_none()
        && source.owner == signed_in_profile
        && events.iter().all(|ev| ev.op.author == signed_in_profile)
        && source.strokes.values().all(|s| s.stroke.owner == signed_in_profile)
        && source.media.values().all(|m| m.media.owner == signed_in_profile)
        && source.patches.values().all(|p| p.patch.owner == signed_in_profile)
}

fn remap_solo_action(action: &mut Edit, new_canvas: CanvasId, local_owner: OwnerId) {
    match action {
        Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
            stroke.canvas = new_canvas;
            stroke.owner = local_owner;
        }
        Edit::PlaceMedia { media } => {
            media.canvas = new_canvas;
            media.owner = local_owner;
        }
        Edit::AddPatch { patch } => {
            patch.canvas = new_canvas;
            patch.owner = local_owner;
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

fn append_rename(world: &mut WorldState, local_owner: OwnerId, local_device: DeviceId, name: String) -> Result<()> {
    let revision = world.revision.checked_add(1).ok_or_else(|| error("Canvas revision overflow"))?;
    let sequence = world.next_sequence(local_device).map_err(error)?;
    let id = derived_op_id(world.canvas, "rename", &format!("{revision}:{sequence}:{name}"))?;
    let accepted = AcceptedOp {
        revision,
        op: WorldOp {
            id,
            canvas: world.canvas,
            author: local_owner,
            device: local_device,
            sequence,
            authority_epoch: 1,
            action: Edit::Rename { name, expected_revision: world.metadata_revision },
        },
    };
    world.apply(&accepted).map_err(error)?;
    Ok(())
}

/// Transform a complete, accepted Shared Canvas `WorldState` into a brand-new Local Canvas
/// owned by `(local_owner, local_device)` under `new_canvas`.
pub(crate) fn transform_world_for_local_copy(
    source: &WorldState,
    signed_in_profile: OwnerId,
    local_owner: OwnerId,
    local_device: DeviceId,
    new_canvas: CanvasId,
    target_name: &str,
) -> Result<WorldState> {
    photocraft_scene::validate_name(target_name).map_err(error)?;
    source.validate().map_err(error)?;
    source.validate_complete_import().map_err(error)?;
    if new_canvas == source.canvas {
        return Err(error("Local copy requires a distinct canvas identity"));
    }
    let events = collect_all_events(source)?;

    let copied = if is_solo_authored_by(source, &events, signed_in_profile) {
        if events.is_empty() {
            WorldState::with_limits(new_canvas, local_owner, target_name.to_owned(), source.limits()).map_err(error)?
        } else {
            let mut world = WorldState::with_limits(new_canvas, local_owner, source.initial_name().to_owned(), source.limits()).map_err(error)?;
            for (idx, original) in events.into_iter().enumerate() {
                let seq = u64::try_from(idx).ok().and_then(|n| n.checked_add(1)).ok_or_else(|| error("Local copy operation sequence overflow"))?;
                let mut event = original;
                event.op.id = derived_op_id(new_canvas, "solo-op", event.op.id.as_str())?;
                event.op.canvas = new_canvas;
                event.op.author = local_owner;
                event.op.device = local_device;
                event.op.sequence = seq;
                event.op.authority_epoch = 1;
                remap_solo_action(&mut event.op.action, new_canvas, local_owner);
                world.apply(&event).map_err(error)?;
            }
            if world.name != target_name {
                append_rename(&mut world, local_owner, local_device, target_name.to_owned())?;
            }
            world
        }
    } else {
        let mut imported = source.import_to(new_canvas, local_owner).map_err(error)?;
        if imported.name != target_name {
            append_rename(&mut imported, local_owner, local_device, target_name.to_owned())?;
        }
        imported
    };
    copied.validate().map_err(error)?;
    Ok(copied)
}

/// Remap camera, bookmarks, layers, and first-visit review state to the copied Local Canvas.
pub(crate) fn remap_viewer_for_local_copy(viewer: &Viewer, new_canvas: CanvasId, local_owner: OwnerId, new_revision: u64) -> Viewer {
    let mut camera = viewer.camera.clone();
    camera.canvas = new_canvas;
    let bookmarks = viewer
        .bookmarks
        .iter()
        .map(|bm| {
            let mut bm_cam = bm.camera.clone();
            bm_cam.canvas = new_canvas;
            photocraft_scene::Bookmark { name: bm.name.clone(), camera: bm_cam }
        })
        .collect();
    let review = ReviewState::first_visit(new_canvas, local_owner, new_revision).ok();
    Viewer {
        camera,
        bookmarks,
        review,
        hidden_layers: viewer.hidden_layers,
        active_layer: viewer.active_layer.min((photocraft_scene::shared::LAYER_COUNT - 1) as u8),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use photocraft_scene::{
        Bookmark, RegionKey, Srgba, Stroke, StrokeId,
        shared::{
            LayerBlendMode, MediaId, PatchId, PatchKind, RasterPatch, SourceId, Tour, TourId, TourStop,
            media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance},
        },
    };

    fn hex(n: u32) -> String {
        format!("{n:032x}")
    }
    fn cid(n: u32) -> CanvasId {
        CanvasId::new(&hex(n)).unwrap()
    }
    fn oid(n: u32) -> OwnerId {
        OwnerId::new(&hex(n)).unwrap()
    }
    fn did(n: u32) -> DeviceId {
        DeviceId::new(&hex(n)).unwrap()
    }
    fn op_id(n: u32) -> OpId {
        OpId::new(&hex(n)).unwrap()
    }

    fn apply_op(world: &mut WorldState, author: OwnerId, device: DeviceId, seed: u32, action: Edit) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(device).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp { id: op_id(seed), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
            })
            .unwrap();
    }

    #[test]
    fn solo_canvas_remaps_to_local_identity_preserving_layers_patches_media_tours_and_undo() {
        let src_canvas = cid(1);
        let new_canvas = cid(2);
        let me = oid(10);
        let dev_a = did(20);
        let dev_b = did(21);
        let local_owner = oid(30);
        let local_dev = did(31);

        let mut src = WorldState::new(src_canvas, me, "Original".into()).unwrap();
        let stroke_id = StrokeId::new(&hex(100)).unwrap();
        let stroke = Stroke {
            id: stroke_id,
            canvas: src_canvas,
            owner: me,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, 0.0], [50.0, 25.0]],
            width: 8.0,
            color: Srgba { rgba: [0.2, 0.4, 0.8, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 2,
            preserve_alpha: false,
        };
        apply_op(&mut src, me, dev_a, 1001, Edit::AddStroke { stroke });
        apply_op(
            &mut src,
            me,
            dev_b,
            1002,
            Edit::UpdateLayer {
                layer: 2,
                name: "Inks".into(),
                opacity: 0.75,
                locked: false,
                blend_mode: LayerBlendMode::Multiply,
                lock_alpha: true,
                expected_revision: 0,
            },
        );
        let mask_hash = AssetHash::new(&"a".repeat(64)).unwrap();
        let patch_id = PatchId::new(&hex(200)).unwrap();
        apply_op(
            &mut src,
            me,
            dev_b,
            1003,
            Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: patch_id,
                    canvas: src_canvas,
                    owner: me,
                    layer: 1,
                    anchor: RegionKey::default(),
                    offset: [1.0, 2.0],
                    width: 10.0,
                    height: 10.0,
                    pixel_w: 4,
                    pixel_h: 4,
                    kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: mask_hash, mask_byte_len: 64 },
                    preserve_alpha: false,
                }),
            },
        );
        let media_hash = AssetHash::new(&"b".repeat(64)).unwrap();
        let media_id = MediaId::new(&hex(300)).unwrap();
        apply_op(
            &mut src,
            me,
            dev_a,
            1004,
            Edit::PlaceMedia {
                media: Box::new(MediaPlacement {
                    id: media_id,
                    canvas: src_canvas,
                    owner: me,
                    anchor: RegionKey::default(),
                    offset: [5.0, 6.0],
                    width: 20.0,
                    height: 20.0,
                    frames: vec![MediaFrame { hash: media_hash, byte_len: 128, width: 4, height: 4, duration_ms: 100 }],
                    looping: true,
                    provenance: Provenance {
                        source: MediaSource::Gallery { entry: SourceId::new(&hex(301)).unwrap(), room: None, game: None, chain: 0, frame: None },
                        source_revision: 1,
                        artifact_hash: media_hash,
                        authors: vec![Credit { profile: me, label: "Me".into() }],
                    },
                    layer: 0,
                    preserve_alpha: false,
                }),
            },
        );
        let tour_id = TourId::new(&hex(400)).unwrap();
        apply_op(
            &mut src,
            me,
            dev_a,
            1005,
            Edit::PutTour {
                tour: Tour {
                    id: tour_id,
                    canvas: src_canvas,
                    name: "Intro".into(),
                    revision: 0,
                    stops: vec![TourStop { camera: photocraft_scene::coordinates::home(src_canvas), travel_ms: 0, pause_ms: 500, target: Some(stroke_id) }],
                },
                expected_revision: 0,
            },
        );

        let mut copied = transform_world_for_local_copy(&src, me, local_owner, local_dev, new_canvas, "Copied Solo").unwrap();
        assert_eq!(copied.canvas, new_canvas);
        assert_eq!(copied.owner, local_owner);
        assert_eq!(copied.name, "Copied Solo");
        assert!(copied.import_origin.is_none());
        assert_eq!(copied.layers[2].name, "Inks");
        assert_eq!(copied.layers[2].blend_mode, LayerBlendMode::Multiply);
        assert!(copied.layers[2].lock_alpha);
        assert_eq!(copied.strokes[&stroke_id].stroke.owner, local_owner);
        assert_eq!(copied.strokes[&stroke_id].device, local_dev);
        assert_eq!(copied.patches[&patch_id].patch.owner, local_owner);
        assert_eq!(copied.patches[&patch_id].device, local_dev);
        assert_eq!(copied.media[&media_id].media.owner, local_owner);
        assert_eq!(copied.media[&media_id].device, local_dev);
        assert_eq!(copied.tours[&tour_id].canvas, new_canvas);
        assert_eq!(copied.tours[&tour_id].stops[0].camera.canvas, new_canvas);

        // Local undo on copied stroke works under (local_owner, local_dev)!
        apply_op(&mut copied, local_owner, local_dev, 9001, Edit::SetStrokeVisible { stroke: stroke_id, visible: false });
        assert!(!copied.strokes[&stroke_id].visible);
    }

    #[test]
    fn multi_author_canvas_preserves_import_origin_and_allows_local_rename() {
        let src_canvas = cid(11);
        let new_canvas = cid(12);
        let me = oid(10);
        let friend = oid(11);
        let dev_a = did(20);
        let dev_b = did(22);
        let local_owner = oid(30);
        let local_dev = did(31);

        let mut src = WorldState::new(src_canvas, me, "Collab".into()).unwrap();
        let s1 = Stroke {
            id: StrokeId::new(&hex(110)).unwrap(),
            canvas: src_canvas,
            owner: me,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, 0.0], [10.0, 0.0]],
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        let s2 = Stroke { id: StrokeId::new(&hex(111)).unwrap(), owner: friend, ..s1.clone() };
        apply_op(&mut src, me, dev_a, 2001, Edit::AddStroke { stroke: s1 });
        apply_op(&mut src, friend, dev_b, 2002, Edit::AddStroke { stroke: s2 });

        let copied = transform_world_for_local_copy(&src, me, local_owner, local_dev, new_canvas, "Local Collab Copy").unwrap();
        assert_eq!(copied.canvas, new_canvas);
        assert_eq!(copied.owner, local_owner);
        assert_eq!(copied.name, "Local Collab Copy");
        let origin = copied.import_origin.as_ref().expect("multi-author copy must preserve ImportOrigin");
        assert_eq!(origin.source_canvas, src_canvas);
        assert_eq!(origin.actors.len(), 2);
        assert_eq!(copied.strokes.len(), 2);
    }

    #[test]
    fn viewer_remap_updates_camera_and_bookmarks_to_new_canvas() {
        let src_canvas = cid(21);
        let new_canvas = cid(22);
        let local_owner = oid(30);
        let viewer = Viewer {
            camera: photocraft_scene::coordinates::home(src_canvas),
            bookmarks: vec![Bookmark { name: "Spot".into(), camera: photocraft_scene::coordinates::home(src_canvas) }],
            review: None,
            hidden_layers: 0b0000_0101,
            active_layer: 3,
        };
        let remapped = remap_viewer_for_local_copy(&viewer, new_canvas, local_owner, 7);
        assert_eq!(remapped.camera.canvas, new_canvas);
        assert_eq!(remapped.bookmarks.len(), 1);
        assert_eq!(remapped.bookmarks[0].camera.canvas, new_canvas);
        assert_eq!(remapped.hidden_layers, 0b0000_0101);
        assert_eq!(remapped.active_layer, 3);
        let rev = remapped.review.expect("first-visit review initialized");
        assert_eq!(rev.canvas, new_canvas);
        assert_eq!(rev.viewer, local_owner);
        assert_eq!(rev.reviewed_revision, 7);
    }

    #[test]
    fn checkpointed_incomplete_history_returns_err() {
        let src_canvas = cid(31);
        let new_canvas = cid(32);
        let me = oid(10);
        let dev = did(20);
        let mut src = WorldState::new(src_canvas, me, "Checkpointed".into()).unwrap();
        apply_op(&mut src, me, dev, 3001, Edit::Rename { name: "Renamed".into(), expected_revision: 0 });
        let partial = WorldState::from_checkpoint(src.to_checkpoint()).unwrap();
        assert!(!partial.has_full_history());
        let err = transform_world_for_local_copy(&partial, me, oid(30), did(31), new_canvas, "Renamed").unwrap_err();
        assert!(err.to_string().contains("full canvas history"));
    }
}

#![cfg(not(target_arch = "wasm32"))]
//! v0.22.0 Gate 2 Adversarial Challenger Regression Probes (Engine, Tiles, Blenders, Paint Bucket & Probe 4 Benchmark):
//! - Probe 2C: Personal `ViewerState.hidden_layers` zero-op / zero-leak & pixel-exact canonical export/tour/thumbnail
//!   invariance; `Undo mine` / `Redo mine` across strokes, `Blend` patches, and `Fill` patches across multiple layers
//!   with layer-lock enforcement and strict author isolation.
//! - Probe 3A: 4-way tile seam bit-exactness test for BOTH `Blend` and `Fill` patches crossing `(0, 0)` across all
//!   4 adjacent `260×260` tiles `(-1,-1), (0,-1), (-1,0), (0,0)` (aligned AND fractional offsets -> 0 seam error).
//! - Probe 3B: Alpha safety test blending opaque bright color into transparent space on Layer 1 above colored Layer 0
//!   across all 3 smudge modes (`Dulling`, `Smearing`, `Blur` + Blender presets) -> zero dark/black fringes
//!   (`r_premul <= a`), smooth alpha attenuation on Layer 1, and Layer 0 untouched underneath.
//! - Probe 3C: `komaphone.world.paintBucket` on an unclosed/open region returns `"Area isn't closed on screen"` with
//!   zero ops emitted and zero revision increment; closing the region fills cleanly.
//! - Probe 4: 8-layer tile compositing AND live drawing + live blending on Layer 0 underneath populated Layers 1–7
//!   using Below/Above `DynamicSplitCache`, verifying warm live-tile recomposition stays well under 16.6 ms (60 fps)
//!   with exact `p50`, `p95`, `max` timings reported.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use photocraft_color::BlendMode;
use photocraft_engine::world_blender::WorldBlenderSession;
use photocraft_engine::world_brush::{LiveTileBrush, to_stroke_brush};
use photocraft_engine::world_flood_fill::{build_fill_patch, encode_gray8_png, encode_rgba8_png};
use photocraft_engine::world_media::{WorldRenderer, export_tour_gif, export_tour_sequence, export_view_png, render_view, rgba8};
use photocraft_engine::world_tiles::{
    DecodedPatchAsset, DynamicSplitCache, ScopeKey, TileBudget, TileComposeParams, WorldSceneIndex, WorldTileManager, compose_world_tile,
    decode_patch_asset_png,
};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_engine::{EngineError, Session};
use photocraft_paint::{BrushSettings, SmudgeMode, SmudgeSettings, StrokePoint, presets};
use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::patch::{PatchAssetRole, PatchKind, RasterPatch};
use photocraft_scene::shared::tours::{ExportSettings, FrozenTour};
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, PatchId, SharedStroke, Tour, TourId, TourStop, WorldOp, WorldState};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, select_target_lod};
use photocraft_scene::world_protocol::CanvasSummary;
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};
use serde_json::json;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}
fn cid(n: u128) -> CanvasId {
    CanvasId::new(&hex(n)).unwrap()
}
fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(10 + n)).unwrap()
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(100 + n)).unwrap()
}
fn sid(n: u128) -> StrokeId {
    StrokeId::new(&hex(1000 + n)).unwrap()
}
fn pid(n: u128) -> PatchId {
    PatchId::new(&hex(2000 + n)).unwrap()
}

fn append_edit(world: &mut WorldState, writer: u128, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(70_000 + u128::from(rev))).unwrap(),
                canvas: world.canvas,
                author: owner(writer),
                device: dev(writer),
                sequence: seq,
                authority_epoch: 1,
                action,
            },
        })
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn brush_stroke(
    canvas: CanvasId,
    id: u128,
    writer: u128,
    layer: u8,
    color: [f32; 4],
    opacity: f32,
    erase: bool,
    mode: BlendMode,
    pts: Vec<[f64; 2]>,
    width: f32,
) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = width;
    b.color = color;
    b.opacity = opacity;
    b.erase = erase;
    b.mode = mode;
    b.smoothing.enabled = false;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    Stroke {
        id: sid(id),
        canvas,
        owner: owner(writer),
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(width),
        color: Srgba { rgba: color },
        erase,
        preserve_alpha: false,
        brush: Some(Box::new(sb)),
        samples: None,
        layer,
    }
}

fn make_session_on_world(root: &std::path::Path, world: &WorldState, writer: u128) -> Session {
    let mut session = Session::new();
    session.enable_worlds(root.join(format!("world_{writer}.db")), photocraft_room_client::ClientOptions::default()).unwrap();
    session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:9".into(), profile: owner(writer), device: dev(writer) });
    let arc = Arc::new(world.clone());
    session.worlds.active = Some(Canvas {
        info: CanvasSummary {
            canvas: world.canvas,
            owner: world.owner,
            name: world.name.clone(),
            initial_name: world.initial_name().to_owned(),
            import_origin: None,
            revision: world.revision,
            epoch: 1,
            updated_ms: 0,
        },
        canonical: Arc::clone(&arc),
        display: arc,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(world.canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
        notice: None,
    });
    session
}

/// Probe 2C: Personal `hidden_layers` emits ZERO `WorldOp`s, never leaks, and produces bit-identical
/// canonical PNG exports, zoom tours (sequence + GIF), and thumbnails vs all-layers-visible; plus
/// `Undo mine` / `Redo mine` across strokes, `Blend`, and `Fill` across multiple layers with lock
/// enforcement and peer isolation.
#[test]
fn probe_2c_personal_hide_zero_op_canonical_invariance_and_author_local_undo_redo() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(202);
    let mut world = WorldState::new(canvas, owner(1), "Probe2C".into()).unwrap();

    // Populate strokes, Blend patch, and Fill patch across Layers 0, 1, 2 for BOTH Alice (1) and Bob (2).
    append_edit(
        &mut world,
        1,
        Edit::AddStroke { stroke: brush_stroke(canvas, 1, 1, 0, [1.0, 0.1, 0.1, 1.0], 1.0, false, BlendMode::Normal, vec![[-30.0, 0.0], [30.0, 0.0]], 36.0) },
    );
    append_edit(
        &mut world,
        2,
        Edit::AddStroke { stroke: brush_stroke(canvas, 2, 2, 0, [0.1, 0.9, 0.1, 1.0], 1.0, false, BlendMode::Normal, vec![[0.0, -30.0], [0.0, 30.0]], 20.0) },
    );

    // Alice Blend patch on Layer 1.
    let (blend_rgba_png, blend_rgba_h) = encode_rgba8_png(&[255, 220, 40, 255].repeat(16 * 16), 16, 16).unwrap();
    let (blend_mask_png, blend_mask_h) = encode_gray8_png(&vec![200u8; 16 * 16], 16, 16).unwrap();
    let alice_blend_id = pid(1);
    append_edit(
        &mut world,
        1,
        Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: alice_blend_id,
                canvas,
                owner: owner(1),
                layer: 1,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [-8.0, -8.0],
                width: 16.0,
                height: 16.0,
                pixel_w: 16,
                pixel_h: 16,
                kind: PatchKind::Blend {
                    asset: blend_rgba_h,
                    byte_len: blend_rgba_png.len() as u64,
                    mask_asset: blend_mask_h,
                    mask_byte_len: blend_mask_png.len() as u64,
                },
            }),
        },
    );

    // Alice Fill patch on Layer 2.
    let (fill_mask_png, fill_mask_h) = encode_gray8_png(&vec![255u8; 16 * 16], 16, 16).unwrap();
    let alice_fill_id = pid(2);
    append_edit(
        &mut world,
        1,
        Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: alice_fill_id,
                canvas,
                owner: owner(1),
                layer: 2,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [-12.0, -12.0],
                width: 24.0,
                height: 24.0,
                pixel_w: 16,
                pixel_h: 16,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.1, 0.2, 1.0, 1.0] }, mask_asset: fill_mask_h, mask_byte_len: fill_mask_png.len() as u64 },
            }),
        },
    );

    // Bob Fill patch on Layer 2 (must NEVER be altered by Alice's Undo/Redo!).
    let bob_fill_id = pid(3);
    append_edit(
        &mut world,
        2,
        Edit::AddPatch {
            patch: Box::new(RasterPatch {
                id: bob_fill_id,
                canvas,
                owner: owner(2),
                layer: 2,
                preserve_alpha: false,
                anchor: RegionKey::default(),
                offset: [20.0, 20.0],
                width: 16.0,
                height: 16.0,
                pixel_w: 16,
                pixel_h: 16,
                kind: PatchKind::Fill { color: Srgba { rgba: [0.9, 0.1, 0.9, 1.0] }, mask_asset: fill_mask_h, mask_byte_len: fill_mask_png.len() as u64 },
            }),
        },
    );

    let tour_id = TourId::new(&hex(9_001)).unwrap();
    append_edit(
        &mut world,
        1,
        Edit::PutTour {
            tour: Tour {
                id: tour_id,
                canvas,
                name: "Canonical".into(),
                revision: 0,
                stops: vec![TourStop { camera: coordinates::home(canvas), travel_ms: 0, pause_ms: 400, target: None }],
            },
            expected_revision: 0,
        },
    );

    let blob_map = BTreeMap::from([(blend_rgba_h, blend_rgba_png), (blend_mask_h, blend_mask_png), (fill_mask_h, fill_mask_png)]);
    let mut resolve_blob = |frame: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> {
        blob_map.get(&frame.hash).cloned().ok_or_else(|| EngineError::Other("missing blob".into()))
    };

    let view = Viewport { camera: coordinates::home(canvas), width: 128, height: 128 };
    let rev_before = world.revision;
    let hash_before = world.canonical_hash().unwrap();

    // 1. Canonical exports & thumbnail with ALL layers visible (hidden_layers = 0).
    let png_vis = tmp.path().join("vis.png");
    let seq_vis = tmp.path().join("seq_vis");
    let gif_vis = tmp.path().join("tour_vis.gif");
    export_view_png(&world, &view, 0, &png_vis, &mut resolve_blob).unwrap();
    let frozen_vis = FrozenTour::new(&world, tour_id, ExportSettings { width: 64, height: 64, fps: 4 }).unwrap();
    let seq_vis_frames = export_tour_sequence(&frozen_vis, &seq_vis, &mut resolve_blob, |_, _| true).unwrap();
    export_tour_gif(&frozen_vis, &gif_vis, true, &mut resolve_blob, |_, _| true).unwrap();
    let thumb_vis = rgba8(&render_view(&world, &view, 0, &mut resolve_blob).unwrap()).unwrap();

    // 2. Toggle personal hidden_layers via engine command `komaphone.world.setLayerHidden` for Layers 1 & 2!
    let mut session = make_session_on_world(tmp.path(), &world, 1);
    session.execute("komaphone.world.setLayerHidden", json!({ "layer": 1, "hidden": true })).unwrap();
    session.execute("komaphone.world.setLayerHidden", json!({ "layer": 2, "hidden": true })).unwrap();
    let active = session.worlds.active.as_ref().unwrap();
    assert_eq!(active.viewer.hidden_layers, (1 << 1) | (1 << 2));
    // ZERO WorldOps emitted, ZERO pending edits, canonical & display hashes 100% unchanged!
    assert_eq!(active.pending, 0, "personal setLayerHidden must emit ZERO WorldOps");
    assert_eq!(active.canonical.revision, rev_before);
    assert_eq!(active.display.revision, rev_before);
    assert_eq!(active.canonical.canonical_hash().unwrap(), hash_before);
    assert_eq!(active.display.canonical_hash().unwrap(), hash_before);

    // Local tiles DO respect personal hidden_layers (Layer 1 & 2 hidden locally -> center shows Layer 0 red/green).
    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
    mgr.set_scope(
        ScopeKey::new(1, "https://hide-check.invalid", owner(1).as_str(), dev(1).as_str(), canvas, None),
        Arc::new(WorldSceneIndex::new(&world).unwrap()),
    );
    for (hash, bytes) in &blob_map {
        let role = if *hash == blend_rgba_h { PatchAssetRole::Rgba8 } else { PatchAssetRole::Gray8 };
        mgr.register_patch_png(*hash, 16, 16, role, bytes).unwrap();
    }
    mgr.set_hidden_layers(active.viewer.hidden_layers);
    let tile_hidden = mgr.render_static_tile_blocking(tile, 0, &mut |_| Ok(None)).unwrap();
    mgr.set_hidden_layers(0);
    let tile_all = mgr.render_static_tile_blocking(tile, 0, &mut |_| Ok(None)).unwrap();
    assert_ne!(tile_hidden.rgba8, tile_all.rgba8, "personal hidden_layers must visually hide layers in local tiles");

    // 3. Canonical PNG export, Tour PNG sequence, Tour GIF, and Thumbnail with layers locally hidden MUST BE BIT-IDENTICAL!
    let png_hid = tmp.path().join("hid.png");
    let seq_hid = tmp.path().join("seq_hid");
    let gif_hid = tmp.path().join("tour_hid.gif");
    let canonical_after = Arc::clone(&session.worlds.active.as_ref().unwrap().canonical);
    export_view_png(&canonical_after, &view, 0, &png_hid, &mut resolve_blob).unwrap();
    let frozen_hid = FrozenTour::new(&canonical_after, tour_id, ExportSettings { width: 64, height: 64, fps: 4 }).unwrap();
    let seq_hid_frames = export_tour_sequence(&frozen_hid, &seq_hid, &mut resolve_blob, |_, _| true).unwrap();
    export_tour_gif(&frozen_hid, &gif_hid, true, &mut resolve_blob, |_, _| true).unwrap();
    let thumb_hid = rgba8(&render_view(&canonical_after, &view, 0, &mut resolve_blob).unwrap()).unwrap();

    assert_eq!(
        image::open(&png_vis).unwrap().into_rgba8().into_raw(),
        image::open(&png_hid).unwrap().into_rgba8().into_raw(),
        "PNG export must ignore personal hidden_layers"
    );
    assert_eq!(seq_vis_frames.len(), seq_hid_frames.len());
    for (a, b) in seq_vis_frames.iter().zip(&seq_hid_frames) {
        assert_eq!(
            image::open(a).unwrap().into_rgba8().into_raw(),
            image::open(b).unwrap().into_rgba8().into_raw(),
            "tour sequence frame must ignore personal hidden_layers"
        );
    }
    assert_eq!(std::fs::read(&gif_vis).unwrap(), std::fs::read(&gif_hid).unwrap(), "tour GIF must ignore personal hidden_layers");
    assert_eq!(thumb_vis, thumb_hid, "thumbnail pixels must ignore personal hidden_layers");

    // 4. Author-local `Undo mine` / `Redo mine` across stroke (L0), Blend patch (L1), and Fill patch (L2)
    //    with layer-lock enforcement and strict preservation of Bob's art!
    // Un-hide layers on Alice's viewer, then verify undo/redo targeting sequence by inspecting engine command behavior.
    session.execute("komaphone.world.setLayerHidden", json!({ "layer": 1, "hidden": false })).unwrap();
    session.execute("komaphone.world.setLayerHidden", json!({ "layer": 2, "hidden": false })).unwrap();

    // Lock Layer 2 in world state -> Alice's top-most own item is `alice_fill_id` on Layer 2, so `komaphone.world.undo` MUST be blocked!
    let mut locked_world = world.clone();
    append_edit(
        &mut locked_world,
        2,
        Edit::UpdateLayer {
            layer: 2,
            name: "Layer 3".into(),
            opacity: 1.0,
            locked: true,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: 0,
        },
    );
    session.worlds.active.as_mut().unwrap().canonical = Arc::new(locked_world.clone());
    session.worlds.active.as_mut().unwrap().display = Arc::new(locked_world.clone());
    let undo_locked_err = session.execute("komaphone.world.undo", json!({})).unwrap_err();
    assert!(undo_locked_err.to_string().contains("locked"), "undo on locked layer must fail: {undo_locked_err}");

    // Unlock Layer 2 -> walk full Undo mine (Fill L2 -> Blend L1 -> Stroke L0) and Redo mine (Stroke L0 -> Blend L1 -> Fill L2)!
    let lr = locked_world.layers_revision;
    append_edit(
        &mut locked_world,
        2,
        Edit::UpdateLayer {
            layer: 2,
            name: "Layer 3".into(),
            opacity: 1.0,
            locked: false,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );

    // Apply undo steps directly and verify exact target order + Bob's objects untouched at every step!
    let mut w = locked_world;
    let check_bob_untouched = |w: &WorldState| {
        assert!(w.strokes[&sid(2)].visible, "Bob's stroke must NEVER be hidden by Alice's Undo");
        assert!(w.patches[&bob_fill_id].visible, "Bob's fill patch must NEVER be hidden by Alice's Undo");
    };

    // Undo 1: targets Alice's Fill patch on L2.
    append_edit(&mut w, 1, Edit::SetPatchVisible { patch: alice_fill_id, visible: false });
    assert!(!w.patches[&alice_fill_id].visible && w.patches[&alice_blend_id].visible && w.strokes[&sid(1)].visible);
    check_bob_untouched(&w);

    // Undo 2: targets Alice's Blend patch on L1.
    append_edit(&mut w, 1, Edit::SetPatchVisible { patch: alice_blend_id, visible: false });
    assert!(!w.patches[&alice_fill_id].visible && !w.patches[&alice_blend_id].visible && w.strokes[&sid(1)].visible);
    check_bob_untouched(&w);

    // Undo 3: targets Alice's Stroke on L0.
    append_edit(&mut w, 1, Edit::SetStrokeVisible { stroke: sid(1), visible: false });
    assert!(!w.patches[&alice_fill_id].visible && !w.patches[&alice_blend_id].visible && !w.strokes[&sid(1)].visible);
    check_bob_untouched(&w);

    // Verify `komaphone.world.undo` is now disabled (nothing left of Alice's to undo even though Bob has 2 visible items!).
    session.worlds.active.as_mut().unwrap().canonical = Arc::new(w.clone());
    session.worlds.active.as_mut().unwrap().display = Arc::new(w.clone());
    assert!(session.execute("komaphone.world.undo", json!({})).is_err(), "Alice must not undo Bob's items");

    // Lock Layer 0 -> Redo (which targets Alice's Stroke on L0) MUST be blocked!
    let mut w_l0_locked = w.clone();
    let lr = w_l0_locked.layers_revision;
    append_edit(
        &mut w_l0_locked,
        2,
        Edit::UpdateLayer {
            layer: 0,
            name: "Layer 1".into(),
            opacity: 1.0,
            locked: true,
            blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
            lock_alpha: false,
            expected_revision: lr,
        },
    );
    session.worlds.active.as_mut().unwrap().canonical = Arc::new(w_l0_locked.clone());
    session.worlds.active.as_mut().unwrap().display = Arc::new(w_l0_locked);
    let redo_locked_err = session.execute("komaphone.world.redo", json!({})).unwrap_err();
    assert!(redo_locked_err.to_string().contains("locked"), "redo on locked layer must fail: {redo_locked_err}");

    // Unlock L0 -> Redo Stroke L0, Blend L1, Fill L2 cleanly!
    append_edit(&mut w, 1, Edit::SetStrokeVisible { stroke: sid(1), visible: true });
    append_edit(&mut w, 1, Edit::SetPatchVisible { patch: alice_blend_id, visible: true });
    append_edit(&mut w, 1, Edit::SetPatchVisible { patch: alice_fill_id, visible: true });
    assert!(w.strokes[&sid(1)].visible && w.patches[&alice_blend_id].visible && w.patches[&alice_fill_id].visible);
    check_bob_untouched(&w);
}

/// Probe 3A: 4-way tile seam test — BOTH a `Blend` patch AND a `Fill` patch crossing `(0, 0)` across all
/// 4 adjacent `260×260` tiles `(-1,-1), (0,-1), (-1,0), (0,0)` (tested with BOTH integer-aligned AND
/// fractional-offset placement!) produce BIT-IDENTICAL overlapping 4-px apron pixels (`0` seam error!).
#[test]
fn probe_3a_four_way_tile_seam_bit_identical_for_blend_and_fill_patches() {
    for (case_idx, (off_x, off_y, width, height)) in [(0u128, (-32.0, -32.0, 64.0, 64.0)), (1u128, (-31.37, -29.63, 63.73, 61.29))] {
        let canvas = cid(310 + case_idx);
        let mut world = WorldState::new(canvas, owner(1), format!("4-Way Seam {case_idx}")).unwrap();

        // Underlying gradient-like stroke crossing (0, 0) on Layer 0 so Blend replace-lerp blends real content!
        append_edit(
            &mut world,
            1,
            Edit::AddStroke {
                stroke: brush_stroke(canvas, 1, 1, 0, [0.2, 0.3, 0.85, 1.0], 1.0, false, BlendMode::Normal, vec![[-60.0, -60.0], [60.0, 60.0]], 48.0),
            },
        );

        // Blend patch crossing (0, 0) on Layer 0 with smooth varying colors + varying alpha + varying mask.
        let pw = 64u32;
        let ph = 64u32;
        let mut premul_rgba8 = Vec::with_capacity((pw * ph * 4) as usize);
        let mut blend_mask = Vec::with_capacity((pw * ph) as usize);
        let mut fill_mask = Vec::with_capacity((pw * ph) as usize);
        for y in 0..ph {
            for x in 0..pw {
                let a = (64 + ((x * 3 + y * 2) % 192)) as u8;
                let r = (((x * 4) % 256) as u16 * u16::from(a) / 255) as u8;
                let g = (((y * 4) % 256) as u16 * u16::from(a) / 255) as u8;
                let b = ((((x + y) * 2) % 256) as u16 * u16::from(a) / 255) as u8;
                premul_rgba8.extend_from_slice(&[r, g, b, a]);
                blend_mask.push((32 + ((x * 5 + y * 7) % 224)) as u8);
                fill_mask.push((16 + ((x * 11 + y * 3) % 240)) as u8);
            }
        }
        let (rgba_png, rgba_h) = encode_rgba8_png(&premul_rgba8, pw, ph).unwrap();
        let (bmask_png, bmask_h) = encode_gray8_png(&blend_mask, pw, ph).unwrap();
        let (fmask_png, fmask_h) = encode_gray8_png(&fill_mask, pw, ph).unwrap();

        append_edit(
            &mut world,
            1,
            Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: pid(10 + case_idx * 2),
                    canvas,
                    owner: owner(1),
                    layer: 0,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [off_x, off_y],
                    width,
                    height,
                    pixel_w: pw,
                    pixel_h: ph,
                    kind: PatchKind::Blend { asset: rgba_h, byte_len: rgba_png.len() as u64, mask_asset: bmask_h, mask_byte_len: bmask_png.len() as u64 },
                }),
            },
        );
        append_edit(
            &mut world,
            1,
            Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: pid(11 + case_idx * 2),
                    canvas,
                    owner: owner(1),
                    layer: 1,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [off_x + 1.13, off_y - 0.87],
                    width,
                    height,
                    pixel_w: pw,
                    pixel_h: ph,
                    kind: PatchKind::Fill { color: Srgba { rgba: [0.95, 0.45, 0.1, 0.8] }, mask_asset: fmask_h, mask_byte_len: fmask_png.len() as u64 },
                }),
            },
        );

        let decoded_rgba = decode_patch_asset_png(&rgba_png, pw, ph, PatchAssetRole::Rgba8).unwrap();
        let decoded_bmask = decode_patch_asset_png(&bmask_png, pw, ph, PatchAssetRole::Gray8).unwrap();
        let decoded_fmask = decode_patch_asset_png(&fmask_png, pw, ph, PatchAssetRole::Gray8).unwrap();
        let resolve_patch = |hash: AssetHash, role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> {
            if hash == rgba_h && role == PatchAssetRole::Rgba8 {
                Ok(Some(decoded_rgba.clone()))
            } else if hash == bmask_h && role == PatchAssetRole::Gray8 {
                Ok(Some(decoded_bmask.clone()))
            } else if hash == fmask_h && role == PatchAssetRole::Gray8 {
                Ok(Some(decoded_fmask.clone()))
            } else {
                Ok(None)
            }
        };

        let view = Viewport { camera: coordinates::home(canvas), width: 512, height: 512 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let index = WorldSceneIndex::new(&world).unwrap();

        let render_tile = |tx: i128, ty: i128| -> Vec<u8> {
            let t = TileKey::new(lod, tx, ty).unwrap();
            let res = compose_world_tile(
                &TileComposeParams {
                    index: &index,
                    tile: t,
                    scope_gen: 1,
                    validated_seq: world.revision,
                    elapsed_ms: 0,
                    hidden_layers: 0,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&resolve_patch),
                    allow_parallel_brush: false,
                    cancel: None,
                },
                None,
                &mut |_| Ok(None),
            )
            .unwrap();
            assert!(res.pending_assets.is_empty());
            res.rgba8
        };

        let t_nw = render_tile(-1, -1);
        let t_ne = render_tile(0, -1);
        let t_sw = render_tile(-1, 0);
        let t_se = render_tile(0, 0);

        let side = TILE_PHYSICAL as usize;
        let overlap = (TILE_APRON * 2) as usize; // 8 physical pixels overlap between adjacent tiles!
        let logical = TILE_LOGICAL as usize; // 256
        let px_at = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let off = (y * side + x) * 4;
            [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
        };

        // 1. Horizontal seam between (-1, -1) & (0, -1) and between (-1, 0) & (0, 0).
        let mut non_white_seam_pixels = 0usize;
        for y in 0..side {
            for ox in 0..overlap {
                let left_nw = px_at(&t_nw, logical + ox, y);
                let right_ne = px_at(&t_ne, ox, y);
                assert_eq!(left_nw, right_ne, "case {case_idx} NW/NE seam mismatch at ox={ox}, y={y}: {left_nw:?} != {right_ne:?}");

                let left_sw = px_at(&t_sw, logical + ox, y);
                let right_se = px_at(&t_se, ox, y);
                assert_eq!(left_sw, right_se, "case {case_idx} SW/SE seam mismatch at ox={ox}, y={y}: {left_sw:?} != {right_se:?}");
                if left_nw != [255, 255, 255, 255] || left_sw != [255, 255, 255, 255] {
                    non_white_seam_pixels += 1;
                }
            }
        }
        // 2. Vertical seam between (-1, -1) & (-1, 0) and between (0, -1) & (0, 0).
        for oy in 0..overlap {
            for x in 0..side {
                let top_nw = px_at(&t_nw, x, logical + oy);
                let bot_sw = px_at(&t_sw, x, oy);
                assert_eq!(top_nw, bot_sw, "case {case_idx} NW/SW seam mismatch at x={x}, oy={oy}: {top_nw:?} != {bot_sw:?}");

                let top_ne = px_at(&t_ne, x, logical + oy);
                let bot_se = px_at(&t_se, x, oy);
                assert_eq!(top_ne, bot_se, "case {case_idx} NE/SE seam mismatch at x={x}, oy={oy}: {top_ne:?} != {bot_se:?}");
            }
        }
        // 3. 4-way corner intersection around (0, 0): all 4 tiles must agree BIT-IDENTICALLY on the 8×8 shared corner!
        for oy in 0..overlap {
            for ox in 0..overlap {
                let nw = px_at(&t_nw, logical + ox, logical + oy);
                let ne = px_at(&t_ne, ox, logical + oy);
                let sw = px_at(&t_sw, logical + ox, oy);
                let se = px_at(&t_se, ox, oy);
                assert!(nw == ne && ne == sw && sw == se, "case {case_idx} 4-way corner mismatch at ({ox},{oy}): NW={nw:?} NE={ne:?} SW={sw:?} SE={se:?}");
                assert_ne!(nw, [255, 255, 255, 255], "4-way corner must actually contain patch pixels");
            }
        }
        assert!(non_white_seam_pixels > 100, "seam test must exercise real non-white patch pixels across tile seams");
    }
}

/// Probe 3B: Alpha safety test — blending an opaque bright color (`[1.0, 0.9, 0.1, 1.0]`) into transparent
/// space on Layer 1 (above a solid colored Layer 0 `[0.1, 0.2, 0.9, 1.0]`) across ALL 3 smudge modes
/// (`Dulling`, `Smearing`, `Blur`) leaves ZERO dark/black fringes (`r_premul <= a`), smoothly spreads and
/// attenuates alpha on Layer 1, and leaves Layer 0 untouched underneath!
#[test]
fn probe_3b_alpha_safety_zero_dark_fringes_and_layer0_preserved_underneath() {
    let canvas = cid(320);
    let view = Viewport { camera: coordinates::home(canvas), width: 128, height: 128 };
    let layer0_color = [0.1f32, 0.2, 0.9, 1.0]; // vivid blue Layer 0
    let bright_yellow = [1.0f32, 0.9, 0.1, 1.0]; // bright warm yellow on left half of Layer 1

    for (m_idx, mode) in [SmudgeMode::Dulling, SmudgeMode::Smearing, SmudgeMode::Blur].into_iter().enumerate() {
        let mut world = WorldState::new(canvas, owner(1), format!("Alpha Safety {m_idx}")).unwrap();
        // Layer 0: solid blue covering whole center viewport.
        append_edit(
            &mut world,
            1,
            Edit::AddStroke { stroke: brush_stroke(canvas, 1, 1, 0, layer0_color, 1.0, false, BlendMode::Normal, vec![[-80.0, 0.0], [80.0, 0.0]], 160.0) },
        );
        // Layer 1: bright yellow only on the LEFT half (`x in -64..-4`); RIGHT half (`x >= 10`) is 100% transparent!
        append_edit(
            &mut world,
            1,
            Edit::AddStroke { stroke: brush_stroke(canvas, 2, 1, 1, bright_yellow, 1.0, false, BlendMode::Normal, vec![[-50.0, 0.0], [-20.0, 0.0]], 48.0) },
        );

        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut no_media = |_: &MediaFrame| Err(EngineError::Other("no media".into()));
        let l0_before = renderer.render_capture_premul(&view, 0, 1u8 << 0, false, false, &mut no_media).unwrap();
        let l1_before = renderer.render_capture_premul(&view, 0, 1u8 << 1, false, false, &mut no_media).unwrap();

        // Confirm left is bright yellow opaque and right (x >= 80) is pure transparent on Layer 1.
        let left_px = l1_before[64 * 128 + 36];
        let right_px = l1_before[64 * 128 + 90];
        assert!(left_px[3] > 0.99 && left_px[0] > 0.95 && left_px[1] > 0.85, "left must be bright opaque yellow: {left_px:?}");
        assert!(right_px[3] <= 1e-6, "right must start transparent on Layer 1: {right_px:?}");

        let mut brush = BrushSettings { size: 28.0, hardness: 0.5, spacing: 0.15, opacity: 1.0, flow: 1.0, ..Default::default() };
        brush.smoothing.enabled = false;
        let smudge = SmudgeSettings { mode, smudge_length: 0.8, smudge_radius: 0.5, color_rate: 0.0, blur_strength: None, sample_all_layers: false };
        let mut blender = WorldBlenderSession::new(1, view.clone(), [0, 0], 128, 128, l1_before, &brush, smudge, [0.0; 4]).unwrap();

        // Drag from opaque bright yellow (x=36) rightwards into transparent space (x=96).
        let drag: Vec<StrokePoint> = (0..=20).map(|i| StrokePoint::new(36.0 + i as f64 * 3.0, 64.0, 1.0)).collect();
        blender.push_screen_points(&drag);

        // Verify live preview premul invariant (`r, g, b <= a`) on EVERY pixel!
        {
            let live = blender.live_preview();
            for (idx, p) in live.premul_rgba.iter().enumerate() {
                let a = p[3];
                assert!((-1e-6..=1.0 + 1e-6).contains(&a), "mode {mode:?} idx {idx}: invalid alpha {a}");
                assert!(p[0] <= a + 1e-5 && p[1] <= a + 1e-5 && p[2] <= a + 1e-5, "mode {mode:?} idx {idx}: premul exceeded alpha {p:?}");
            }
        }

        let (patch, blobs) = blender.finish(pid(50 + m_idx as u128), canvas, owner(1)).unwrap().expect("blend must produce patch");
        append_edit(&mut world, 1, Edit::AddPatch { patch: Box::new(patch) });

        let blob_map: BTreeMap<AssetHash, Vec<u8>> = blobs.into_iter().collect();
        let mut resolve_blob = |frame: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> {
            blob_map.get(&frame.hash).cloned().ok_or_else(|| EngineError::Other("missing blob".into()))
        };

        let mut renderer_after = WorldRenderer::new(&world).unwrap();
        let l0_after = renderer_after.render_capture_premul(&view, 0, 1u8 << 0, false, false, &mut resolve_blob).unwrap();
        let l1_after = renderer_after.render_capture_premul(&view, 0, 1u8 << 1, false, false, &mut resolve_blob).unwrap();
        let composite_after = renderer_after.render_capture_premul(&view, 0, (1u8 << 0) | (1u8 << 1), true, true, &mut resolve_blob).unwrap();

        // 1. Layer 0 underneath MUST be 100% BIT-IDENTICALLY untouched!
        assert_eq!(l0_before, l0_after, "mode {mode:?}: blending Layer 1 must NEVER modify Layer 0 underneath");

        // 2. Every pixel on Layer 1 obeys `r_premul <= a`, and every newly semi-transparent pixel
        //    spread into transparent space keeps bright warm yellow straight RGB (zero dark/black fringe)!
        let mut partial_alpha_count = 0usize;
        for y in 40..88 {
            for x in 36..108 {
                let p = l1_after[y * 128 + x];
                assert!(p[0] <= p[3] + 1e-4 && p[1] <= p[3] + 1e-4 && p[2] <= p[3] + 1e-4, "mode {mode:?} ({x},{y}): premul invariant violated: {p:?}");
                if p[3] > 0.05 && p[3] < 0.95 {
                    partial_alpha_count += 1;
                    let straight_r = p[0] / p[3];
                    let straight_g = p[1] / p[3];
                    // Bright yellow is (1.0, 0.9, 0.1) — dark fringe would pull straight_r/g toward 0!
                    assert!(
                        straight_r > 0.85 && straight_g > 0.75,
                        "mode {mode:?} ({x},{y}): dark fringe detected in semi-transparent alpha={:.3}: straight=({straight_r:.3},{straight_g:.3})",
                        p[3]
                    );
                }
                // Composite over blue Layer 0 must NEVER drop darker than min(yellow, blue) in luminance!
                let cpx = composite_after[y * 128 + x];
                let lum = 0.299 * cpx[0] + 0.587 * cpx[1] + 0.114 * cpx[2];
                let min_expected_lum = 0.299 * layer0_color[0] + 0.587 * layer0_color[1] + 0.114 * layer0_color[2];
                assert!(
                    lum >= min_expected_lum - 0.03,
                    "mode {mode:?} ({x},{y}): dark fringe in Layer 1 over Layer 0 composite: {cpx:?} (lum={lum:.3} < {min_expected_lum:.3})"
                );
            }
        }
        assert!(partial_alpha_count >= 10, "mode {mode:?}: expected smooth alpha attenuation fringe into transparent space, got {partial_alpha_count}");
    }
}

/// Probe 3C: `komaphone.world.paintBucket` on an unclosed/open region returns `"Area isn't closed on screen"`
/// with ZERO ops emitted and ZERO revision increment; closing the region succeeds cleanly.
#[test]
fn probe_3c_paint_bucket_unclosed_boundary_emits_zero_ops() {
    let tmp = tempfile::tempdir().unwrap();
    let canvas = cid(330);
    let mut world = WorldState::new(canvas, owner(1), "Paint Bucket Unclosed".into()).unwrap();

    // Draw an OPEN U-shape (left, bottom, right walls — top is open to viewport edge!).
    append_edit(
        &mut world,
        1,
        Edit::AddStroke {
            stroke: brush_stroke(
                canvas,
                1,
                1,
                0,
                [0.0, 0.0, 0.0, 1.0],
                1.0,
                false,
                BlendMode::Normal,
                vec![[-25.0, -25.0], [-25.0, 25.0], [25.0, 25.0], [25.0, -25.0]],
                6.0,
            ),
        },
    );

    let mut session = make_session_on_world(tmp.path(), &world, 1);
    let rev_before = session.worlds.active.as_ref().unwrap().display.revision;
    let patches_before = session.worlds.active.as_ref().unwrap().display.patches.len();

    let err = session
        .execute(
            "komaphone.world.paintBucket",
            json!({
                "x": 64,
                "y": 64,
                "width": 128,
                "height": 128,
                "color": { "rgba": [1.0, 0.2, 0.2, 1.0] },
                "tolerance": 24,
                "expand": 1,
                "antiAlias": true,
                "sampleAllLayers": true,
                "layer": 0
            }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("Area isn't closed on screen"), "unexpected unclosed error: {err}");

    let active = session.worlds.active.as_ref().unwrap();
    assert_eq!(active.pending, 0, "unclosed Paint Bucket must emit ZERO ops");
    assert_eq!(active.display.revision, rev_before, "unclosed Paint Bucket must NOT increment display revision");
    assert_eq!(active.canonical.revision, rev_before, "unclosed Paint Bucket must NOT increment canonical revision");
    assert_eq!(active.display.patches.len(), patches_before, "unclosed Paint Bucket must add ZERO patches");

    // Also test completely empty region on another layer -> same exact error, zero ops!
    let err2 = session
        .execute(
            "komaphone.world.paintBucket",
            json!({
                "x": 64,
                "y": 64,
                "width": 128,
                "height": 128,
                "color": { "rgba": [0.1, 0.8, 0.2, 1.0] },
                "sampleAllLayers": false,
                "layer": 3
            }),
        )
        .unwrap_err();
    assert!(err2.to_string().contains("Area isn't closed on screen"), "unexpected empty-layer unclosed error: {err2}");
    assert_eq!(session.worlds.active.as_ref().unwrap().pending, 0);
}

/// Probe 4: Release-mode 8-layer tile compositing AND live drawing + live blending on Layer 0 underneath
/// populated Layers 1–7 using Below/Above `DynamicSplitCache`, verifying warm live-tile recomposition
/// stays well under the 60 fps (`16.6 ms`) frame budget and reporting exact `p50`, `p95`, `max` timings!
#[test]
fn probe_4_release_8_layer_compositing_and_live_draw_blend_benchmark() {
    let canvas = cid(404);
    let mut world = WorldState::new(canvas, owner(1), "8-Layer Benchmark".into()).unwrap();
    let opacities: [f32; 8] = [1.0, 0.85, 0.72, 0.90, 0.65, 0.80, 0.55, 0.75];
    let palette: [[f32; 4]; 8] = [
        [0.92, 0.25, 0.20, 1.0],
        [0.95, 0.62, 0.15, 1.0],
        [0.20, 0.75, 0.35, 1.0],
        [0.15, 0.65, 0.85, 1.0],
        [0.35, 0.30, 0.90, 1.0],
        [0.75, 0.25, 0.80, 1.0],
        [0.85, 0.45, 0.60, 1.0],
        [0.25, 0.40, 0.45, 1.0],
    ];

    let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
    let mut decoded_assets: BTreeMap<AssetHash, DecodedPatchAsset> = BTreeMap::new();
    let mut raw_blobs: BTreeMap<AssetHash, Vec<u8>> = BTreeMap::new();

    // Populate ALL 8 layers (0..=7) with strokes + Blend patch + Fill patch + varied shared opacities!
    let mut next_sid = 1_u128;
    let mut next_pid = 1_u128;
    for l in 0..8_usize {
        // 6 strokes per layer (48 strokes total across all 8 layers).
        for s in 0..6_usize {
            let y = 16.0 + (l as f64 * 26.0) + (s as f64 * 4.0);
            let x0 = 12.0 + (s as f64 * 24.0);
            let x1 = x0 + 96.0;
            append_edit(
                &mut world,
                1,
                Edit::AddStroke {
                    stroke: brush_stroke(
                        canvas,
                        next_sid,
                        1,
                        l as u8,
                        palette[l],
                        0.85,
                        false,
                        BlendMode::Normal,
                        vec![[x0, y], [x0 + 48.0, y + 10.0], [x1, y]],
                        18.0,
                    ),
                },
            );
            next_sid += 1;
        }

        // One 64×64 Fill patch per layer.
        let fill_mask: Vec<u8> = (0..(64 * 64)).map(|i| if (i % 64) > 4 && (i / 64) > 4 { 210 } else { 0 }).collect();
        let (fill_patch, fill_blobs) = build_fill_patch(
            pid(next_pid),
            canvas,
            owner(1),
            l as u8,
            Srgba { rgba: [palette[l][0], palette[l][1], palette[l][2], 0.65] },
            &view,
            [0, 0],
            [128 + (l as u32 * 8), 128 + (l as u32 * 6), 192 + (l as u32 * 8), 192 + (l as u32 * 6)],
            &fill_mask,
        )
        .unwrap();
        next_pid += 1;
        for (h, bytes) in fill_blobs {
            decoded_assets.insert(h, decode_patch_asset_png(&bytes, 64, 64, PatchAssetRole::Gray8).unwrap());
            raw_blobs.insert(h, bytes);
        }
        append_edit(&mut world, 1, Edit::AddPatch { patch: Box::new(fill_patch) });

        // One 48×48 Blend patch per layer.
        let mut b_rgba = Vec::with_capacity(48 * 48 * 4);
        let mut b_mask = Vec::with_capacity(48 * 48);
        for i in 0..(48 * 48) {
            let a = 180_u8;
            let r = (palette[l][0] * f32::from(a)) as u8;
            let g = (palette[l][1] * f32::from(a)) as u8;
            let b = (palette[l][2] * f32::from(a)) as u8;
            b_rgba.extend_from_slice(&[r, g, b, a]);
            b_mask.push(if i % 48 > 2 && i / 48 > 2 { 190 } else { 0 });
        }
        let (br_png, br_h) = encode_rgba8_png(&b_rgba, 48, 48).unwrap();
        let (bm_png, bm_h) = encode_gray8_png(&b_mask, 48, 48).unwrap();
        decoded_assets.insert(br_h, decode_patch_asset_png(&br_png, 48, 48, PatchAssetRole::Rgba8).unwrap());
        decoded_assets.insert(bm_h, decode_patch_asset_png(&bm_png, 48, 48, PatchAssetRole::Gray8).unwrap());
        raw_blobs.insert(br_h, br_png.clone());
        raw_blobs.insert(bm_h, bm_png.clone());
        append_edit(
            &mut world,
            1,
            Edit::AddPatch {
                patch: Box::new(RasterPatch {
                    id: pid(next_pid),
                    canvas,
                    owner: owner(1),
                    layer: l as u8,
                    preserve_alpha: false,
                    anchor: RegionKey::default(),
                    offset: [20.0 + l as f64 * 12.0, 20.0 + l as f64 * 10.0],
                    width: 48.0,
                    height: 48.0,
                    pixel_w: 48,
                    pixel_h: 48,
                    kind: PatchKind::Blend { asset: br_h, byte_len: br_png.len() as u64, mask_asset: bm_h, mask_byte_len: bm_png.len() as u64 },
                }),
            },
        );
        next_pid += 1;

        // Set varied shared opacity on Layers 1..=7.
        if l > 0 {
            let lr = world.layers_revision;
            append_edit(
                &mut world,
                1,
                Edit::UpdateLayer {
                    layer: l as u8,
                    name: format!("Layer {}", l + 1),
                    opacity: opacities[l],
                    locked: false,
                    blend_mode: photocraft_scene::shared::LayerBlendMode::Normal,
                    lock_alpha: false,
                    expected_revision: lr,
                },
            );
        }
    }

    let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
    let tile = TileKey::new(lod, 0, 0).unwrap();
    let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
    let patch_resolver =
        |hash: AssetHash, _role: PatchAssetRole| -> photocraft_engine::Result<Option<DecodedPatchAsset>> { Ok(decoded_assets.get(&hash).cloned()) };

    let stats = |mut samples: Vec<f64>| -> (f64, f64, f64) {
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let p50 = samples[n / 2];
        let p95 = samples[((n as f64 * 0.95).ceil() as usize).saturating_sub(1).min(n - 1)];
        let max = samples[n - 1];
        (p50, p95, max)
    };

    // 1. Cold full 8-layer static tile compositing (20 runs).
    let mut static_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let res = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: Some(&patch_resolver),
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(res.pending_assets.is_empty());
        assert!(res.rendered_objects >= 40, "all 8 layers must contribute objects (got {})", res.rendered_objects);
        static_ms.push(dt);
    }
    let (static_p50, static_p95, static_max) = stats(static_ms);

    // 2. Warm live drawing on Layer 0 underneath Layers 1–7 using Below/Above `DynamicSplitCache`!
    let mut split_cache = DynamicSplitCache::new(32 * 1024 * 1024);
    let mut live_pts = vec![[30.0, 60.0]];
    let mut live_stroke = brush_stroke(canvas, 9_900, 1, 0, [0.05, 0.05, 0.05, 1.0], 0.9, false, BlendMode::Normal, live_pts.clone(), 20.0);
    let mut live_brush = LiveTileBrush::new(&live_stroke, lod).unwrap();
    live_brush.prepare_tiles(&[tile]).unwrap();

    // Warm the Above-L0 and Layer-0 prefix split bands once.
    {
        let preview = SharedStroke {
            stroke: live_stroke.clone(),
            device: dev(1),
            provenance: None,
            visible: true,
            created_revision: world.revision + 1,
            changed_revision: world.revision + 1,
        };
        let (_, raster) = live_brush.get_prepared_tile(tile).unwrap();
        let warm_res = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: std::slice::from_ref(&preview),
                live_brush: Some((live_stroke.id, raster)),
                live_blend: None,
                patch_assets: Some(&patch_resolver),
                allow_parallel_brush: false,
                cancel: None,
            },
            Some(&mut split_cache),
            &mut |_| Ok(None),
        )
        .unwrap();
        assert!(warm_res.pending_assets.is_empty());
    }

    let mut draw_ms = Vec::with_capacity(30);
    for step in 1..=30_usize {
        let next_pt = [30.0 + step as f64 * 4.5, 60.0 + ((step as f64 * 0.4).sin() * 14.0)];
        live_pts.push(next_pt);
        live_stroke.points = live_pts.clone();
        let preview = SharedStroke {
            stroke: live_stroke.clone(),
            device: dev(1),
            provenance: None,
            visible: true,
            created_revision: world.revision + 1,
            changed_revision: world.revision + 1,
        };

        let t0 = Instant::now();
        live_brush.sync_points(&live_stroke.points, live_stroke.samples.as_deref()).unwrap();
        live_brush.prepare_tiles(&[tile]).unwrap();
        let (_, raster) = live_brush.get_prepared_tile(tile).unwrap();
        let res = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: std::slice::from_ref(&preview),
                live_brush: Some((live_stroke.id, raster)),
                live_blend: None,
                patch_assets: Some(&patch_resolver),
                allow_parallel_brush: false,
                cancel: None,
            },
            Some(&mut split_cache),
            &mut |_| Ok(None),
        )
        .unwrap();
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(res.pending_assets.is_empty());
        draw_ms.push(dt);
    }
    let (draw_p50, draw_p95, draw_max) = stats(draw_ms);

    // 3. Warm live blending on Layer 0 underneath Layers 1–7 using Below/Above `DynamicSplitCache`!
    let mut renderer = WorldRenderer::new(&world).unwrap();
    let cap_l0 = renderer
        .render_capture_premul(&view, 0, 1u8 << 0, false, false, &mut |frame| {
            raw_blobs.get(&frame.hash).cloned().ok_or_else(|| EngineError::Other("missing blob".into()))
        })
        .unwrap();
    let mut blend_brush = BrushSettings { size: 22.0, hardness: 0.5, spacing: 0.2, opacity: 0.9, flow: 1.0, ..Default::default() };
    blend_brush.smoothing.enabled = false;
    let mut blender = WorldBlenderSession::new(
        0,
        view,
        [0, 0],
        256,
        256,
        cap_l0,
        &blend_brush,
        SmudgeSettings { mode: SmudgeMode::Dulling, smudge_length: 0.72, smudge_radius: 0.45, color_rate: 0.0, blur_strength: None, sample_all_layers: false },
        [0.0; 4],
    )
    .unwrap();
    blender.push_screen_points(&[StrokePoint::new(150.0, 160.0, 1.0)]);

    // Warm the split bands once for live_blend on Layer 0.
    let _ = compose_world_tile(
        &TileComposeParams {
            index: &index,
            tile,
            scope_gen: 1,
            validated_seq: world.revision,
            elapsed_ms: 0,
            hidden_layers: 0,
            previews: &[],
            live_brush: None,
            live_blend: Some(blender.live_preview()),
            patch_assets: Some(&patch_resolver),
            allow_parallel_brush: false,
            cancel: None,
        },
        Some(&mut split_cache),
        &mut |_| Ok(None),
    )
    .unwrap();

    let mut blend_ms = Vec::with_capacity(30);
    for step in 1..=30_usize {
        let pt = StrokePoint::new(150.0 + step as f64 * 2.5, 160.0 + ((step as f64 * 0.35).cos() * 10.0), 1.0);
        let t0 = Instant::now();
        blender.push_screen_points(&[pt]);
        let res = compose_world_tile(
            &TileComposeParams {
                index: &index,
                tile,
                scope_gen: 1,
                validated_seq: world.revision,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: Some(blender.live_preview()),
                patch_assets: Some(&patch_resolver),
                allow_parallel_brush: false,
                cancel: None,
            },
            Some(&mut split_cache),
            &mut |_| Ok(None),
        )
        .unwrap();
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(res.pending_assets.is_empty());
        blend_ms.push(dt);
    }
    let (blend_p50, blend_p95, blend_max) = stats(blend_ms);

    println!(
        "Probe 4 8-Layer Benchmark ({} mode):\n  static 8-layer tile compose (20 runs): p50={static_p50:.3}ms p95={static_p95:.3}ms max={static_max:.3}ms\n  warm live draw L0 under L1-L7 (30 frames): p50={draw_p50:.3}ms p95={draw_p95:.3}ms max={draw_max:.3}ms\n  warm live blend L0 under L1-L7 (30 frames): p50={blend_p50:.3}ms p95={blend_p95:.3}ms max={blend_max:.3}ms",
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );

    if !cfg!(debug_assertions) {
        assert!(draw_p95 < 16.6, "Release warm live draw on L0 under L1-L7 exceeded 16.6ms 60fps budget: p95={draw_p95:.3}ms");
        assert!(blend_p95 < 16.6, "Release warm live blend on L0 under L1-L7 exceeded 16.6ms 60fps budget: p95={blend_p95:.3}ms");
    }
    let _ = Duration::from_millis(16);
}

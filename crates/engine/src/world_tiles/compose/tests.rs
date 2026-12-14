use super::super::index::WorldSceneIndex;
use super::*;
use photocraft_color::BlendMode;
use photocraft_paint::presets;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState};
use photocraft_scene::spatial::{TILE_APRON, TileKey, select_target_lod};
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

use crate::world_brush::to_stroke_brush;

fn hex(n: u128) -> String {
    format!("{n:032x}")
}
fn cid() -> CanvasId {
    CanvasId::new(&hex(1)).unwrap()
}
fn owner(n: u128) -> OwnerId {
    OwnerId::new(&hex(10 + n)).unwrap()
}
fn dev(n: u128) -> DeviceId {
    DeviceId::new(&hex(100 + n)).unwrap()
}
fn append(world: &mut WorldState, writer: u128, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(dev(writer)).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(20_000 + u128::from(rev))).unwrap(),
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
fn brush_stroke(id: u128, writer: u128, layer: u8, color: [f32; 4], erase: bool, mode: BlendMode, pts: Vec<[f64; 2]>, width: f32) -> Stroke {
    let all = presets::builtin();
    let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
    b.size = width;
    b.color = [color[0], color[1], color[2], 1.0];
    b.opacity = color[3];
    b.erase = erase;
    b.mode = mode;
    let sb = to_stroke_brush(&b, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex(id)).unwrap(),
        canvas: cid(),
        owner: owner(writer),
        revision: 0,
        layer,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(b.size),
        color: Srgba { rgba: b.color },
        erase: b.erase,
        brush: Some(Box::new(sb)),
        samples: None,
    }
}
fn tile_px(rgba8: &[u8], lx: usize, ly: usize) -> [u8; 4] {
    let px = lx + TILE_APRON as usize;
    let py = ly + TILE_APRON as usize;
    let off = (py * SIDE + px) * 4;
    [rgba8[off], rgba8[off + 1], rgba8[off + 2], rgba8[off + 3]]
}

#[test]
fn multi_author_chronological_order_and_shared_eraser_undo_restore() {
    for (first_dev, second_dev) in [(1u128, 9u128), (9u128, 1u128)] {
        let mut world = WorldState::new(cid(), owner(0), "Shared Paper".into()).unwrap();
        let s1 = brush_stroke(1, first_dev, 0, [1.0, 0.0, 0.0, 0.5], false, BlendMode::Normal, vec![[30.0, 40.0], [70.0, 40.0]], 20.0);
        let s2 = brush_stroke(2, second_dev, 0, [0.0, 0.0, 1.0, 0.5], false, BlendMode::Normal, vec![[50.0, 20.0], [50.0, 60.0]], 20.0);
        let erase_id = StrokeId::new(&hex(3)).unwrap();
        let s3 = brush_stroke(3, first_dev, 0, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[50.0, 40.0]], 16.0);
        append(&mut world, first_dev, Edit::AddStroke { stroke: s1 });
        append(&mut world, second_dev, Edit::AddStroke { stroke: s2 });
        let idx_before = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let before = compose_world_tile(
            &TileComposeParams {
                index: &idx_before,
                tile,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        let overlap = tile_px(&before.rgba8, 50, 40);
        assert!(overlap[2] > overlap[0], "rev 2 blue must lie over rev 1 red regardless of DeviceId: {overlap:?}");

        append(&mut world, first_dev, Edit::AddStroke { stroke: s3 });
        let idx_erased = WorldSceneIndex::new(&world).unwrap();
        let erased = compose_world_tile(
            &TileComposeParams {
                index: &idx_erased,
                tile,
                scope_gen: 1,
                validated_seq: 2,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(tile_px(&erased.rgba8, 50, 40), [255, 255, 255, 255]);

        append(&mut world, first_dev, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
        let idx_restored = WorldSceneIndex::new(&world).unwrap();
        let restored = compose_world_tile(
            &TileComposeParams {
                index: &idx_restored,
                tile,
                scope_gen: 1,
                validated_seq: 3,
                elapsed_ms: 0,
                hidden_layers: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            None,
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(restored.rgba8, before.rgba8);
    }
}

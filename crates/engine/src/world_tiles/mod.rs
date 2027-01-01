//! World-space `260×260` per-layer LOD tile pyramid, octave-bucketed spatial index with
//! bounded sparse micro-summaries, isolated transparent-layer live composition, lazy per-layer
//! dirty-rect validation, cooperative-cancel worker pool, and optional `KLTIL01\0` disk cache.
use photocraft_scene::LAYER_COUNT;
use photocraft_scene::spatial::{TileKey, WorldRect};

pub mod compose;
pub mod index;
pub mod manager;

/// Maximum per-layer targeted dirty rects kept in a [`SceneDirtyDelta`] before
/// promoting ONLY that layer into `full_layers`.
pub const MAX_DELTA_RECTS_PER_LAYER: usize = 256;

/// Canonical per-layer world tile coordinate (`tile` + `layer` in `0..LAYER_COUNT`).
/// Always fenced inside [`WorldTileManager`] by `(ScopeKey, scope_gen)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LayerTileKey {
    pub tile: TileKey,
    pub layer: u8,
}

impl LayerTileKey {
    #[inline]
    pub const fn new(tile: TileKey, layer: u8) -> Self {
        Self { tile, layer }
    }
}

/// One dirty world rectangle scoped to a bitmask of affected layers (`bit L = 1 << L`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LayerDirtyRect {
    pub layer_mask: u8,
    pub rect: WorldRect,
}

/// Per-layer scene invalidation delta emitted by [`WorldSceneIndex`] and [`crate::world_media::WorldRenderer`].
///
/// - Empty (`full_layers == 0 && rects.is_empty()`): zero tile invalidations (e.g., `Edit::UpdateLayer`,
///   `Edit::ReorderLayers`, `Rename`, tours).
/// - Overflow (`> MAX_DELTA_RECTS_PER_LAYER` on Layer `K`) collapses ONLY Layer `K` into `full_layers`,
///   never cross-contaminating other layers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SceneDirtyDelta {
    pub full_layers: u8,
    pub rects: Vec<LayerDirtyRect>,
}

impl SceneDirtyDelta {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.full_layers == 0 && self.rects.is_empty()
    }

    #[inline]
    pub fn full_all_layers() -> Self {
        Self { full_layers: u8::MAX, rects: Vec::new() }
    }

    #[inline]
    pub fn full_layers(layer_mask: u8) -> Self {
        Self { full_layers: layer_mask, rects: Vec::new() }
    }

    pub fn from_rect(layer: u8, rect: WorldRect) -> Self {
        let mut out = Self::default();
        out.push_rect(layer, rect);
        out
    }

    pub fn push_rect(&mut self, layer: u8, rect: WorldRect) {
        if usize::from(layer) >= LAYER_COUNT {
            return;
        }
        let bit = 1u8 << layer;
        if (self.full_layers & bit) != 0 {
            return;
        }
        let normalized = WorldRect::new(rect.min_x, rect.min_y, rect.max_x, rect.max_y);
        if let Some(existing_pos) = self.rects.iter().position(|r| r.rect == normalized) {
            if self.rects.get(existing_pos).is_some_and(|r| (r.layer_mask & bit) != 0) {
                return;
            }
            let layer_count = self.rects.iter().filter(|r| (r.layer_mask & bit) != 0).count();
            if layer_count >= MAX_DELTA_RECTS_PER_LAYER {
                self.full_layers |= bit;
                for r in &mut self.rects {
                    r.layer_mask &= !bit;
                }
                self.rects.retain(|r| r.layer_mask != 0);
                return;
            }
            if let Some(existing) = self.rects.get_mut(existing_pos) {
                existing.layer_mask |= bit;
            }
            return;
        }
        let layer_count = self.rects.iter().filter(|r| (r.layer_mask & bit) != 0).count();
        if layer_count >= MAX_DELTA_RECTS_PER_LAYER {
            self.full_layers |= bit;
            for r in &mut self.rects {
                r.layer_mask &= !bit;
            }
            self.rects.retain(|r| r.layer_mask != 0);
            return;
        }
        self.rects.push(LayerDirtyRect { layer_mask: bit, rect: normalized });
    }

    pub fn push_masked_rect(&mut self, mut layer_mask: u8, rect: WorldRect) {
        layer_mask &= !self.full_layers;
        while layer_mask != 0 {
            let l = layer_mask.trailing_zeros() as u8;
            layer_mask &= layer_mask - 1;
            self.push_rect(l, rect);
        }
    }

    pub fn merge(&mut self, other: Self) {
        if other.full_layers != 0 {
            self.full_layers |= other.full_layers;
            for r in &mut self.rects {
                r.layer_mask &= !self.full_layers;
            }
            self.rects.retain(|r| r.layer_mask != 0);
        }
        for r in other.rects {
            self.push_masked_rect(r.layer_mask, r.rect);
        }
    }

    pub fn affects_layer(&self, layer: u8) -> bool {
        if usize::from(layer) >= LAYER_COUNT {
            return false;
        }
        let bit = 1u8 << layer;
        (self.full_layers & bit) != 0 || self.rects.iter().any(|r| (r.layer_mask & bit) != 0)
    }

    /// Return targeted dirty rects for `layer`, or `None` if `layer` requires full invalidation.
    pub fn layer_rects(&self, layer: u8) -> Option<Vec<WorldRect>> {
        if usize::from(layer) >= LAYER_COUNT {
            return Some(Vec::new());
        }
        let bit = 1u8 << layer;
        if (self.full_layers & bit) != 0 {
            return None;
        }
        Some(self.rects.iter().filter(|r| (r.layer_mask & bit) != 0).map(|r| r.rect).collect())
    }
}

pub use compose::{
    BakedCheckpointStats, BakedCheckpointStore, BakedLayerCheckpoint, CHECKPOINT_MIN_ITEMS, CHECKPOINT_RGBA16_BYTES, CHECKPOINT_RGBA16_LEN, CHECKPOINT_STRIDE,
    DecodedPatchAsset, GrayFrame, LayerTileCheckpointCtx, LayerTileComposeParams, LayerTileComposeResult, LiveBlendPreview, MAX_RUNGS_PER_TILE,
    PatchAssetResolver, RgbaFrame, SlotKind, TileCheckpointStack, TileComposeParams, TileComposeResult, TileSubsetParams, blend_layer_pixel_over,
    compose_world_layer_tile, compose_world_layer_tile_with_checkpoints, compose_world_layer_tile_with_query, compose_world_tile, compose_world_tile_subset,
    composite_fill_patch_onto_layer_rgba8, composite_live_blend_onto_layer_rgba8, composite_live_brush_onto_layer_rgba8, composite_previews_onto_layer_rgba8,
    decode_patch_asset_png, decode_patch_gray8_png, decode_patch_rgba8_png, flatten_layer_tiles_cpu, pack_f32_to_rgba16, unpack_rgba16_to_f32,
};
pub use index::{
    ChronologicalKey, LayerTileQuery, MAX_INTERLEAVED_EXPAND, MAX_SUMMARY_LEVEL, MAX_SUMMARY_NODES_PER_TILE, SceneObject, SummaryEpoch, SummaryKey, TileQuery,
    WorldSceneIndex,
};
pub use manager::{
    CachedDynamicLayerTile, CachedLayerTile, DirtyLog, GpuCheckpointTarget, GpuTileBakeJob, GpuTileItem, LayerTileGpuPlan, ScheduleViewRequest, ScopeKey,
    TileBudget, TileManagerStats, WorldTileManager,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use photocraft_color::BlendMode;
    use photocraft_paint::presets;
    use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance};
    use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, LayerBlendMode, MediaId, MediaPlacement, OpId, SharedStroke, SourceId, WorldOp, WorldState};
    use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, WorldRect, select_target_lod};
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Viewport, coordinates};

    use super::*;
    use crate::world_brush::{LiveTileBrush, to_stroke_brush};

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

    fn append_stroke(world: &mut WorldState, writer: u128, stroke: Stroke) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(10_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: owner(writer),
                    device: dev(writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke },
                },
            })
            .unwrap();
    }

    fn make_brush_stroke(
        id: u128,
        writer: u128,
        depth: u8,
        name: &str,
        pts: Vec<[f64; 2]>,
        tweak: impl FnOnce(&mut photocraft_paint::BrushSettings),
    ) -> Stroke {
        let all = presets::builtin();
        let mut b = presets::find(&all, name).unwrap().brush.clone();
        tweak(&mut b);
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(writer),
            revision: 0,
            anchor: RegionKey { depth, ..Default::default() },
            points: pts,
            width: f64::from(b.size),
            color: Srgba { rgba: b.color },
            erase: b.erase,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }
    }

    #[test]
    fn scene_dirty_delta_overflow_isolates_only_overflowing_layer() {
        let mut delta = SceneDirtyDelta::default();
        assert!(delta.is_empty());
        let l1_rect = WorldRect::new(10, 10, 20, 20);
        delta.push_rect(1, l1_rect);
        for i in 0..(MAX_DELTA_RECTS_PER_LAYER + 5) as i128 {
            delta.push_rect(0, WorldRect::new(i * 100, 0, i * 100 + 50, 50));
        }
        assert_eq!(delta.full_layers, 1u8 << 0, "only layer 0 must overflow into full_layers");
        assert!(delta.layer_rects(0).is_none());
        assert_eq!(delta.layer_rects(1).unwrap(), vec![l1_rect], "layer 1 targeted rects must remain intact");
        assert!(delta.layer_rects(2).unwrap().is_empty());
    }

    #[test]
    fn adjacent_tiles_match_bit_identically_across_negative_axis_4way_seams() {
        let mut world = WorldState::new(cid(), owner(0), "Seams".into()).unwrap();
        append_stroke(
            &mut world,
            0,
            make_brush_stroke(1, 0, 0, "Watercolor Wet Edges", vec![[-60.0, -40.0], [60.0, 40.0]], |b| {
                b.size = 48.0;
                b.color = [0.15, 0.45, 0.85, 1.0];
                b.seed = 42;
            }),
        );
        append_stroke(
            &mut world,
            0,
            make_brush_stroke(2, 0, 0, "Chalk", vec![[-50.0, 30.0], [50.0, -30.0]], |b| {
                b.size = 36.0;
                b.mode = BlendMode::Multiply;
                b.color = [0.85, 0.25, 0.20, 1.0];
                b.seed = 77;
            }),
        );
        append_stroke(
            &mut world,
            1,
            make_brush_stroke(3, 1, 0, "Soft Round", vec![[-40.0, 0.0], [40.0, 0.0]], |b| {
                b.size = 32.0;
                b.mode = BlendMode::Dissolve;
                b.opacity = 0.6;
                b.color = [0.10, 0.70, 0.20, 1.0];
                b.seed = 99;
            }),
        );

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let compose_oracle = |tx: i128, ty: i128| {
            let t = TileKey::new(lod, tx, ty).unwrap();
            let params = TileComposeParams {
                index: &index,
                tile: t,
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                hidden_layers: 0,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            };
            compose_world_tile(&params, &mut |_| Ok(None)).unwrap().rgba8
        };
        let compose_layer = |tx: i128, ty: i128| {
            let t = TileKey::new(lod, tx, ty).unwrap();
            let params = LayerTileComposeParams {
                index: &index,
                key: LayerTileKey::new(t, 0),
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            };
            compose_world_layer_tile(&params, &mut |_| Ok(None)).unwrap().rgba8.unwrap()
        };

        let side = TILE_PHYSICAL as usize;
        let apron = (2 * TILE_APRON) as usize;
        let log = TILE_LOGICAL as usize;
        fn px(buf: &[u8], x: usize, y: usize) -> &[u8] {
            let side = TILE_PHYSICAL as usize;
            &buf[(y * side + x) * 4..(y * side + x) * 4 + 4]
        }

        for (label, tl, tr, bl, br) in [
            ("oracle", compose_oracle(-1, -1), compose_oracle(0, -1), compose_oracle(-1, 0), compose_oracle(0, 0)),
            ("layer0", compose_layer(-1, -1), compose_layer(0, -1), compose_layer(-1, 0), compose_layer(0, 0)),
        ] {
            for y in 0..side {
                for k in 0..apron {
                    assert_eq!(px(&bl, log + k, y), px(&br, k, y), "{label}: V seam mismatch at row {y} col_off {k}");
                    assert_eq!(px(&tl, log + k, y), px(&tr, k, y), "{label}: Top V seam mismatch at row {y} col_off {k}");
                }
            }
            for x in 0..side {
                for k in 0..apron {
                    assert_eq!(px(&tr, x, log + k), px(&br, x, k), "{label}: H seam mismatch at col {x} row_off {k}");
                    assert_eq!(px(&tl, x, log + k), px(&bl, x, k), "{label}: Left H seam mismatch at col {x} row_off {k}");
                }
            }
            for ky in 0..apron {
                for kx in 0..apron {
                    let c = px(&tl, log + kx, log + ky);
                    assert_eq!(c, px(&tr, kx, log + ky));
                    assert_eq!(c, px(&bl, log + kx, ky));
                    assert_eq!(c, px(&br, kx, ky));
                }
            }
        }
    }

    #[test]
    fn cold_overview_includes_tiny_marks_exceeds_4096_and_preserves_interleaved_w4_order() {
        let mut world = WorldState::new(cid(), owner(0), "Overview + Interleaved".into()).unwrap();
        append_stroke(
            &mut world,
            0,
            Stroke {
                id: StrokeId::new(&hex(1)).unwrap(),
                canvas: cid(),
                owner: owner(0),
                revision: 0,
                anchor: RegionKey { depth: 0, ..Default::default() },
                points: vec![[32.0, 32.0], [64.0, 32.0]],
                width: 48.0,
                color: Srgba { rgba: [1.0, 1.0, 0.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            },
        );
        for k in 0..8u128 {
            let x = 3200.0 + (k as f64) * 5.0;
            append_stroke(
                &mut world,
                1,
                Stroke {
                    id: StrokeId::new(&hex(100 + k)).unwrap(),
                    canvas: cid(),
                    owner: owner(1),
                    revision: 0,
                    anchor: RegionKey { depth: 1, ..Default::default() },
                    points: vec![[x, 3200.0], [x + 4.0, 3200.0]],
                    width: 4.0,
                    color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                    erase: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                    preserve_alpha: false,
                },
            );
        }
        append_stroke(
            &mut world,
            1,
            Stroke {
                id: StrokeId::new(&hex(200)).unwrap(),
                canvas: cid(),
                owner: owner(1),
                revision: 0,
                anchor: RegionKey { depth: 0, ..Default::default() },
                points: vec![[32.0, 32.0]],
                width: 48.0,
                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                erase: true,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            },
        );
        for k in 0..8u128 {
            let x = 3200.0 + (k as f64) * 5.0;
            append_stroke(
                &mut world,
                1,
                Stroke {
                    id: StrokeId::new(&hex(300 + k)).unwrap(),
                    canvas: cid(),
                    owner: owner(1),
                    revision: 0,
                    anchor: RegionKey { depth: 1, ..Default::default() },
                    points: vec![[x, 3200.0], [x + 4.0, 3200.0]],
                    width: 4.0,
                    color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
                    erase: false,
                    brush: None,
                    samples: None,
                    layer: 0,
                    preserve_alpha: false,
                },
            );
        }

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let q = index.query_tile_layer(tile, 0);
        assert!(q.summary_nodes_visited <= MAX_SUMMARY_NODES_PER_TILE);
        assert!(!q.summaries.is_empty(), "depth-1 tiny marks must appear in sub-pixel summaries at depth 0");

        let layer0 = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &index,
                key: LayerTileKey::new(tile, 0),
                scope_gen: 1,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap()
        .rgba8
        .unwrap();
        let flattened = flatten_layer_tiles_cpu(tile, &[(LayerBlendMode::Normal, 1.0, &layer0)], false);
        let side = TILE_PHYSICAL as usize;
        let mut saw_blue_at_erased_center = false;
        let mut saw_yellow_outside_eraser = false;
        for py in 30..=38 {
            for px in 30..=38 {
                let off = (py * side + px) * 4;
                let p = &flattened[off..off + 4];
                if p[2] > p[0].saturating_add(5) {
                    saw_blue_at_erased_center = true;
                }
            }
        }
        for py in 30..=38 {
            for px in 62..=68 {
                let off = (py * side + px) * 4;
                let p = &flattened[off..off + 4];
                if p[0] > 240 && p[1] > 240 && p[2] < 10 {
                    saw_yellow_outside_eraser = true;
                }
            }
        }
        assert!(saw_yellow_outside_eraser, "dev 0 yellow outside the shared-paper eraser radius must remain intact");
        assert!(saw_blue_at_erased_center, "post-erase sub-pixel blue marks must survive on shared paper");
    }

    #[test]
    fn per_layer_compose_and_flatten_matches_single_pass_across_live_peer_and_multi_animated_media() {
        let mut world = WorldState::new(cid(), owner(0), "Combined Dynamic".into()).unwrap();
        append_stroke(
            &mut world,
            0,
            make_brush_stroke(1, 0, 0, "Hard Round", vec![[20.0, 64.0], [180.0, 64.0]], |b| {
                b.size = 32.0;
                b.color = [0.9, 0.1, 0.1, 1.0];
            }),
        );
        let f1_hash = AssetHash::new(&"a".repeat(64)).unwrap();
        let f2_hash = AssetHash::new(&"b".repeat(64)).unwrap();
        let make_media = |id: u128, writer: u128, layer: u8, off: [f64; 2]| MediaPlacement {
            id: MediaId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(writer),
            anchor: RegionKey::default(),
            offset: off,
            width: 48.0,
            height: 48.0,
            looping: true,
            frames: vec![
                MediaFrame { hash: f1_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
                MediaFrame { hash: f2_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
            ],
            provenance: Provenance {
                source: MediaSource::Gallery { entry: SourceId::new(&hex(9)).unwrap(), room: None, game: None, chain: 0, frame: None },
                source_revision: 1,
                artifact_hash: f1_hash,
                authors: vec![Credit { profile: owner(writer), label: "Synth".into() }],
            },
            layer,
            preserve_alpha: false,
        };
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(1)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(8001)).unwrap(),
                    canvas: cid(),
                    author: owner(1),
                    device: dev(1),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::PlaceMedia { media: Box::new(make_media(901, 1, 0, [50.0, 40.0])) },
                },
            })
            .unwrap();
        let mut s_mul = make_brush_stroke(2, 1, 0, "Hard Round", vec![[50.0, 64.0], [110.0, 64.0]], |b| {
            b.size = 24.0;
            b.mode = BlendMode::Multiply;
            b.color = [0.2, 0.8, 0.9, 1.0];
        });
        s_mul.layer = 1;
        append_stroke(&mut world, 1, s_mul);
        let rev2 = world.revision + 1;
        let seq2 = world.next_sequence(dev(3)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev2,
                op: WorldOp {
                    id: OpId::new(&hex(8002)).unwrap(),
                    canvas: cid(),
                    author: owner(3),
                    device: dev(3),
                    sequence: seq2,
                    authority_epoch: 1,
                    action: Edit::PlaceMedia { media: Box::new(make_media(902, 3, 1, [70.0, 50.0])) },
                },
            })
            .unwrap();

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();

        let local_erase = make_brush_stroke(50, 1, 0, "Soft Round", vec![[60.0, 50.0], [95.0, 75.0]], |b| {
            b.size = 26.0;
            b.opacity = 0.7;
            b.erase = true;
        });
        let mut peer_stroke = make_brush_stroke(51, 3, 0, "Hard Round", vec![[75.0, 55.0], [115.0, 85.0]], |b| {
            b.size = 18.0;
            b.mode = BlendMode::Overlay;
            b.color = [0.9, 0.7, 0.1, 1.0];
        });
        peer_stroke.layer = 1;
        let mut live_tile_brush = LiveTileBrush::new(&local_erase, lod).unwrap();
        let live_raster = live_tile_brush.raster_for_tile(tile).unwrap().unwrap();
        let previews = vec![
            SharedStroke { stroke: local_erase.clone(), device: dev(1), provenance: None, visible: true, created_revision: 0, changed_revision: 0 },
            SharedStroke { stroke: peer_stroke, device: dev(3), provenance: None, visible: true, created_revision: 0, changed_revision: 0 },
        ];

        let green = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [0, 220, 40, 255].repeat(4) });
        let purple = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [180, 40, 220, 255].repeat(4) });

        for elapsed_ms in [0u64, 120] {
            let mut resolve = |frame: &MediaFrame| -> crate::Result<Option<Arc<RgbaFrame>>> {
                if frame.hash == f1_hash { Ok(Some(Arc::clone(&green))) } else { Ok(Some(Arc::clone(&purple))) }
            };
            let oracle = compose_world_tile(
                &TileComposeParams {
                    index: &index,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms,
                    previews: &previews,
                    live_brush: None,
                    live_blend: None,
                    hidden_layers: 0,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut resolve,
            )
            .unwrap();

            let mut layers_rgba = Vec::new();
            for l in 0..2u8 {
                let res = compose_world_layer_tile(
                    &LayerTileComposeParams {
                        index: &index,
                        key: LayerTileKey::new(tile, l),
                        scope_gen: 1,
                        validated_seq: 1,
                        elapsed_ms,
                        previews: &previews,
                        live_brush: if l == 0 { Some((local_erase.id, live_raster.1)) } else { None },
                        live_blend: None,
                        patch_assets: None,
                        allow_parallel_brush: false,
                        cancel: None,
                    },
                    &mut resolve,
                )
                .unwrap();
                if let Some(bytes) = res.rgba8 {
                    layers_rgba.push((LayerBlendMode::Normal, 1.0f32, bytes));
                }
            }
            let refs: Vec<(LayerBlendMode, f32, &[u8])> = layers_rgba.iter().map(|(m, o, b)| (*m, *o, b.as_slice())).collect();
            let flattened = flatten_layer_tiles_cpu(tile, &refs, false);
            let max_diff = oracle.rgba8.iter().zip(&flattened).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            assert!(max_diff <= 2, "per-layer compose + flatten diverged from oracle by {max_diff}/255 at elapsed_ms={elapsed_ms}");
        }
    }

    #[test]
    fn scope_purge_lazy_dirty_validation_large_dirty_rect_and_disk_cache_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let mut world = WorldState::new(cid(), owner(0), "Invalidation".into()).unwrap();
        append_stroke(
            &mut world,
            0,
            make_brush_stroke(1, 0, 0, "Hard Round", vec![[30.0, 30.0], [80.0, 80.0]], |b| {
                b.size = 16.0;
                b.color = [1.0, 0.0, 0.0, 1.0];
            }),
        );
        let mut index = WorldSceneIndex::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), Some(tmp.path().to_path_buf()));
        let scope1 = ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None);
        mgr.set_scope(scope1, Arc::new(index.clone()));

        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 72, None).unwrap();
        let t_local = TileKey::new(lod, 0, 0).unwrap();
        let t_far = TileKey::new(lod, 5, 5).unwrap();
        let k_local = LayerTileKey::new(t_local, 0);
        let k_far = LayerTileKey::new(t_far, 0);
        mgr.render_static_layer_tile_blocking(k_local, 0, &mut |_| Ok(None)).unwrap();
        mgr.render_static_layer_tile_blocking(k_far, 0, &mut |_| Ok(None)).unwrap();

        let new_stroke = make_brush_stroke(2, 0, 0, "Hard Round", vec![[40.0, 40.0], [90.0, 40.0]], |b| {
            b.size = 12.0;
            b.color = [0.0, 0.0, 1.0, 1.0];
        });
        let op = AcceptedOp {
            revision: 2,
            op: WorldOp {
                id: OpId::new(&hex(20_002)).unwrap(),
                canvas: cid(),
                author: owner(0),
                device: dev(0),
                sequence: 2,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: new_stroke },
            },
        };
        let delta = index.apply_accepted(&op).unwrap();
        assert!(delta.affects_layer(0));
        assert!(!delta.affects_layer(1));
        mgr.update_scene(Arc::new(index.clone()), &delta);
        assert!(mgr.get_valid_layer_tile(k_local).is_none(), "intersecting tile must invalidate");
        assert!(mgr.get_valid_layer_tile(k_far).is_some(), "unaffected tile must remain valid");
        assert!(mgr.stats().preserved_tiles_validated >= 1);

        let giant_rect = WorldRect::new(
            -100_000 * coordinates::local_unit(0).unwrap(),
            -100_000 * coordinates::local_unit(0).unwrap(),
            500 * coordinates::local_unit(0).unwrap(),
            500 * coordinates::local_unit(0).unwrap(),
        );
        let k_outside = LayerTileKey::new(TileKey::new(lod, 10, 10).unwrap(), 0);
        mgr.render_static_layer_tile_blocking(k_outside, 0, &mut |_| Ok(None)).unwrap();
        mgr.update_scene(Arc::new(index.clone()), &SceneDirtyDelta::from_rect(0, giant_rect));
        assert!(mgr.get_valid_layer_tile(k_outside).is_some(), "tile outside giant dirty rect must survive");

        let scope2 = ScopeKey::new(2, "https://b.invalid", owner(1).as_str(), dev(1).as_str(), cid(), None);
        mgr.set_scope(scope2, Arc::new(index.clone()));
        assert_eq!(mgr.stats().cpu_cache_tiles, 0);

        mgr.render_static_layer_tile_blocking(k_local, 0, &mut |_| Ok(None)).unwrap();
        let disk_files: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().map(|e| e.path()).collect();
        assert!(!disk_files.is_empty(), "disk tile cache should write compressed KLTIL01 .ktile");
        for path in disk_files {
            std::fs::write(&path, b"CORRUPT_GARBAGE_BYTES").unwrap();
        }
        let mut mgr2 = WorldTileManager::new(TileBudget::conservative(), Some(tmp.path().to_path_buf()));
        let scope3 = ScopeKey::new(3, "https://b.invalid", owner(1).as_str(), dev(1).as_str(), cid(), None);
        mgr2.set_scope(scope3, Arc::new(index));
        let recomputed = mgr2.render_static_layer_tile_blocking(k_local, 0, &mut |_| Ok(None)).unwrap();
        assert_eq!(recomputed.rgba8.unwrap().len(), (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize);

        let mut mgr3 = WorldTileManager::new(TileBudget::conservative(), None);
        let scope4 = ScopeKey::new(4, "https://b.invalid", owner(1).as_str(), dev(1).as_str(), cid(), None);
        let idx3 = Arc::new(WorldSceneIndex::new(&world).unwrap());
        mgr3.set_scope(scope4, idx3);
        let view_a = photocraft_scene::Viewport { camera: coordinates::home(cid()), width: 512, height: 512 };
        let view_b = photocraft_scene::Viewport { camera: coordinates::pan(&coordinates::home(cid()), [4000.0, 4000.0]).unwrap(), width: 512, height: 512 };
        let lod = photocraft_scene::spatial::select_target_lod(&view_a, 1.0, 48, None).unwrap();
        let vis_a = photocraft_scene::spatial::visible_tiles(&view_a, lod, 48).unwrap();
        let vis_b = photocraft_scene::spatial::visible_tiles(&view_b, lod, 48).unwrap();
        let empty_set = BTreeSet::new();
        let miss_a: Vec<LayerTileKey> = vis_a.iter().map(|&t| LayerTileKey::new(t, 0)).collect();
        let miss_b: Vec<LayerTileKey> = vis_b.iter().map(|&t| LayerTileKey::new(t, 0)).collect();
        mgr3.schedule_view_layers(&ScheduleViewRequest {
            view: &view_a,
            target_lod: lod,
            active_layer: 0,
            visible_layer_mask: u8::MAX,
            visible_tiles: &vis_a,
            gpu_satisfied: &empty_set,
            missing_no_fallback: &miss_a,
            stale_same_lod: &empty_set,
            allow_prefetch: true,
        });
        mgr3.schedule_view_layers(&ScheduleViewRequest {
            view: &view_b,
            target_lod: lod,
            active_layer: 0,
            visible_layer_mask: u8::MAX,
            visible_tiles: &vis_b,
            gpu_satisfied: &empty_set,
            missing_no_fallback: &miss_b,
            stale_same_lod: &empty_set,
            allow_prefetch: true,
        });
        mgr3.schedule_view_layers(&ScheduleViewRequest {
            view: &view_a,
            target_lod: lod,
            active_layer: 0,
            visible_layer_mask: u8::MAX,
            visible_tiles: &vis_a,
            gpu_satisfied: &empty_set,
            missing_no_fallback: &miss_a,
            stale_same_lod: &empty_set,
            allow_prefetch: true,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = mgr3.poll_completed();
            if vis_a.iter().all(|&t| mgr3.is_layer_tile_ready(LayerTileKey::new(t, 0))) {
                break;
            }
            mgr3.schedule_view_layers(&ScheduleViewRequest {
                view: &view_a,
                target_lod: lod,
                active_layer: 0,
                visible_layer_mask: u8::MAX,
                visible_tiles: &vis_a,
                gpu_satisfied: &empty_set,
                missing_no_fallback: &[],
                stale_same_lod: &empty_set,
                allow_prefetch: true,
            });
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(vis_a.iter().all(|&t| mgr3.is_layer_tile_ready(LayerTileKey::new(t, 0))), "cancelled tiles must re-enqueue and settle on pan-back");
    }

    #[test]
    fn async_dynamic_layer_tiles_preserve_ordering_coalesce_and_fence_stale_results() {
        let mut world = WorldState::new(cid(), owner(0), "Async Anim Media".into()).unwrap();
        let mut frames_map = std::collections::BTreeMap::new();
        let make_frame = |id: u128, rgba: [u8; 4], dur: u32, map: &mut std::collections::BTreeMap<AssetHash, Arc<RgbaFrame>>| -> MediaFrame {
            let h = AssetHash::new(&format!("{id:064x}")).unwrap();
            let mut buf = Vec::with_capacity(32 * 32 * 4);
            for _ in 0..(32 * 32) {
                buf.extend_from_slice(&rgba);
            }
            map.insert(h, Arc::new(RgbaFrame { width: 32, height: 32, rgba: buf }));
            MediaFrame { hash: h, byte_len: 256, width: 32, height: 32, duration_ms: dur }
        };

        let f0a = make_frame(1001, [240, 30, 30, 255], 100, &mut frames_map);
        let f0b = make_frame(1002, [30, 220, 40, 255], 100, &mut frames_map);
        let f1a = make_frame(2001, [30, 60, 240, 180], 250, &mut frames_map);
        let f1b = make_frame(2002, [240, 210, 20, 180], 250, &mut frames_map);

        for (idx, (writer, offset, frames)) in [(0u128, [-20.0, -20.0], vec![f0a, f0b]), (1u128, [-5.0, -5.0], vec![f1a, f1b])].into_iter().enumerate() {
            let rev = world.revision + 1;
            let seq = world.next_sequence(dev(writer)).unwrap();
            let mid = MediaId::new(&hex(700 + idx as u128)).unwrap();
            let placement = MediaPlacement {
                id: mid,
                canvas: cid(),
                owner: owner(writer),
                anchor: RegionKey::default(),
                offset,
                width: 60.0,
                height: 60.0,
                frames,
                looping: true,
                provenance: Provenance {
                    source: MediaSource::Canvas { canvas: CanvasId::new(&hex(99)).unwrap(), media: mid },
                    source_revision: 1,
                    artifact_hash: AssetHash::new(&format!("{:064x}", 900 + idx as u128)).unwrap(),
                    authors: vec![Credit { profile: owner(writer), label: format!("A{writer}") }],
                },
                layer: 0,
                preserve_alpha: false,
            };
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex(30_000 + u128::from(rev))).unwrap(),
                        canvas: cid(),
                        author: owner(writer),
                        device: dev(writer),
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::PlaceMedia { media: Box::new(placement) },
                    },
                })
                .unwrap();
        }
        let mut erase_s = make_brush_stroke(50, 0, 0, "Hard Round", vec![[-15.0, 0.0], [35.0, 0.0]], |b| b.size = 14.0);
        erase_s.erase = true;
        append_stroke(&mut world, 0, erase_s);
        let mul_s = make_brush_stroke(51, 1, 0, "Soft Round", vec![[-10.0, -10.0], [30.0, 30.0]], |b| {
            b.size = 18.0;
            b.color = [0.2, 0.7, 0.9, 0.8];
            b.mode = BlendMode::Multiply;
        });
        append_stroke(&mut world, 1, mul_s);

        let peer_preview = SharedStroke {
            stroke: make_brush_stroke(99, 2, 0, "Hard Round", vec![[-10.0, 15.0], [35.0, 15.0]], |b| {
                b.size = 10.0;
                b.color = [0.9, 0.1, 0.8, 0.9];
            }),
            device: dev(2),
            provenance: None,
            visible: true,
            created_revision: 0,
            changed_revision: 0,
        };

        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let scope = ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None);
        mgr.set_scope(scope, Arc::clone(&index));
        for (h, f) in &frames_map {
            mgr.register_media_frame(*h, Arc::clone(f));
        }

        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let active = BTreeSet::from([lkey]);
        mgr.schedule_dynamic_layer_tiles(active.clone(), &[(lkey, 111, 0)], std::slice::from_ref(&peer_preview));
        mgr.schedule_dynamic_layer_tiles(active.clone(), &[(lkey, 222, 150)], std::slice::from_ref(&peer_preview));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = mgr.poll_completed();
            if mgr.get_valid_dynamic_layer_tile(lkey, 222).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let async_tile = mgr.get_valid_dynamic_layer_tile(lkey, 222).expect("async dynamic layer tile must settle for sig 222");

        let expected = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &index,
                key: lkey,
                scope_gen: mgr.scope_gen(),
                validated_seq: mgr.layer_edit_seq(0),
                elapsed_ms: 150,
                previews: std::slice::from_ref(&peer_preview),
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |mf| Ok(frames_map.get(&mf.hash).cloned()),
        )
        .unwrap();
        assert_eq!(async_tile.rgba8.as_deref(), expected.rgba8.as_ref(), "async dynamic layer tile must match exact per-layer composition");

        // Dirty edit on Layer 1 must NOT invalidate Layer 0's dynamic tile!
        mgr.update_scene(Arc::clone(&index), &SceneDirtyDelta::from_rect(1, tile.physical_rect()));
        assert!(mgr.get_valid_dynamic_layer_tile(lkey, 222).is_some(), "Layer 1 edit must not fence Layer 0 dynamic tile");

        // Dirty edit on Layer 0 DOES fence Layer 0's dynamic tile!
        mgr.update_scene(Arc::clone(&index), &SceneDirtyDelta::from_rect(0, tile.physical_rect()));
        assert!(mgr.get_valid_dynamic_layer_tile(lkey, 222).is_none(), "Layer 0 dirty edit must fence prior dynamic tile");
        assert!(mgr.get_any_valid_dynamic_layer_tile(lkey).is_none());

        mgr.schedule_dynamic_layer_tiles(active, &[(lkey, 333, 300)], &[]);
        mgr.set_scope(ScopeKey::new(2, "https://b.invalid", owner(1).as_str(), dev(1).as_str(), cid(), None), index);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = mgr.poll_completed();
        assert!(mgr.get_valid_dynamic_layer_tile(lkey, 333).is_none(), "scope switch must drop in-flight dynamic results");
        assert_eq!(mgr.stats().dynamic_tile_cache_bytes, 0);
    }

    #[test]
    fn live_layer_draw_is_frame0_exact_across_normal_erase_multiply_behind_and_alpha_lock() {
        let mut world = WorldState::new(cid(), owner(0), "Frame0 Live Layer".into()).unwrap();
        append_stroke(
            &mut world,
            1,
            make_brush_stroke(1, 1, 0, "Hard Round", vec![[10.0, 40.0], [110.0, 40.0]], |b| {
                b.size = 22.0;
                b.color = [0.90, 0.15, 0.15, 1.0];
            }),
        );
        for i in 0..20_u128 {
            let y = 15.0 + (i % 10) as f64 * 8.0;
            append_stroke(
                &mut world,
                5,
                make_brush_stroke(100 + i, 5, 0, "Hard Round", vec![[30.0, y], [90.0, y + 6.0]], |b| {
                    b.size = 16.0;
                    b.color = [0.10, 0.25, 0.90, 1.0];
                }),
            );
        }

        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let scope = ScopeKey::new(1, "https://frame0.invalid", owner(1).as_str(), dev(1).as_str(), cid(), None);
        mgr.set_scope(scope, Arc::clone(&index));
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);

        mgr.render_static_layer_tile_blocking(lkey, 0, &mut |_| Ok(None)).unwrap();

        let cases = [
            make_brush_stroke(500, 1, 0, "Hard Round", vec![[20.0, 20.0], [100.0, 80.0]], |b| {
                b.size = 26.0;
                b.color = [0.10, 0.85, 0.20, 1.0];
            }),
            make_brush_stroke(501, 1, 0, "Hard Round", vec![[10.0, 40.0], [110.0, 40.0]], |b| {
                b.size = 34.0;
                b.erase = true;
            }),
            make_brush_stroke(502, 1, 0, "Hard Round", vec![[25.0, 30.0], [95.0, 70.0]], |b| {
                b.size = 24.0;
                b.mode = BlendMode::Multiply;
                b.color = [0.2, 0.8, 0.9, 1.0];
            }),
            make_brush_stroke(503, 1, 0, "Hard Round", vec![[20.0, 35.0], [100.0, 65.0]], |b| {
                b.size = 26.0;
                b.behind = true;
                b.color = [0.95, 0.85, 0.1, 1.0];
            }),
            {
                let mut s = make_brush_stroke(504, 1, 0, "Hard Round", vec![[20.0, 35.0], [100.0, 65.0]], |b| {
                    b.size = 26.0;
                    b.color = [0.1, 0.9, 0.8, 1.0];
                });
                s.preserve_alpha = true;
                s
            },
        ];

        for live_stroke in cases {
            let preview =
                SharedStroke { stroke: live_stroke.clone(), device: dev(1), provenance: None, visible: true, created_revision: 999, changed_revision: 999 };
            let mut lb = LiveTileBrush::new(&live_stroke, tile.lod).unwrap();
            lb.prepare_tiles(&[tile]).unwrap();
            let (_, raster) = lb.get_prepared_tile(tile).unwrap();

            let live_res = mgr
                .render_live_layer_tiles_nonblocking(
                    0,
                    &[(tile, 0, false, Some((live_stroke.id, raster)))],
                    live_stroke.id,
                    0,
                    std::slice::from_ref(&preview),
                    &mut |_| Ok(None),
                )
                .unwrap();
            assert!(!live_res[0].1.used_stale_base);
            let live_bytes = live_res[0].1.rgba8.as_ref().expect("non-empty live layer result");

            let expected = compose_world_layer_tile(
                &LayerTileComposeParams {
                    index: &index,
                    key: lkey,
                    scope_gen: mgr.scope_gen(),
                    validated_seq: mgr.layer_edit_seq(0),
                    elapsed_ms: 0,
                    previews: &[preview],
                    live_brush: Some((live_stroke.id, raster)),
                    live_blend: None,
                    patch_assets: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                &mut |_| Ok(None),
            )
            .unwrap()
            .rgba8
            .unwrap();

            let max_diff = live_bytes.iter().zip(&expected).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
            assert!(max_diff <= 2, "Frame-0 live layer draw diverged from exact compose_world_layer_tile by {max_diff}/255");
        }
    }
}

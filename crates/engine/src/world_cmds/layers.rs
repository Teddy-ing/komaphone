//! Shared-canvas 8-layer management, raster patch commit, and bounded Paint Bucket commands.
use std::sync::Arc;

use base64::Engine;
use photocraft_scene::Srgba;
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::patch::{MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, RasterPatch};
use photocraft_scene::shared::{LAYER_COUNT, LayerBlendMode};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CommandSpec, Edit, Result, Session, active, check_layer_writable, edit, error, identity, navigation, opened, parse, spec};
use crate::world_flood_fill::sha256_asset_hash;
use crate::world_tiles::decode_patch_asset_png;

const MAX_PATCH_B64_LEN: usize = (MAX_PATCH_RGBA_BYTES as usize).div_ceil(3) * 4;
const MAX_PATCH_REQUEST_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetActiveLayer {
    layer: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLayerHidden {
    layer: u8,
    hidden: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateLayer {
    layer: u8,
    name: Option<String>,
    opacity: Option<f32>,
    locked: Option<bool>,
    blend_mode: Option<LayerBlendMode>,
    lock_alpha: Option<bool>,
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderFull {
    order: [u8; LAYER_COUNT],
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReorderStep {
    layer: u8,
    direction: String,
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ReorderParams {
    Full(ReorderFull),
    Step(ReorderStep),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchBlobInput {
    hash: AssetHash,
    png_b64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddPatchParams {
    patch: RasterPatch,
    blobs: Vec<PatchBlobInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct PaintBucketParams {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale: Option<f64>,
    pub(crate) color: Option<Srgba>,
    pub(crate) tolerance: Option<u8>,
    pub(crate) expand: Option<u8>,
    pub(crate) anti_alias: Option<bool>,
    pub(crate) sample_all_layers: Option<bool>,
    pub(crate) layer: Option<u8>,
}

fn parse_add_patch(value: &Value) -> Result<AddPatchParams> {
    let mut stack = vec![(value, 0usize)];
    let mut count = 0usize;
    let mut bytes = 0usize;
    while let Some((v, depth)) = stack.pop() {
        count = count.saturating_add(1);
        if depth > 16 || count > 256 || bytes > MAX_PATCH_REQUEST_BYTES {
            return Err(error("Patch command exceeds its bounded parameter budget"));
        }
        match v {
            Value::String(s) => {
                if s.len() > MAX_PATCH_B64_LEN {
                    return Err(error("Patch blob base64 payload exceeds the maximum patch limit"));
                }
                bytes = bytes.saturating_add(s.len());
            }
            Value::Array(a) => {
                if a.len() > 8 {
                    return Err(error("Patch parameter array is too long"));
                }
                stack.extend(a.iter().map(|v| (v, depth + 1)));
            }
            Value::Object(o) => {
                if o.len() > 24 {
                    return Err(error("Too many patch parameter fields"));
                }
                for (key, v) in o {
                    bytes = bytes.saturating_add(key.len());
                    stack.push((v, depth + 1));
                }
            }
            _ => {}
        }
    }
    AddPatchParams::deserialize(value).map_err(|e| error(format!("Invalid patch parameters: {e}")))
}

fn validate_order_permutation(order: &[u8; LAYER_COUNT]) -> Result<()> {
    let mut seen = 0u8;
    for &id in order {
        if usize::from(id) >= LAYER_COUNT {
            return Err(error("Layer order contains an out-of-range layer index"));
        }
        let bit = 1u8 << id;
        if (seen & bit) != 0 {
            return Err(error("Layer order must list every layer 0..7 exactly once"));
        }
        seen |= bit;
    }
    if seen != u8::MAX {
        return Err(error("Layer order must list every layer 0..7 exactly once"));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn clip_mask_to_layer_alpha(
    bbox: [u32; 4],
    mask_gray8: &[u8],
    width: u32,
    height: u32,
    layer_rgba: &[u8],
    capture_w: u32,
) -> Option<([u32; 4], Vec<u8>, u32, u32)> {
    let w = width as usize;
    let h = height as usize;
    let cap_w = capture_w as usize;
    let total = w.checked_mul(h)?;
    if mask_gray8.len() != total {
        return None;
    }
    let mut clipped = vec![0u8; total];
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for my in 0..h {
        let gy = (bbox[1] as usize).checked_add(my)?;
        let row_dst = my.checked_mul(w)?;
        let cap_row = gy.checked_mul(cap_w)?;
        for mx in 0..w {
            let idx = row_dst.checked_add(mx)?;
            let m = mask_gray8.get(idx).copied().unwrap_or(0);
            if m == 0 {
                continue;
            }
            let gx = (bbox[0] as usize).checked_add(mx)?;
            let alpha_off = cap_row.checked_add(gx)?.checked_mul(4)?.checked_add(3)?;
            let layer_a = layer_rgba.get(alpha_off).copied().unwrap_or(0);
            let out = ((u16::from(m) * u16::from(layer_a) + 127) / 255) as u8;
            if out > 0 {
                if let Some(slot) = clipped.get_mut(idx) {
                    *slot = out;
                }
                min_x = min_x.min(mx);
                min_y = min_y.min(my);
                max_x = max_x.max(mx + 1);
                max_y = max_y.max(my + 1);
            }
        }
    }
    if min_x >= max_x || min_y >= max_y {
        return None;
    }
    let out_w = u32::try_from(max_x - min_x).ok()?;
    let out_h = u32::try_from(max_y - min_y).ok()?;
    let mut cropped = Vec::with_capacity((out_w as usize).checked_mul(out_h as usize)?);
    for my in min_y..max_y {
        let row = my.checked_mul(w)?;
        let slice = clipped.get(row + min_x..row + max_x)?;
        cropped.extend_from_slice(slice);
    }
    let out_bbox = [
        bbox[0].checked_add(u32::try_from(min_x).ok()?)?,
        bbox[1].checked_add(u32::try_from(min_y).ok()?)?,
        bbox[0].checked_add(u32::try_from(max_x).ok()?)?,
        bbox[1].checked_add(u32::try_from(max_y).ok()?)?,
    ];
    Some((out_bbox, cropped, out_w, out_h))
}

fn run_paint_bucket(s: &mut Session, p: PaintBucketParams) -> Result<Value> {
    let prepared_index = s.worlds.active.as_ref().and_then(|active_canvas| s.worlds.prepared_index_for(&active_canvas.display));
    run_paint_bucket_with_index(s, p, prepared_index)
}

pub(crate) fn run_paint_bucket_with_index(
    s: &mut Session,
    p: PaintBucketParams,
    prepared_index: Option<Arc<crate::world_tiles::WorldSceneIndex>>,
) -> Result<Value> {
    if p.width == 0 || p.height == 0 || p.width > MAX_PATCH_SIDE || p.height > MAX_PATCH_SIDE {
        return Err(error("Paint bucket viewport must be between 1 and 2048 pixels"));
    }
    if p.x >= p.width || p.y >= p.height {
        return Err(error("Paint bucket seed point is outside the viewport"));
    }
    let scale = p.scale.unwrap_or(1.0);
    if !scale.is_finite() || scale <= 0.0 || scale > 1.0 {
        return Err(error("Paint bucket scale must be between 0.0 and 1.0"));
    }
    let sample_all_layers = p.sample_all_layers.unwrap_or(false);
    let expand = p.expand.unwrap_or_else(|| crate::world_flood_fill::FloodFillOptions::default_expand(sample_all_layers));
    if expand > 2 {
        return Err(error("Paint bucket expand must be between 0 and 2 pixels"));
    }
    let color = p.color.unwrap_or(Srgba { rgba: [0.0, 0.0, 0.0, 1.0] });
    if color.rgba.iter().any(|n| !n.is_finite() || !(0.0..=1.0).contains(n)) {
        return Err(error("Invalid paint bucket fill color"));
    }
    let active_canvas = active(s)?;
    if active_canvas.viewer.review.as_ref().is_some_and(|r| r.interval.is_some()) {
        return Err(error("Exit catch-up playback before editing the current canvas"));
    }
    let layer = p.layer.unwrap_or(active_canvas.viewer.active_layer);
    check_layer_writable(s, layer)?;

    #[cfg(not(target_arch = "wasm32"))]
    {
        let canvas = active(s)?.info.canvas;
        let profile = identity(s)?.0;
        let display = Arc::clone(&active(s)?.display);
        let lock_alpha = display.layers.get(usize::from(layer)).is_some_and(|meta| meta.lock_alpha);
        let raw_camera = active(s)?.viewer.camera.clone();
        let camera = if (scale - 1.0).abs() <= f64::EPSILON {
            raw_camera
        } else {
            let center = photocraft_scene::coordinates::center(&raw_camera).map_err(error)?;
            if raw_camera.region.depth == 0 && raw_camera.zoom * scale < photocraft_scene::coordinates::MIN_ROOT_ZOOM {
                return Err(error("Zoom in slightly before using Paint Bucket at minimum zoom on a wide window"));
            }
            photocraft_scene::coordinates::target(canvas, center, raw_camera.region.depth, raw_camera.zoom * scale).map_err(error)?
        };
        let hidden_layers = active(s)?.viewer.hidden_layers;
        let view = photocraft_scene::Viewport { camera, width: p.width, height: p.height };
        let (layer_mask, opaque_paper, apply_layer_opacity) = if sample_all_layers { (!hidden_layers, true, true) } else { (1u8 << layer, false, false) };

        let (rgba, layer_rgba) = {
            let mut renderer = match prepared_index {
                Some(index) if index.world().canvas == canvas => crate::world_media::WorldRenderer::from_index(index),
                _ => crate::world_media::WorldRenderer::new(&display)?,
            };
            let mut resolve = |frame: &photocraft_scene::shared::media::MediaFrame| -> Result<Vec<u8>> {
                if let Some(bytes) = s.worlds.assets.bytes(frame)? {
                    return Ok((*bytes).clone());
                }
                if let Some(bytes) = s.world_cached_patch_blob(canvas, frame.hash) {
                    return Ok((*bytes).clone());
                }
                Err(error("Wait for visible canvas media and patches to finish loading before filling"))
            };
            let rgba = renderer.render_capture_rgba(&view, 0, layer_mask, opaque_paper, apply_layer_opacity, &mut resolve)?;
            let layer_rgba =
                if lock_alpha && sample_all_layers { Some(renderer.render_capture_rgba(&view, 0, 1u8 << layer, false, false, &mut resolve)?) } else { None };
            (rgba, layer_rgba)
        };
        if lock_alpha {
            let alpha_src = layer_rgba.as_deref().unwrap_or(&rgba);
            let seed_alpha = (p.y as usize)
                .checked_mul(p.width as usize)
                .and_then(|n| n.checked_add(p.x as usize))
                .and_then(|n| n.checked_mul(4))
                .and_then(|n| n.checked_add(3))
                .and_then(|off| alpha_src.get(off).copied())
                .unwrap_or(0);
            if seed_alpha == 0 {
                return Err(error("Transparent pixels are locked on this layer"));
            }
        }

        let options = crate::world_flood_fill::FloodFillOptions {
            tolerance: p.tolerance.unwrap_or(32),
            anti_alias: p.anti_alias.unwrap_or(true),
            expand,
            sample_all_layers,
        };
        match crate::world_flood_fill::flood_fill_rgba8(&rgba, p.width, p.height, p.x, p.y, options)? {
            crate::world_flood_fill::FloodFillOutcome::Unclosed => Err(error("Area isn't closed on screen")),
            crate::world_flood_fill::FloodFillOutcome::Empty => Ok(json!({"filled": false})),
            crate::world_flood_fill::FloodFillOutcome::Filled { bbox, mask_gray8, width, height } => {
                let (bbox, mask_gray8, width, height) = if lock_alpha {
                    let alpha_src = layer_rgba.as_deref().unwrap_or(&rgba);
                    let Some(clipped) = clip_mask_to_layer_alpha(bbox, &mask_gray8, width, height, alpha_src, p.width) else {
                        return Ok(json!({"filled": false}));
                    };
                    clipped
                } else {
                    (bbox, mask_gray8, width, height)
                };
                let patch_id = crate::worlds::new_patch_id()?;
                let (mut patch, blobs) = crate::world_flood_fill::build_fill_patch(patch_id, canvas, profile, layer, color, &view, [0, 0], bbox, &mask_gray8)?;
                if lock_alpha {
                    patch.preserve_alpha = true;
                }
                s.worlds.tour_playback = None;
                s.world_add_patch(canvas, patch, blobs)?;
                Ok(json!({"filled": true, "pending": true, "saved": false, "patch": patch_id, "bbox": bbox, "width": width, "height": height}))
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (expand, color, layer, prepared_index);
        Err(error("Shared canvas paint bucket requires the native app"))
    }
}

pub(super) fn specs() -> Vec<CommandSpec> {
    vec![
        spec("komaphone.world.setActiveLayer", "Select active shared canvas layer", r#"{"layer":integer(0..7)}"#, opened, |s, p| {
            let p: SetActiveLayer = parse(p)?;
            if usize::from(p.layer) >= LAYER_COUNT {
                return Err(error("Layer index must be between 0 and 7"));
            }
            let mut viewer = active(s)?.viewer.clone();
            viewer.active_layer = p.layer;
            navigation::save(s, viewer)?;
            Ok(json!({"active_layer": p.layer, "pending": true, "saved": false}))
        }),
        spec("komaphone.world.setLayerHidden", "Toggle personal layer visibility", r#"{"layer":integer(0..7),"hidden":bool}"#, opened, |s, p| {
            let p: SetLayerHidden = parse(p)?;
            if usize::from(p.layer) >= LAYER_COUNT {
                return Err(error("Layer index must be between 0 and 7"));
            }
            let mut viewer = active(s)?.viewer.clone();
            let bit = 1u8 << p.layer;
            if p.hidden {
                viewer.hidden_layers |= bit;
            } else {
                viewer.hidden_layers &= !bit;
            }
            let hidden_layers = viewer.hidden_layers;
            navigation::save(s, viewer)?;
            Ok(json!({"layer": p.layer, "hidden": p.hidden, "hidden_layers": hidden_layers, "pending": true, "saved": false}))
        }),
        spec(
            "komaphone.world.updateLayer",
            "Update shared canvas layer metadata",
            r#"{"layer":integer(0..7),"name":string?,"opacity":number(0..1)?,"locked":bool?,"blend_mode":string?,"lock_alpha":bool?,"expected_revision":integer?}"#,
            opened,
            |s, p| {
                let p: UpdateLayer = parse(p)?;
                let active_canvas = active(s)?;
                let current = active_canvas.display.layers.get(usize::from(p.layer)).ok_or_else(|| error("Layer index must be between 0 and 7"))?.clone();
                let name = p.name.unwrap_or(current.name);
                let opacity = p.opacity.unwrap_or(current.opacity);
                let locked = p.locked.unwrap_or(current.locked);
                let blend_mode = p.blend_mode.unwrap_or(current.blend_mode);
                let lock_alpha = p.lock_alpha.unwrap_or(current.lock_alpha);
                photocraft_scene::validate_name(&name).map_err(error)?;
                if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
                    return Err(error("Layer opacity must be between 0.0 and 1.0"));
                }
                let expected_revision = p.expected_revision.unwrap_or(active_canvas.display.layers_revision);
                edit(s, Edit::UpdateLayer { layer: p.layer, name, opacity, locked, blend_mode, lock_alpha, expected_revision })
            },
        ),
        spec(
            "komaphone.world.reorderLayers",
            "Reorder shared canvas layer stack",
            r#"{"order":[0..7;8],"expected_revision":integer?}|{"layer":integer(0..7),"direction":"up|down","expected_revision":integer?}"#,
            opened,
            |s, p| {
                let p: ReorderParams = parse(p)?;
                let active_canvas = active(s)?;
                let (order, expected_revision) = match p {
                    ReorderParams::Full(full) => {
                        validate_order_permutation(&full.order)?;
                        (full.order, full.expected_revision.unwrap_or(active_canvas.display.layers_revision))
                    }
                    ReorderParams::Step(step) => {
                        if usize::from(step.layer) >= LAYER_COUNT {
                            return Err(error("Layer index must be between 0 and 7"));
                        }
                        let mut order = active_canvas.display.layer_order;
                        let pos = order.iter().position(|&id| id == step.layer).ok_or_else(|| error("Layer was not found in stack order"))?;
                        match step.direction.as_str() {
                            "up" => {
                                if pos + 1 >= LAYER_COUNT {
                                    return Err(error("Layer is already at the top"));
                                }
                                order.swap(pos, pos + 1);
                            }
                            "down" => {
                                if pos == 0 {
                                    return Err(error("Layer is already at the bottom"));
                                }
                                order.swap(pos - 1, pos);
                            }
                            _ => return Err(error("Direction must be \"up\" or \"down\"")),
                        }
                        (order, step.expected_revision.unwrap_or(active_canvas.display.layers_revision))
                    }
                };
                edit(s, Edit::ReorderLayers { order, expected_revision })
            },
        ),
        spec(
            "komaphone.world.addPatch",
            "Commit a raster patch on the shared canvas",
            r#"{"patch":raster_patch,"blobs":[{"hash":sha256,"png_b64":base64_png}]}"#,
            opened,
            |s, p| {
                let explicit_preserve_alpha = p.get("patch").and_then(|patch| patch.get("preserve_alpha")).and_then(Value::as_bool);
                let mut p = parse_add_patch(p)?;
                let canvas = active(s)?.info.canvas;
                let profile = identity(s)?.0;
                if p.patch.canvas != canvas {
                    return Err(error("Patch belongs to another canvas"));
                }
                if p.patch.owner != profile {
                    return Err(error("Patch owner does not match the active profile"));
                }
                p.patch.validate().map_err(error)?;
                check_layer_writable(s, p.patch.layer)?;
                let lock_alpha = active(s)?.display.layers.get(usize::from(p.patch.layer)).is_some_and(|meta| meta.lock_alpha);
                if lock_alpha {
                    if explicit_preserve_alpha == Some(false) {
                        return Err(error("Transparent pixels are locked on this layer"));
                    }
                    p.patch.preserve_alpha = true;
                }

                let expected = p.patch.typed_assets();
                if p.blobs.len() != expected.len() {
                    return Err(error("Patch payload must supply every referenced PNG blob"));
                }
                let mut decoded = Vec::with_capacity(p.blobs.len());
                let mut matched = vec![false; expected.len()];
                for blob in p.blobs {
                    let pos = expected.iter().position(|(h, _, _)| *h == blob.hash).ok_or_else(|| error("Patch blob hash is not referenced by the patch"))?;
                    if matched.get(pos).copied().unwrap_or(true) {
                        return Err(error("Duplicate patch blob hash"));
                    }
                    let (_, expected_len, role) = expected[pos];
                    let bytes = base64::engine::general_purpose::STANDARD.decode(blob.png_b64.as_bytes()).map_err(|_| error("Invalid patch PNG base64"))?;
                    if bytes.len() as u64 != expected_len {
                        return Err(error("Patch blob length does not match its patch descriptor"));
                    }
                    if sha256_asset_hash(&bytes)? != blob.hash {
                        return Err(error("Patch blob SHA-256 does not match its patch descriptor"));
                    }
                    decode_patch_asset_png(&bytes, p.patch.pixel_w, p.patch.pixel_h, role)?;
                    if let Some(slot) = matched.get_mut(pos) {
                        *slot = true;
                    }
                    decoded.push((blob.hash, bytes));
                }
                let patch_id = p.patch.id;
                s.worlds.tour_playback = None;
                s.world_add_patch(canvas, p.patch, decoded)?;
                Ok(json!({"pending": true, "saved": false, "patch": patch_id}))
            },
        ),
        spec(
            "komaphone.world.paintBucket",
            "Flood fill a closed screen area on the shared canvas",
            r#"{"x":u32,"y":u32,"width":u32,"height":u32,"scale":number(0..=1)?,"color":srgba?,"tolerance":u8?,"expand":u8?,"antiAlias":bool?,"sampleAllLayers":bool?,"layer":u8?}"#,
            opened,
            |s, p| {
                let p: PaintBucketParams = parse(p)?;
                run_paint_bucket(s, p)
            },
        ),
    ]
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::world_tiles::WorldSceneIndex;
    use crate::worlds::{Account, Canvas, Viewer};
    use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState};
    use photocraft_scene::world_protocol as wire;
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Stroke, StrokeId};

    fn test_session(root: &std::path::Path, world: Arc<WorldState>, canvas: CanvasId, owner: OwnerId, dev: DeviceId) -> Session {
        let mut session = Session::new();
        let init = session.enable_worlds(root.join("world.db"), Default::default());
        assert!(init.is_ok(), "enable_worlds failed in test_session: {:?}", init.err());
        session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:1".into(), profile: owner, device: dev });
        session.worlds.selected = Some(canvas);
        session.worlds.active = Some(Canvas {
            info: wire::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                import_origin: None,
                initial_name: world.name.clone(),
                revision: world.revision,
                epoch: 1,
                updated_ms: 0,
            },
            canonical: world.clone(),
            display: world,
            pending: 0,
            viewer: Viewer { camera: photocraft_scene::coordinates::home(canvas), bookmarks: vec![], review: None, hidden_layers: 0, active_layer: 0 },
            notice: None,
        });
        session
    }

    #[test]
    fn paint_bucket_default_tolerance_is_32_and_reuses_prepared_world_index() {
        let root = tempfile::tempdir().unwrap();
        let canvas = CanvasId::new("000000000000000000000000000003b0").unwrap();
        let owner = OwnerId::new("000000000000000000000000000003b1").unwrap();
        let dev = DeviceId::new("000000000000000000000000000003b2").unwrap();

        // 1. Default tolerance is 32: a closed black square split vertically by a diff=30 barrier
        //    is crossed when tolerance=None (defaults to 32) and stopped when tolerance=Some(24).
        let mut world = WorldState::new(canvas, owner, "Tolerance32".into()).unwrap();
        let outer = Stroke {
            id: StrokeId::new("000000000000000000000000000003b3").unwrap(),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[-40.0, -40.0], [40.0, -40.0], [40.0, 40.0], [-40.0, 40.0], [-40.0, -40.0]],
            width: 8.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            layer: 0,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        let barrier = Stroke {
            id: StrokeId::new("000000000000000000000000000003b4").unwrap(),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, -40.0], [0.0, 40.0]],
            width: 8.0,
            // Channel diff from white (255) is ~30: crossed by default tol=32, blocked by tol=24.
            color: Srgba { rgba: [225.0 / 255.0, 1.0, 1.0, 1.0] },
            erase: false,
            layer: 0,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        for (rev, (op_id, stroke)) in [("000000000000000000000000000003b5", outer), ("000000000000000000000000000003b6", barrier)].into_iter().enumerate() {
            world
                .apply(&AcceptedOp {
                    revision: (rev + 1) as u64,
                    op: WorldOp {
                        id: OpId::new(op_id).unwrap(),
                        canvas,
                        author: owner,
                        device: dev,
                        sequence: (rev + 1) as u64,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        let indexed_world = Arc::new(world);
        let prepared = Arc::new(WorldSceneIndex::new(&indexed_world).unwrap());

        let mut session = test_session(&root.path().join("tol"), indexed_world.clone(), canvas, owner, dev);
        let tol24 = run_paint_bucket_with_index(
            &mut session,
            PaintBucketParams {
                x: 44,
                y: 64,
                width: 128,
                height: 128,
                scale: None,
                color: Some(Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }),
                tolerance: Some(24),
                expand: Some(0),
                anti_alias: Some(false),
                sample_all_layers: Some(true),
                layer: Some(0),
            },
            Some(Arc::clone(&prepared)),
        )
        .unwrap();
        let bbox24 = tol24["bbox"].as_array().unwrap();
        let x1_24 = bbox24[2].as_u64().unwrap();
        assert!(x1_24 <= 64, "tolerance=24 must stop at diff=30 barrier (x1={x1_24})");

        let mut session_default = test_session(&root.path().join("default"), indexed_world.clone(), canvas, owner, dev);
        let tol_default = run_paint_bucket_with_index(
            &mut session_default,
            PaintBucketParams {
                x: 44,
                y: 64,
                width: 128,
                height: 128,
                scale: None,
                color: Some(Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }),
                tolerance: None,
                expand: Some(0),
                anti_alias: Some(false),
                sample_all_layers: Some(true),
                layer: Some(0),
            },
            Some(Arc::clone(&prepared)),
        )
        .unwrap();
        let bbox_def = tol_default["bbox"].as_array().unwrap();
        let x1_def = bbox_def[2].as_u64().unwrap();
        assert!(x1_def > 80, "default tolerance=32 must cross diff=30 barrier into right half (x1={x1_def})");

        // 2. Prove prepared_index is reused without rebuilding from display:
        //    keep active.display completely empty while passing prepared_index containing the closed box.
        let empty_world = Arc::new(WorldState::new(canvas, owner, "EmptyDisplay".into()).unwrap());
        let mut session_reuse = test_session(&root.path().join("reuse"), empty_world, canvas, owner, dev);
        let err = run_paint_bucket_with_index(
            &mut session_reuse,
            PaintBucketParams {
                x: 44,
                y: 64,
                width: 128,
                height: 128,
                scale: None,
                color: Some(Srgba { rgba: [0.0, 1.0, 0.0, 1.0] }),
                tolerance: None,
                expand: None,
                anti_alias: None,
                sample_all_layers: None,
                layer: None,
            },
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Area isn't closed on screen"), "None index must use empty display: {err}");

        let reused = run_paint_bucket_with_index(
            &mut session_reuse,
            PaintBucketParams {
                x: 44,
                y: 64,
                width: 128,
                height: 128,
                scale: None,
                color: Some(Srgba { rgba: [0.0, 1.0, 0.0, 1.0] }),
                tolerance: None,
                expand: None,
                anti_alias: None,
                sample_all_layers: None,
                layer: None,
            },
            Some(prepared),
        )
        .unwrap();
        assert_eq!(reused["filled"], true, "Some(prepared_index) must reuse WorldSceneIndex directly");
    }
}

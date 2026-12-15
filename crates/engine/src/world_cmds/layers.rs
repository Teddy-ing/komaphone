//! Shared-canvas 8-layer management, raster patch commit, and bounded Paint Bucket commands.
use base64::Engine;
use photocraft_scene::Srgba;
use photocraft_scene::shared::LAYER_COUNT;
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::patch::{MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, RasterPatch};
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
struct PaintBucketParams {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    scale: Option<f64>,
    color: Option<Srgba>,
    tolerance: Option<u8>,
    expand: Option<u8>,
    anti_alias: Option<bool>,
    sample_all_layers: Option<bool>,
    layer: Option<u8>,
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

fn run_paint_bucket(s: &mut Session, p: PaintBucketParams) -> Result<Value> {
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
    let expand = p.expand.unwrap_or(1);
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
        use std::sync::Arc;
        let canvas = active(s)?.info.canvas;
        let profile = identity(s)?.0;
        let display = Arc::clone(&active(s)?.display);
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
        let sample_all_layers = p.sample_all_layers.unwrap_or(true);
        let view = photocraft_scene::Viewport { camera, width: p.width, height: p.height };
        let (layer_mask, opaque_paper, apply_layer_opacity) = if sample_all_layers { (!hidden_layers, true, true) } else { (1u8 << layer, false, false) };

        let rgba = {
            let mut renderer = crate::world_media::WorldRenderer::new(&display)?;
            let mut resolve = |frame: &photocraft_scene::shared::media::MediaFrame| -> Result<Vec<u8>> {
                if let Some(bytes) = s.worlds.assets.bytes(frame)? {
                    return Ok((*bytes).clone());
                }
                if let Some(bytes) = s.world_cached_patch_blob(canvas, frame.hash) {
                    return Ok((*bytes).clone());
                }
                Err(error("Wait for visible canvas media and patches to finish loading before filling"))
            };
            renderer.render_capture_rgba(&view, 0, layer_mask, opaque_paper, apply_layer_opacity, &mut resolve)?
        };

        let options = crate::world_flood_fill::FloodFillOptions {
            tolerance: p.tolerance.unwrap_or(24),
            anti_alias: p.anti_alias.unwrap_or(true),
            expand,
            sample_all_layers,
        };
        match crate::world_flood_fill::flood_fill_rgba8(&rgba, p.width, p.height, p.x, p.y, options)? {
            crate::world_flood_fill::FloodFillOutcome::Unclosed => Err(error("Area isn't closed on screen")),
            crate::world_flood_fill::FloodFillOutcome::Empty => Ok(json!({"filled": false})),
            crate::world_flood_fill::FloodFillOutcome::Filled { bbox, mask_gray8, width, height } => {
                let patch_id = crate::worlds::new_patch_id()?;
                let (patch, blobs) = crate::world_flood_fill::build_fill_patch(patch_id, canvas, profile, layer, color, &view, [0, 0], bbox, &mask_gray8)?;
                s.worlds.tour_playback = None;
                s.world_add_patch(canvas, patch, blobs)?;
                Ok(json!({"filled": true, "pending": true, "saved": false, "patch": patch_id, "bbox": bbox, "width": width, "height": height}))
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (expand, color, layer);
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
            r#"{"layer":integer(0..7),"name":string?,"opacity":number(0..1)?,"locked":bool?,"expected_revision":integer?}"#,
            opened,
            |s, p| {
                let p: UpdateLayer = parse(p)?;
                let active_canvas = active(s)?;
                let current = active_canvas.display.layers.get(usize::from(p.layer)).ok_or_else(|| error("Layer index must be between 0 and 7"))?.clone();
                let name = p.name.unwrap_or(current.name);
                let opacity = p.opacity.unwrap_or(current.opacity);
                let locked = p.locked.unwrap_or(current.locked);
                photocraft_scene::validate_name(&name).map_err(error)?;
                if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
                    return Err(error("Layer opacity must be between 0.0 and 1.0"));
                }
                let expected_revision = p.expected_revision.unwrap_or(active_canvas.display.layers_revision);
                edit(s, Edit::UpdateLayer { layer: p.layer, name, opacity, locked, expected_revision })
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
                let p = parse_add_patch(p)?;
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

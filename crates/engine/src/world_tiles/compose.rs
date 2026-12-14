//! Direct `260×260` (`TILE_PHYSICAL`) CPU tile compositor with 8-layer stacking
//! (`layer_order`, shared per-layer opacity, personal `hidden_layers`), per-layer
//! chronological shared-paper compositing, bilinear `RasterPatch` (`Blend` & `Fill`)
//! and `LiveBlendPreview` compositing, straddling summary epoch ordering, and
//! 3-band `DynamicSplitCache` (Below-L, Layer-L prefix, Above-L) for 60 fps live
//! drawing/blending underneath higher layers.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use photocraft_codecs::{ChannelLayout, DecodeOptions, Format, Limits as CodecLimits, SampleType};
use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{
    MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, MediaId, PatchAssetRole, PatchId, PatchKind, RasterPatch, SharedMedia, SharedPatch,
    SharedStroke,
};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, WorldRect, pixel_ticks, stroke_world_rect, tile_span};
use photocraft_scene::{LAYER_COUNT, Srgba, Stroke, StrokeId, coordinates};

use super::index::{ChronologicalKey, SceneObject, SummaryEpoch, SummaryKey, TileQuery, WorldSceneIndex};
use crate::world_brush::{
    MAX_BRUSH_WORK_SAMPLES, RasterizedBrushStroke, WORLD_BRUSH_TILE, composite_brush_onto_layer, composite_brush_onto_rgba8_tile, pack_world_tile_rgba8,
    rasterize_world_stroke_in_tile,
};
use crate::{EngineError, Result};

const SIDE: usize = TILE_PHYSICAL as usize;
const TILE_PIXELS: usize = SIDE * SIDE;
const BAND_BYTES: usize = TILE_PIXELS * std::mem::size_of::<[f32; 4]>();
/// Cooperative cancellation check stride for dense direct stroke lists.
const CANCEL_STROKE_STRIDE: usize = 32;

fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

/// Platform-neutral decoded RGBA8 frame (WASM- and native-compatible).
/// Used for both straight RGBA8 `SharedMedia` frames and premultiplied RGBA8 `PatchKind::Blend` images.
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<image::RgbaImage> for RgbaFrame {
    fn from(img: image::RgbaImage) -> Self {
        let (width, height) = img.dimensions();
        Self { width, height, rgba: img.into_raw() }
    }
}

/// Platform-neutral decoded Gray8 (`L8`) coverage mask frame (WASM- and native-compatible).
#[derive(Clone, Debug)]
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub gray: Vec<u8>,
}

/// Decoded patch blob resolved by `(AssetHash, PatchAssetRole)`.
#[derive(Clone, Debug)]
pub enum DecodedPatchAsset {
    Rgba(Arc<RgbaFrame>),
    Gray(Arc<GrayFrame>),
}

/// Thread-safe callback type resolving decoded `RasterPatch` blobs.
pub type PatchAssetResolver<'a> = dyn Fn(AssetHash, PatchAssetRole) -> Result<Option<DecodedPatchAsset>> + Sync + 'a;

/// Decode and validate a bounded premultiplied RGBA8 PNG blob for `PatchKind::Blend`.
pub fn decode_patch_rgba8_png(bytes: &[u8], expected_w: u32, expected_h: u32) -> Result<RgbaFrame> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_RGBA_BYTES {
        return Err(err("Patch RGBA8 PNG exceeds size bounds"));
    }
    if expected_w == 0 || expected_h == 0 || expected_w > MAX_PATCH_SIDE || expected_h > MAX_PATCH_SIDE {
        return Err(err("Patch RGBA8 dimensions out of bounds"));
    }
    let opts = DecodeOptions {
        limits: CodecLimits {
            max_width: expected_w,
            max_height: expected_h,
            max_pixels: u64::from(expected_w).saturating_mul(u64::from(expected_h)),
            max_alloc: 32 * 1024 * 1024,
        },
        ..Default::default()
    };
    let img = photocraft_codecs::decode_as_with(Format::Png, bytes, &opts).map_err(|e| err(format!("Invalid patch RGBA8 PNG: {e}")))?;
    if img.width() != expected_w || img.height() != expected_h || img.layout() != ChannelLayout::Rgba || img.sample_type() != SampleType::U8 {
        return Err(err("Patch RGBA8 PNG format or dimensions mismatch"));
    }
    let raw = img.as_u8().ok_or_else(|| err("Patch RGBA8 PNG is not 8-bit"))?;
    let expected_len =
        (expected_w as usize).checked_mul(expected_h as usize).and_then(|n| n.checked_mul(4)).ok_or_else(|| err("Patch RGBA8 length overflow"))?;
    if raw.len() != expected_len {
        return Err(err("Patch RGBA8 PNG byte length mismatch"));
    }
    Ok(RgbaFrame { width: expected_w, height: expected_h, rgba: raw.to_vec() })
}

/// Decode and validate a bounded Gray8 (`L8`) PNG coverage mask for `PatchKind::Blend` or `PatchKind::Fill`.
pub fn decode_patch_gray8_png(bytes: &[u8], expected_w: u32, expected_h: u32) -> Result<GrayFrame> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_MASK_BYTES {
        return Err(err("Patch Gray8 PNG exceeds size bounds"));
    }
    if expected_w == 0 || expected_h == 0 || expected_w > MAX_PATCH_SIDE || expected_h > MAX_PATCH_SIDE {
        return Err(err("Patch Gray8 dimensions out of bounds"));
    }
    let opts = DecodeOptions {
        limits: CodecLimits {
            max_width: expected_w,
            max_height: expected_h,
            max_pixels: u64::from(expected_w).saturating_mul(u64::from(expected_h)),
            max_alloc: 16 * 1024 * 1024,
        },
        ..Default::default()
    };
    let img = photocraft_codecs::decode_as_with(Format::Png, bytes, &opts).map_err(|e| err(format!("Invalid patch Gray8 PNG: {e}")))?;
    if img.width() != expected_w || img.height() != expected_h || img.layout() != ChannelLayout::Gray || img.sample_type() != SampleType::U8 {
        return Err(err("Patch Gray8 PNG format or dimensions mismatch"));
    }
    let raw = img.as_u8().ok_or_else(|| err("Patch Gray8 PNG is not 8-bit"))?;
    let expected_len = (expected_w as usize).checked_mul(expected_h as usize).ok_or_else(|| err("Patch Gray8 length overflow"))?;
    if raw.len() != expected_len {
        return Err(err("Patch Gray8 PNG byte length mismatch"));
    }
    Ok(GrayFrame { width: expected_w, height: expected_h, gray: raw.to_vec() })
}

/// Decode any patch blob according to its expected [`PatchAssetRole`] (WASM- and native-safe).
pub fn decode_patch_asset_png(bytes: &[u8], expected_w: u32, expected_h: u32, role: PatchAssetRole) -> Result<DecodedPatchAsset> {
    match role {
        PatchAssetRole::Rgba8 => Ok(DecodedPatchAsset::Rgba(Arc::new(decode_patch_rgba8_png(bytes, expected_w, expected_h)?))),
        PatchAssetRole::Gray8 => Ok(DecodedPatchAsset::Gray(Arc::new(decode_patch_gray8_png(bytes, expected_w, expected_h)?))),
    }
}

/// Live in-progress color-smudge / blender preview composited inside `layer` via exact
/// bilinear premultiplied replace-lerp (`out = dst * (1 - m) + patch_premul * m`).
#[derive(Clone, Copy)]
pub struct LiveBlendPreview<'a> {
    pub layer: u8,
    pub world_rect: WorldRect,
    pub pixel_w: u32,
    pub pixel_h: u32,
    /// Premultiplied RGBA `[r*a, g*a, b*a, a]` per pixel (`pixel_w * pixel_h`).
    pub premul_rgba: &'a [[f32; 4]],
    /// Effective coverage mask in `0.0..=1.0` per pixel (`pixel_w * pixel_h`).
    pub mask: &'a [f32],
}

/// Output of composing a single `260×260` world tile.
pub struct TileComposeResult {
    pub rgba8: Vec<u8>,
    pub pending_assets: BTreeSet<AssetHash>,
    pub device_layers: usize,
    pub rendered_objects: usize,
    pub cancelled: bool,
    /// True when a UI-thread live-brush composition reused the last valid cached animation
    /// frame from `DynamicSplitCache` instead of blocking on animated-media recomposition;
    /// the caller should schedule an async dynamic tile job to warm the new animation frame.
    pub used_stale_anim_cache: bool,
    /// True when a UI-thread live-brush composition encountered a cold `DynamicSplitCache`
    /// on a tile requiring split-band isolation (higher layers, non-unit opacity, erase with
    /// lower layers, peer previews, or non-Normal blend modes) and returned a fast non-blocking
    /// preview while `WarmSplitBands` populates the exact `[f32; 4]` bands off-thread.
    pub used_cold_split_fallback: bool,
    /// True when a UI-thread live-brush composition did not yet have an exact valid committed
    /// base tile for the current `edit_seq` and composited onto a non-white provisional fallback
    /// while the static tile finishes rasterizing off-thread.
    pub used_stale_base: bool,
}

/// Double-double (`106`-bit) helper matching `world_brush.rs` and `photocraft_scene::render`
/// for exact tile-relative coordinates across depths `0..=12`.
#[derive(Clone, Copy)]
struct Double {
    hi: f64,
    lo: f64,
}

impl Double {
    fn scalar(v: f64) -> Self {
        Self { hi: v, lo: 0.0 }
    }

    fn integer(v: i128) -> Self {
        let hi = v as f64;
        let lo = v.saturating_sub(hi as i128) as f64;
        Self::sum(hi, lo)
    }

    fn sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let v = s - a;
        Self { hi: s, lo: (a - (s - v)) + (b - v) }
    }

    fn add(self, o: Self) -> Self {
        let s = Self::sum(self.hi, o.hi);
        Self::sum(s.hi, s.lo + self.lo + o.lo)
    }

    fn sub(self, o: Self) -> Self {
        self.add(Self { hi: -o.hi, lo: -o.lo })
    }

    fn mul(self, o: Self) -> Self {
        let p = self.hi * o.hi;
        let e = self.hi.mul_add(o.hi, -p);
        Self::sum(p, e + self.hi * o.lo + self.lo * o.hi)
    }

    fn div(self, o: Self) -> Self {
        let q1 = self.hi / o.hi;
        let r = self.sub(o.mul(Self::scalar(q1)));
        let q2 = (r.hi + r.lo) / o.hi;
        Self::sum(q1, q2)
    }

    fn value(self) -> f64 {
        self.hi + self.lo
    }
}

#[inline]
fn tile_origin_ticks(tile: TileKey) -> (i128, i128, i128) {
    let pt = pixel_ticks(tile.lod);
    let span = tile_span(tile.lod);
    let apron = pt.saturating_mul(i128::from(TILE_APRON));
    let ox = tile.tx.saturating_mul(span).saturating_sub(apron);
    let oy = tile.ty.saturating_mul(span).saturating_sub(apron);
    (ox, oy, pt)
}

#[derive(Clone)]
enum PlanItem {
    DirectStroke(StrokeId),
    DirectMedia(MediaId),
    DirectPatch(PatchId),
    Summary(SummaryKey, SummaryEpoch),
    PreviewStroke(usize),
}

#[derive(Default)]
struct LayerPlan {
    items: Vec<(ChronologicalKey, PlanItem)>,
    has_preview: bool,
    has_live_blend: bool,
    earliest_anim_rev: Option<u64>,
}

struct TilePlan {
    layers: [LayerPlan; LAYER_COUNT],
    /// Visible, non-empty layer indices ordered bottom-to-top per `world.layer_order`.
    active_order: Vec<u8>,
}

impl TilePlan {
    fn has_any_dynamic(&self) -> bool {
        self.active_order.iter().any(|&l| {
            let lp = &self.layers[usize::from(l)];
            lp.has_preview || lp.has_live_blend || lp.earliest_anim_rev.is_some()
        })
    }

    fn count_distinct_devices(&self) -> usize {
        let mut devs = BTreeSet::new();
        let mut has_summary = false;
        for &l in &self.active_order {
            for (ckey, _) in &self.layers[usize::from(l)].items {
                if let Some(d) = ckey.device {
                    devs.insert(d);
                } else {
                    has_summary = true;
                }
            }
        }
        devs.len().max(usize::from(has_summary))
    }
}

/// Bounded LRU cache of pre-composited `[f32; 4]` layer bands:
/// - **Below-L** band (visible layers below active layer `L`, composited onto white paper `[1.0; 4]`)
/// - **Layer-L** committed static / animated-media prefix (premultiplied transparent `[0.0; 4]`)
/// - **Above-L** band (visible layers above active layer `L`, premultiplied transparent `[0.0; 4]`)
///
/// Keyed by `(scope_gen, tile, band_hash)` where `band_hash` encodes layer IDs, layer order,
/// layer opacities, `hidden_layers`, object revisions, and animation frame indices.
pub struct DynamicSplitCache {
    max_bytes: usize,
    used_bytes: usize,
    entries: BTreeMap<SplitBandKey, Arc<Vec<[f32; 4]>>>,
    latest_anim: BTreeMap<(u64, TileKey, [u8; 32]), SplitBandKey>,
    order: VecDeque<SplitBandKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SplitBandKey {
    scope_gen: u64,
    tile: TileKey,
    band_hash: [u8; 32],
}

impl DynamicSplitCache {
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes, used_bytes: 0, entries: BTreeMap::new(), latest_anim: BTreeMap::new(), order: VecDeque::new() }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.latest_anim.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn contains_key(&self, key: &SplitBandKey) -> bool {
        self.entries.contains_key(key)
    }

    fn has_latest_anim(&self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> bool {
        self.latest_anim.get(&(scope_gen, tile, static_sig)).is_some_and(|k| self.entries.contains_key(k))
    }

    fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        Some(hit)
    }

    fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        let key = self.latest_anim.get(&(scope_gen, tile, static_sig)).cloned()?;
        self.get(&key)
    }

    fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        if BAND_BYTES > self.max_bytes {
            return;
        }
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| *k == key) {
                self.order.remove(pos);
                self.order.push_back(key);
            }
            return;
        }
        while self.used_bytes.saturating_add(BAND_BYTES) > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.used_bytes = self.used_bytes.saturating_sub(BAND_BYTES);
                self.latest_anim.retain(|_, k| *k != oldest);
            }
        }
        if self.used_bytes.saturating_add(BAND_BYTES) <= self.max_bytes {
            self.entries.insert(key.clone(), buf);
            self.order.push_back(key);
            self.used_bytes = self.used_bytes.saturating_add(BAND_BYTES);
        }
    }

    fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        let lookup = (key.scope_gen, key.tile, static_sig);
        self.insert(key.clone(), buf);
        if self.entries.contains_key(&key) {
            self.latest_anim.insert(lookup, key);
        }
    }
}

enum SplitCacheRef<'a> {
    Direct(&'a mut DynamicSplitCache),
    Shared(&'a std::sync::Mutex<DynamicSplitCache>),
}

impl SplitCacheRef<'_> {
    fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get(key),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key),
        }
    }

    fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get_latest_anim(scope_gen, tile, static_sig),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_latest_anim(scope_gen, tile, static_sig),
        }
    }

    fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert(key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, buf),
        }
    }

    fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert_anim_accepted(static_sig, key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert_anim_accepted(static_sig, key, buf),
        }
    }
}

/// Optional dynamic overlay and visibility inputs for composing one `260×260` tile.
pub struct TileComposeParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub tile: TileKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub elapsed_ms: u64,
    /// Personal layer-hide bitmask (bit `L` set = layer `L` hidden locally; `0` = all visible).
    pub hidden_layers: u8,
    pub previews: &'a [SharedStroke],
    pub live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    pub live_blend: Option<LiveBlendPreview<'a>>,
    pub patch_assets: Option<&'a PatchAssetResolver<'a>>,
    pub allow_parallel_brush: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// Parameters for composing a subset of layers into premultiplied `[f32; 4]` (used for
/// single-layer or all-visible-layers Blender, Paint Bucket, and Eyedropper tile capture).
pub struct TileSubsetParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub tile: TileKey,
    pub elapsed_ms: u64,
    /// Bitmask of layers to INCLUDE (`1 << layer`).
    pub layer_mask: u8,
    /// `true`: composite onto opaque white paper `[1.0; 4]`; `false`: composite onto transparent `[0.0; 4]`.
    pub opaque_paper: bool,
    /// `true`: apply shared `world.layers[L].opacity`; `false`: keep raw unscaled layer buffer
    /// (for capturing a single layer `L` to blend without double-applying `L`'s opacity).
    pub apply_layer_opacity: bool,
    pub patch_assets: Option<&'a PatchAssetResolver<'a>>,
    pub cancel: Option<&'a AtomicBool>,
}

/// Compose a specific subset of layers for one `260×260` tile into premultiplied `[f32; 4]`.
pub fn compose_world_tile_subset(
    params: &TileSubsetParams<'_>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<(Vec<[f32; 4]>, BTreeSet<AssetHash>)> {
    let hidden_layers = !params.layer_mask;
    let tile_params = TileComposeParams {
        index: params.index,
        tile: params.tile,
        scope_gen: 0,
        validated_seq: 0,
        elapsed_ms: params.elapsed_ms,
        hidden_layers,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: params.patch_assets,
        allow_parallel_brush: false,
        cancel: params.cancel,
    };
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(&tile_params, &query, tile_rect, params.apply_layer_opacity)?;
    let mut output = if params.opaque_paper { vec![[1.0f32; 4]; TILE_PIXELS] } else { vec![[0.0f32; 4]; TILE_PIXELS] };
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let world = params.index.world();
    for &layer_id in &plan.active_order {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok((Vec::new(), pending_assets));
        }
        scratch.fill([0.0; 4]);
        let lp = &plan.layers[usize::from(layer_id)];
        let ok = run_plan_items(&tile_params, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
        if !ok {
            return Ok((Vec::new(), pending_assets));
        }
        let op = if params.apply_layer_opacity { world.layers.get(usize::from(layer_id)).map_or(1.0, |l| l.opacity) } else { 1.0 };
        src_over_layer_opacity(&mut output, &scratch, op);
    }
    Ok((output, pending_assets))
}

/// Directly compose one `260×260` world tile across all 8 layers in `world.layer_order`.
/// Uses `DynamicSplitCache` automatically when any layer has live/peer previews, live blend,
/// or animated `SharedMedia`, with clean single-pass fallback if cache is full.
pub fn compose_world_tile(
    params: &TileComposeParams<'_>,
    split_cache: Option<&mut DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Direct), false, resolve_media)
}

/// Thread-safe counterpart of `compose_world_tile` sharing a `Mutex<DynamicSplitCache>`
/// across parallel dynamic-tile workers (acquires the lock only for brief `get`/`insert`).
pub fn compose_world_tile_shared(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), false, resolve_media)
}

/// UI-thread live-brush composition helper: reuses the last valid cached animated-media
/// band from `DynamicSplitCache` when an animation tick misses so animated-media recomposition
/// stays off the UI thread even while actively drawing over animated media.
pub(crate) fn compose_world_tile_shared_prefer_cached_anim(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), true, resolve_media)
}

/// Cached committed RGBA8 tile passed into non-blocking UI-thread live-brush composition so
/// cold tiles never block the UI thread rasterizing thousands of committed strokes.
#[derive(Clone, Copy)]
pub struct LiveColdBase<'a> {
    pub rgba8: Option<&'a [u8]>,
    pub is_exact_anim: bool,
    pub is_exact_static: bool,
}

/// UI-thread non-blocking live-brush composition:
/// - Fast path A: associative `SrcOver` (`Normal`/`Dissolve`, non-`Behind`) or `erase: true`
///   with no visible layers above active layer `L`, `layers[L].opacity == 1.0`, no visible layers
///   below `L` when erasing, no `live_blend`, and no other peer previews composites directly onto
///   `base.rgba8` in `~0.1 ms` without touching `DynamicSplitCache`.
/// - Fast path B: when Below-L, Layer-L prefix, and Above-L bands in `DynamicSplitCache` are warm,
///   runs bit-exact `[f32; 4]` 8-layer composition in `~0.5–1.5 ms`.
/// - Cold path C: never rasterizes committed static bands on the UI thread; returns an immediate
///   non-blocking preview (`used_cold_split_fallback = true`) while `WarmSplitBands` populates the
///   exact Below-L / Layer-L / Above-L `[f32; 4]` bands off-thread.
pub(crate) fn compose_world_tile_nonblocking_live(
    params: &TileComposeParams<'_>,
    local_stroke_id: StrokeId,
    base: LiveColdBase<'_>,
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    let device_layers = plan.count_distinct_devices();
    let any_committed =
        plan.active_order.iter().any(|&l| plan.layers[usize::from(l)].items.iter().any(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_))));
    let base_is_exact_static = base.is_exact_static || (!any_committed && base.rgba8.is_none());

    // If a live blend preview is active (without a live stroke), use the 3-band split cache path directly.
    if params.live_blend.is_some() {
        let focus = params.live_blend.map(|lb| lb.layer);
        let (cache_disabled, bands_warm) = {
            let guard = split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let disabled = guard.max_bytes() < BAND_BYTES;
            let warm = !any_committed || all_required_split_bands_warm(params, &plan, focus, &guard);
            (disabled, warm)
        };
        if cache_disabled || bands_warm {
            return compose_world_tile_inner(params, Some(SplitCacheRef::Shared(split_cache)), true, resolve_media);
        }
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: true,
            used_stale_base: !base_is_exact_static,
        });
    }

    let Some(local_shared) = params.previews.iter().find(|p| p.visible && p.stroke.id == local_stroke_id) else {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    };

    let local_layer = local_shared.stroke.layer;
    let world = params.index.world();
    let local_hidden = usize::from(local_layer) >= LAYER_COUNT
        || (params.hidden_layers & (1u8 << local_layer)) != 0
        || world.layers.get(usize::from(local_layer)).is_none_or(|l| l.opacity <= 0.0);
    if local_hidden {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    }

    let has_other_previews = plan.active_order.iter().any(|&l| {
        plan.layers[usize::from(l)]
            .items
            .iter()
            .any(|(_, item)| matches!(item, PlanItem::PreviewStroke(pidx) if params.previews.get(*pidx).is_some_and(|p| p.stroke.id != local_stroke_id)))
    });
    let focus_pos = plan.active_order.iter().position(|&l| l == local_layer);
    let has_layers_above = focus_pos.is_some_and(|pos| pos + 1 < plan.active_order.len());
    let has_layers_below = focus_pos.is_some_and(|pos| pos > 0);
    let local_opacity = world.layers.get(usize::from(local_layer)).map_or(1.0, |l| l.opacity);
    let unit_opacity = (local_opacity - 1.0).abs() <= 1e-6;
    let stroke_is_fast_op =
        local_shared.stroke.erase
            || local_shared.stroke.brush.as_deref().is_none_or(|b| {
                !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal | photocraft_scene::brush::BrushBlendMode::Dissolve)
            });
    let is_fast_path_a = stroke_is_fast_op && !has_other_previews && !has_layers_above && unit_opacity && (!local_shared.stroke.erase || !has_layers_below);
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews, params.live_blend.is_some());

    // Exact no-op erase when active layer has no committed content and no other previews.
    let local_has_committed = plan.layers[usize::from(local_layer)].items.iter().any(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    if local_shared.stroke.erase && !local_has_committed && !has_other_previews {
        if base.is_exact_static
            && let Some(base_bytes) = base.rgba8
        {
            return Ok(TileComposeResult {
                rgba8: base_bytes.to_vec(),
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
        if !any_committed && base.rgba8.is_none() {
            return Ok(TileComposeResult {
                rgba8: vec![255u8; TILE_PIXELS * 4],
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
    }

    if is_fast_path_a {
        let base_bytes = base.rgba8.unwrap_or(&[]);
        let rgba8 = if local_shared.stroke.erase {
            composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        } else {
            composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        };
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 1,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    }

    // Check if Below-L, Layer-L prefix, and Above-L bands are warm in `DynamicSplitCache`.
    let (cache_disabled, bands_warm) = {
        let guard = split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let disabled = guard.max_bytes() < BAND_BYTES;
        let warm = !any_committed || all_required_split_bands_warm(params, &plan, Some(local_layer), &guard);
        (disabled, warm)
    };
    if cache_disabled || bands_warm {
        return compose_world_tile_inner(params, Some(SplitCacheRef::Shared(split_cache)), true, resolve_media);
    }

    // Cold tile requiring split-band isolation: never block UI thread rasterizing committed bands.
    let base_bytes = base.rgba8.unwrap_or(&[]);
    let rgba8 = if local_shared.stroke.erase {
        composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    } else {
        composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    };
    Ok(TileComposeResult {
        rgba8,
        pending_assets: BTreeSet::new(),
        device_layers,
        rendered_objects: 1,
        cancelled: false,
        used_stale_anim_cache: !base.is_exact_anim,
        used_cold_split_fallback: true,
        used_stale_base: !base_is_exact_static,
    })
}

/// Populate `DynamicSplitCache` (Below-L, Layer-L prefix, Above-L) off-thread so live drawing
/// or blending on `active_layer` hits warm split bands immediately.
pub(crate) fn warm_dynamic_split_bands(
    params: &TileComposeParams<'_>,
    active_layer: u8,
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(false);
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    if plan.active_order.is_empty() {
        return Ok(true);
    }
    let mut cache_ref = SplitCacheRef::Shared(split_cache);
    let mut used_stale = false;
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let out = compose_layers_with_split_cache(
        params,
        &plan,
        Some(active_layer),
        &mut cache_ref,
        false,
        &mut used_stale,
        &mut pending_assets,
        &mut rendered_objects,
        &mut brush_work,
        resolve_media,
    )?;
    Ok(!out.is_empty() && !params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)))
}

fn is_layer_prefix_warm(params: &TileComposeParams<'_>, layer_id: u8, lp: &LayerPlan, cache: &DynamicSplitCache) -> bool {
    let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = lp.items.get(..accepted_end).unwrap_or_default();
    if accepted_items.is_empty() {
        return true;
    }
    if lp.earliest_anim_rev.is_some() {
        let exact_key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_accepted_anim(params.index, layer_id, accepted_items, params.elapsed_ms),
        };
        let static_sig = hash_layer_accepted_static_sig(params.index, layer_id, accepted_items);
        return cache.contains_key(&exact_key) || cache.has_latest_anim(params.scope_gen, params.tile, static_sig);
    }
    let key0 = SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, 0, accepted_items) };
    cache.contains_key(&key0)
}

fn is_band_group_warm(params: &TileComposeParams<'_>, plan: &TilePlan, band_tag: &[u8], layers: &[u8], cache: &DynamicSplitCache) -> bool {
    if layers.is_empty() {
        return true;
    }
    if layers.iter().any(|&l| plan.layers[usize::from(l)].has_preview) {
        return layers.iter().all(|&l| is_layer_prefix_warm(params, l, &plan.layers[usize::from(l)], cache));
    }
    let has_anim = layers.iter().any(|&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some());
    if has_anim {
        let exact_key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, Some(params.elapsed_ms)),
        };
        let static_sig = hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None);
        cache.contains_key(&exact_key) || cache.has_latest_anim(params.scope_gen, params.tile, static_sig)
    } else {
        let key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None),
        };
        cache.contains_key(&key)
    }
}

fn all_required_split_bands_warm(params: &TileComposeParams<'_>, plan: &TilePlan, focus_layer: Option<u8>, cache: &DynamicSplitCache) -> bool {
    let Some(focus) = focus_layer else {
        return plan.active_order.iter().all(|&l| is_layer_prefix_warm(params, l, &plan.layers[usize::from(l)], cache));
    };
    let (below, above) = split_order_around(&plan.active_order, &params.index.world().layer_order, focus);
    if !is_band_group_warm(params, plan, b"below-band-v1:", &below, cache) {
        return false;
    }
    if !is_band_group_warm(params, plan, b"above-band-v1:", &above, cache) {
        return false;
    }
    if usize::from(focus) < LAYER_COUNT { is_layer_prefix_warm(params, focus, &plan.layers[usize::from(focus)], cache) } else { true }
}

fn split_order_around(active_order: &[u8], full_order: &[u8; LAYER_COUNT], focus: u8) -> (Vec<u8>, Vec<u8>) {
    let focus_rank = full_order.iter().position(|&l| l == focus).unwrap_or(LAYER_COUNT);
    let mut below = Vec::new();
    let mut above = Vec::new();
    for &l in active_order {
        if l == focus {
            continue;
        }
        let r = full_order.iter().position(|&x| x == l).unwrap_or(0);
        if r < focus_rank {
            below.push(l);
        } else {
            above.push(l);
        }
    }
    (below, above)
}

#[inline]
fn dither_noise(wx: i128, wy: i128, lod: u8) -> f32 {
    const DITHER_SALT: u64 = 0x0000_6469_7468_6572;
    let mut h = (wx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (wy as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= ((wx >> 64) as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= ((wy >> 64) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= u64::from(lod).wrapping_mul(0x517C_C1B7_2722_0A95) ^ DITHER_SALT;
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    ((h >> 40) as f32) * (1.0 / 16_777_216.0)
}

fn composite_live_erase_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] };
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let erase_px = |px: usize, py: usize, e: f32, out: &mut [u8]| {
        if px >= SIDE || py >= SIDE || e <= 0.0 {
            return;
        }
        let e = e.clamp(0.0, 1.0);
        let inv = 1.0 - e;
        let off = (py * SIDE + px) * 4;
        let Some(slot) = out.get_mut(off..off + 4) else { return };
        let dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(slot[3]) / 255.0];
        let d = if all_aliased {
            0.0
        } else {
            let wx = base_wx.wrapping_add(px as i128);
            let wy = base_wy.wrapping_add(py as i128);
            (dither_noise(wx, wy, tile.lod) - 0.5) / 255.0
        };
        let a = (((dst[3] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[0] = ((((dst[0] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[1] = ((((dst[1] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[2] = ((((dst[2] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[3] = a;
    };

    if stroke.brush.is_some() {
        let owned;
        let raster = if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            live_raster
        } else {
            let mut work = 0u64;
            let Some(r) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? else {
                return Ok(out);
            };
            owned = r;
            &owned
        };
        let stride = WORLD_BRUSH_TILE as usize;
        let direct_premul = raster.is_direct_premul();
        for bt in &raster.tiles {
            if let Some((src, k)) = bt.uniform_pixel {
                let e = if direct_premul { src[3] } else { k * src[3] };
                if e <= 0.0 {
                    continue;
                }
                for ly in 0..bt.height as usize {
                    let py = bt.y0 as usize + ly;
                    for lx in 0..bt.width as usize {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
                continue;
            }
            for ly in 0..bt.height as usize {
                let py = bt.y0 as usize + ly;
                for lx in 0..bt.width as usize {
                    let ti = ly * stride + lx;
                    let e = if direct_premul {
                        bt.pixels.get(ti).map_or(0.0, |s| s[3])
                    } else {
                        let k = bt.mask.get(ti).copied().unwrap_or(0.0);
                        let sa = bt.pixels.get(ti).map_or(0.0, |s| s[3]);
                        k * sa
                    };
                    if e > 0.0 {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
            }
        }
        return Ok(out);
    }

    if let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? {
        for py in 0..SIDE {
            let row = py * SIDE;
            for px in 0..SIDE {
                let c = cov.get(row + px).copied().unwrap_or(0.0);
                if c > 0.0 {
                    erase_px(px, py, c, &mut out);
                }
            }
        }
    }
    Ok(out)
}

fn composite_live_stroke_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            return Ok(composite_brush_onto_rgba8_tile(tile, live_raster, base_rgba8, all_aliased));
        }
        let mut work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? {
            return Ok(composite_brush_onto_rgba8_tile(tile, &raster, base_rgba8, all_aliased));
        }
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    if !rasterize_legacy_stroke_in_tile(stroke, tile, &mut layer)? {
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 {
        base_rgba8
            .chunks_exact(4)
            .map(|c| [f32::from(c[0]) / 255.0, f32::from(c[1]) / 255.0, f32::from(c[2]) / 255.0, f32::from(c[3]) / 255.0])
            .collect::<Vec<_>>()
    } else {
        vec![[1.0f32; 4]; TILE_PIXELS]
    };
    src_over_layer(&mut out, &layer);
    Ok(pack_world_tile_rgba8(tile, &out, all_aliased))
}

fn determine_focus_layer(params: &TileComposeParams<'_>, plan: &TilePlan) -> Option<u8> {
    if let Some(live) = params.live_blend
        && usize::from(live.layer) < LAYER_COUNT
        && plan.active_order.contains(&live.layer)
    {
        return Some(live.layer);
    }
    if let Some((sid, _)) = params.live_brush
        && let Some(p) = params.previews.iter().find(|p| p.visible && p.stroke.id == sid)
        && plan.active_order.contains(&p.stroke.layer)
    {
        return Some(p.stroke.layer);
    }
    for &l in plan.active_order.iter().rev() {
        if plan.layers[usize::from(l)].has_preview {
            return Some(l);
        }
    }
    plan.active_order.iter().rev().find(|&&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some()).copied()
}

fn compose_world_tile_inner(
    params: &TileComposeParams<'_>,
    mut split_cache: Option<SplitCacheRef<'_>>,
    prefer_cached_anim: bool,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    if plan.active_order.is_empty() {
        return Ok(TileComposeResult {
            rgba8: vec![255u8; TILE_PIXELS * 4],
            pending_assets: BTreeSet::new(),
            device_layers: 0,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: false,
            used_cold_split_fallback: false,
            used_stale_base: false,
        });
    }

    let device_layers = plan.count_distinct_devices();
    let any_dynamic = plan.has_any_dynamic();
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut used_stale_anim_cache = false;

    let output = if !any_dynamic || split_cache.is_none() {
        let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
        let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
        let world = params.index.world();
        for &layer_id in &plan.active_order {
            if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(cancelled_result());
            }
            scratch.fill([0.0; 4]);
            let lp = &plan.layers[usize::from(layer_id)];
            let ok = run_plan_items(params, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
            if !ok {
                return Ok(cancelled_result());
            }
            if let Some(live) = params.live_blend
                && live.layer == layer_id
            {
                composite_live_blend_in_tile(&live, params.tile, &mut scratch);
                rendered_objects = rendered_objects.saturating_add(1);
            }
            let op = world.layers.get(usize::from(layer_id)).map_or(1.0, |l| l.opacity);
            src_over_layer_opacity(&mut output, &scratch, op);
        }
        output
    } else if let Some(cache) = split_cache.as_mut() {
        let focus = determine_focus_layer(params, &plan);
        let out = compose_layers_with_split_cache(
            params,
            &plan,
            focus,
            cache,
            prefer_cached_anim,
            &mut used_stale_anim_cache,
            &mut pending_assets,
            &mut rendered_objects,
            &mut brush_work,
            resolve_media,
        )?;
        if out.is_empty() {
            return Ok(cancelled_result());
        }
        out
    } else {
        vec![[1.0f32; 4]; TILE_PIXELS]
    };

    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews, params.live_blend.is_some());
    let rgba8 = pack_world_tile_rgba8(params.tile, &output, all_aliased);
    Ok(TileComposeResult {
        rgba8,
        pending_assets,
        device_layers,
        rendered_objects,
        cancelled: false,
        used_stale_anim_cache,
        used_cold_split_fallback: false,
        used_stale_base: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn compose_layers_with_split_cache(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    focus_layer: Option<u8>,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    let world = params.index.world();
    let Some(focus) = focus_layer.filter(|&l| usize::from(l) < LAYER_COUNT) else {
        let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
        for &layer_id in &plan.active_order {
            let buf = compose_single_layer_with_splits(
                params,
                layer_id,
                &plan.layers[usize::from(layer_id)],
                cache,
                prefer_cached_anim,
                used_stale_anim_cache,
                pending_assets,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if buf.is_empty() {
                return Ok(Vec::new());
            }
            let op = world.layers.get(usize::from(layer_id)).map_or(1.0, |l| l.opacity);
            src_over_layer_opacity(&mut output, &buf, op);
        }
        return Ok(output);
    };

    let (below_layers, above_layers) = split_order_around(&plan.active_order, &world.layer_order, focus);

    // 1. Below-L band (composited onto white paper [1.0; 4]).
    let mut output = compose_layer_group_band(
        params,
        plan,
        b"below-band-v1:",
        &below_layers,
        true,
        cache,
        prefer_cached_anim,
        used_stale_anim_cache,
        pending_assets,
        rendered_objects,
        brush_work,
        resolve_media,
    )?;
    if output.is_empty() {
        return Ok(Vec::new());
    }

    // 2. Focus Layer L (cached committed prefix + live previews + live blend).
    if plan.active_order.contains(&focus) {
        let focus_buf = compose_single_layer_with_splits(
            params,
            focus,
            &plan.layers[usize::from(focus)],
            cache,
            prefer_cached_anim,
            used_stale_anim_cache,
            pending_assets,
            rendered_objects,
            brush_work,
            resolve_media,
        )?;
        if focus_buf.is_empty() {
            return Ok(Vec::new());
        }
        let op = world.layers.get(usize::from(focus)).map_or(1.0, |l| l.opacity);
        src_over_layer_opacity(&mut output, &focus_buf, op);
    }

    // 3. Above-L band (premultiplied transparent [0.0; 4], associatively SrcOver'd on top).
    if !above_layers.is_empty() {
        let above_buf = compose_layer_group_band(
            params,
            plan,
            b"above-band-v1:",
            &above_layers,
            false,
            cache,
            prefer_cached_anim,
            used_stale_anim_cache,
            pending_assets,
            rendered_objects,
            brush_work,
            resolve_media,
        )?;
        if above_buf.is_empty() {
            return Ok(Vec::new());
        }
        src_over_layer(&mut output, &above_buf);
    }

    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn compose_layer_group_band(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    band_tag: &[u8],
    layers: &[u8],
    opaque_white_base: bool,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    let base_color = if opaque_white_base { [1.0f32; 4] } else { [0.0f32; 4] };
    if layers.is_empty() {
        return Ok(vec![base_color; TILE_PIXELS]);
    }
    let world = params.index.world();
    let has_any_preview = layers.iter().any(|&l| plan.layers[usize::from(l)].has_preview);
    if has_any_preview {
        // Rare case: a peer is actively previewing on another layer simultaneously.
        let mut buf = vec![base_color; TILE_PIXELS];
        for &l in layers {
            let lbuf = compose_single_layer_with_splits(
                params,
                l,
                &plan.layers[usize::from(l)],
                cache,
                prefer_cached_anim,
                used_stale_anim_cache,
                pending_assets,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if lbuf.is_empty() {
                return Ok(Vec::new());
            }
            let op = world.layers.get(usize::from(l)).map_or(1.0, |layer| layer.opacity);
            src_over_layer_opacity(&mut buf, &lbuf, op);
        }
        return Ok(buf);
    }

    let has_anim = layers.iter().any(|&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some());
    let static_sig = hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None);
    let band_key = if has_anim {
        SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, Some(params.elapsed_ms)),
        }
    } else {
        SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: static_sig }
    };

    if let Some(hit) = cache.get(&band_key) {
        return Ok((*hit).clone());
    }
    if has_anim
        && prefer_cached_anim
        && let Some(stale) = cache.get_latest_anim(params.scope_gen, params.tile, static_sig)
    {
        *used_stale_anim_cache = true;
        return Ok((*stale).clone());
    }

    let mut band = vec![base_color; TILE_PIXELS];
    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let mut band_pending = BTreeSet::new();
    for &l in layers {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(Vec::new());
        }
        scratch.fill([0.0; 4]);
        let lp = &plan.layers[usize::from(l)];
        let ok = run_plan_items(params, &lp.items, &mut scratch, &mut band_pending, rendered_objects, brush_work, resolve_media)?;
        if !ok {
            return Ok(Vec::new());
        }
        let op = world.layers.get(usize::from(l)).map_or(1.0, |layer| layer.opacity);
        src_over_layer_opacity(&mut band, &scratch, op);
    }
    if band_pending.is_empty() {
        if has_anim {
            cache.insert_anim_accepted(static_sig, band_key, Arc::new(band.clone()));
        } else {
            cache.insert(band_key, Arc::new(band.clone()));
        }
    } else {
        pending_assets.extend(band_pending);
    }
    Ok(band)
}

fn cancelled_result() -> TileComposeResult {
    TileComposeResult {
        rgba8: Vec::new(),
        pending_assets: BTreeSet::new(),
        device_layers: 0,
        rendered_objects: 0,
        cancelled: true,
        used_stale_anim_cache: false,
        used_cold_split_fallback: false,
        used_stale_base: false,
    }
}

fn is_tile_all_aliased(index: &WorldSceneIndex, query: &TileQuery, previews: &[SharedStroke], has_live_blend: bool) -> bool {
    if has_live_blend {
        return false;
    }
    let mut has_any_brush = false;
    for &obj in &query.direct {
        match obj {
            SceneObject::Stroke(id) => {
                if let Some(shared) = index.world().strokes.get(&id)
                    && let Some(b) = shared.stroke.brush.as_deref()
                {
                    has_any_brush = true;
                    if !b.aliased {
                        return false;
                    }
                }
            }
            SceneObject::Patch(_) => return false,
            SceneObject::Media(_) => {}
        }
    }
    for p in previews {
        if let Some(b) = p.stroke.brush.as_deref() {
            has_any_brush = true;
            if !b.aliased {
                return false;
            }
        }
    }
    has_any_brush
}

fn build_layered_plan(params: &TileComposeParams<'_>, query: &TileQuery, tile_rect: WorldRect, filter_zero_opacity: bool) -> Result<TilePlan> {
    let index = params.index;
    let world = index.world();
    let mut visible_mask = 0u8;
    for l in 0..LAYER_COUNT {
        let hidden = (params.hidden_layers & (1u8 << l)) != 0;
        let op_visible = !filter_zero_opacity || world.layers.get(l).is_some_and(|layer| layer.opacity > 0.0);
        if !hidden && op_visible {
            visible_mask |= 1u8 << l;
        }
    }

    let mut layers: [LayerPlan; LAYER_COUNT] = std::array::from_fn(|_| LayerPlan::default());
    let mut direct_revs: [Vec<(u64, WorldRect)>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());

    for &obj in &query.direct {
        let Some(entry) = index.entry(obj) else { continue };
        let l = usize::from(entry.layer);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        match obj {
            SceneObject::Stroke(id) => {
                layers[l].items.push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), PlanItem::DirectStroke(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                if let Some(m) = world.media.get(&id)
                    && m.media.frames.len() > 1
                {
                    layers[l].earliest_anim_rev = Some(layers[l].earliest_anim_rev.map_or(entry.created_rev, |prev| prev.min(entry.created_rev)));
                }
                layers[l].items.push((ChronologicalKey::media(entry.created_rev, entry.device, id), PlanItem::DirectMedia(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
            }
            SceneObject::Patch(id) => {
                layers[l].items.push((ChronologicalKey::patch(entry.created_rev, entry.device, id), PlanItem::DirectPatch(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
            }
        }
    }

    for (skey, epoch) in &query.summaries {
        let l = usize::from(epoch.layer);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        let srect = skey.world_rect();
        let mut splits = Vec::new();
        for &(rev, drect) in &direct_revs[l] {
            if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                splits.push(rev);
            }
        }
        if splits.is_empty() {
            layers[l].items.push((ChronologicalKey::summary(epoch.min_rev, *skey), PlanItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub_epoch in index.split_summary_epochs_for_layer(*skey, epoch.layer, &splits) {
                layers[l].items.push((ChronologicalKey::summary(sub_epoch.min_rev, *skey), PlanItem::Summary(*skey, sub_epoch)));
            }
        }
    }

    let preview_base_rev = world
        .revision
        .max(world.strokes.values().map(|s| s.created_revision).max().unwrap_or(0))
        .max(world.media.values().map(|m| m.created_revision).max().unwrap_or(0))
        .max(world.patches.values().map(|p| p.created_revision).max().unwrap_or(0))
        .saturating_add(1);
    for (pidx, shared) in params.previews.iter().enumerate() {
        if !shared.visible || world.strokes.contains_key(&shared.stroke.id) {
            continue;
        }
        let l = usize::from(shared.stroke.layer);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
        if !rect.intersects(&tile_rect) {
            continue;
        }
        layers[l].has_preview = true;
        let rev = preview_base_rev.max(shared.created_revision);
        layers[l].items.push((ChronologicalKey::preview(rev, shared.device, shared.stroke.id), PlanItem::PreviewStroke(pidx)));
    }

    if let Some(live) = params.live_blend {
        let l = usize::from(live.layer);
        if l < LAYER_COUNT && (visible_mask & (1u8 << l)) != 0 && live.world_rect.intersects(&tile_rect) {
            layers[l].has_live_blend = true;
        }
    }

    let mut active_order = Vec::with_capacity(LAYER_COUNT);
    for &layer_id in &world.layer_order {
        let l = usize::from(layer_id);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        if !layers[l].items.is_empty() || layers[l].has_live_blend {
            layers[l].items.sort_by_key(|(k, _)| *k);
            active_order.push(layer_id);
        }
    }

    Ok(TilePlan { layers, active_order })
}

#[allow(clippy::too_many_arguments)]
fn compose_single_layer_with_splits(
    params: &TileComposeParams<'_>,
    layer_id: u8,
    lp: &LayerPlan,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = lp.items.get(..accepted_end).unwrap_or_default();
    let preview_items = lp.items.get(accepted_end..).unwrap_or_default();

    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    let static_sig = if lp.earliest_anim_rev.is_some() && !accepted_items.is_empty() {
        Some(hash_layer_accepted_static_sig(params.index, layer_id, accepted_items))
    } else {
        None
    };
    let anim_accepted_key = if lp.earliest_anim_rev.is_some() && !accepted_items.is_empty() {
        Some(SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_accepted_anim(params.index, layer_id, accepted_items, params.elapsed_ms),
        })
    } else {
        None
    };

    if let Some(ref key) = anim_accepted_key
        && let Some(hit) = cache.get(key)
    {
        layer.copy_from_slice(&hit);
    } else if prefer_cached_anim
        && let Some(sig) = static_sig
        && let Some(stale_hit) = cache.get_latest_anim(params.scope_gen, params.tile, sig)
    {
        layer.copy_from_slice(&stale_hit);
        *used_stale_anim_cache = true;
    } else if !accepted_items.is_empty() {
        let first_dyn = accepted_items.iter().position(|(_, item)| is_dynamic_accepted(params.index, item)).unwrap_or(accepted_items.len());
        let prefix_items = accepted_items.get(..first_dyn).unwrap_or_default();
        let suffix_items = accepted_items.get(first_dyn..).unwrap_or_default();
        let mut accepted_pending = BTreeSet::new();

        if !prefix_items.is_empty() {
            let key0 =
                SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, 0, prefix_items) };
            if let Some(hit) = cache.get(&key0) {
                layer.copy_from_slice(&hit);
            } else {
                let mut pref_pending = BTreeSet::new();
                let ok = run_plan_items(params, prefix_items, &mut layer, &mut pref_pending, rendered_objects, brush_work, resolve_media)?;
                if !ok {
                    return Ok(Vec::new());
                }
                if pref_pending.is_empty() {
                    cache.insert(key0, Arc::new(layer.clone()));
                } else {
                    accepted_pending.extend(pref_pending);
                }
            }
        }

        if !suffix_items.is_empty() {
            let ok = run_suffix_with_associative_cache(
                params,
                layer_id,
                suffix_items,
                &mut layer,
                cache,
                &mut accepted_pending,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if !ok {
                return Ok(Vec::new());
            }
        }

        if let (Some(key), Some(sig)) = (anim_accepted_key, static_sig) {
            if accepted_pending.is_empty() {
                cache.insert_anim_accepted(sig, key, Arc::new(layer.clone()));
            } else {
                pending_assets.extend(accepted_pending);
            }
        } else {
            pending_assets.extend(accepted_pending);
        }
    }

    if !preview_items.is_empty() {
        let ok = run_plan_items(params, preview_items, &mut layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
        if !ok {
            return Ok(Vec::new());
        }
    }
    if let Some(live) = params.live_blend
        && live.layer == layer_id
    {
        composite_live_blend_in_tile(&live, params.tile, &mut layer);
        *rendered_objects = rendered_objects.saturating_add(1);
    }
    Ok(layer)
}

fn is_dynamic_accepted(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    matches!(item, PlanItem::DirectMedia(id) if index.world().media.get(id).is_some_and(|m| m.media.frames.len() > 1))
}

fn hash_layer_group(index: &WorldSceneIndex, band_tag: &[u8], hidden_layers: u8, plan: &TilePlan, layers: &[u8], elapsed_ms: Option<u64>) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(band_tag);
    h.update(&[hidden_layers, layers.len() as u8]);
    let world = index.world();
    for &l in layers {
        h.update(&[l]);
        let op = world.layers.get(usize::from(l)).map_or(1.0, |layer| layer.opacity);
        h.update(&op.to_bits().to_le_bytes());
        let lp = &plan.layers[usize::from(l)];
        let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
        let accepted = lp.items.get(..accepted_end).unwrap_or_default();
        hash_items_metadata(&mut h, index, accepted);
        if let Some(ms) = elapsed_ms {
            for (_, item) in accepted {
                if let PlanItem::DirectMedia(id) = item
                    && let Some(shared) = world.media.get(id)
                    && shared.media.frames.len() > 1
                {
                    h.update(id.as_str().as_bytes());
                    let frame_idx = shared.media.frame_at(ms).map_or(usize::MAX, |(idx, _)| idx);
                    h.update(&(frame_idx as u64).to_le_bytes());
                }
            }
        }
    }
    *h.finalize().as_bytes()
}

fn hash_layer_accepted_static_sig(index: &WorldSceneIndex, layer_id: u8, accepted_items: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-layer-accepted-static-v3:");
    h.update(&[layer_id]);
    hash_items_metadata(&mut h, index, accepted_items);
    *h.finalize().as_bytes()
}

fn hash_layer_accepted_anim(index: &WorldSceneIndex, layer_id: u8, accepted_items: &[(ChronologicalKey, PlanItem)], elapsed_ms: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-layer-accepted-anim-v3:");
    h.update(&[layer_id]);
    hash_items_metadata(&mut h, index, accepted_items);
    for (_, item) in accepted_items {
        if let PlanItem::DirectMedia(id) = item
            && let Some(shared) = index.world().media.get(id)
            && shared.media.frames.len() > 1
        {
            h.update(id.as_str().as_bytes());
            let frame_idx = shared.media.frame_at(elapsed_ms).map_or(usize::MAX, |(idx, _)| idx);
            h.update(&(frame_idx as u64).to_le_bytes());
        }
    }
    *h.finalize().as_bytes()
}

fn is_static_src_over(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    match item {
        PlanItem::DirectStroke(id) => index.world().strokes.get(id).is_some_and(|s| {
            !s.stroke.erase && s.stroke.brush.as_deref().is_none_or(|b| !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal))
        }),
        PlanItem::DirectMedia(id) => index.world().media.get(id).is_some_and(|m| m.media.frames.len() <= 1),
        PlanItem::DirectPatch(id) => index.world().patches.get(id).is_some_and(|p| matches!(p.patch.kind, PatchKind::Fill { .. })),
        PlanItem::Summary(..) => true,
        PlanItem::PreviewStroke(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_suffix_with_associative_cache(
    params: &TileComposeParams<'_>,
    layer_id: u8,
    suffix_items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    cache: &mut SplitCacheRef<'_>,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    const MIN_CACHEABLE_RUN: usize = 8;
    let mut pos = 0usize;
    let mut band_idx = 1u32;
    while pos < suffix_items.len() {
        if is_static_src_over(params.index, &suffix_items[pos].1) {
            let start = pos;
            while pos < suffix_items.len() && is_static_src_over(params.index, &suffix_items[pos].1) {
                pos += 1;
            }
            let slice = suffix_items.get(start..pos).unwrap_or_default();
            if slice.len() >= MIN_CACHEABLE_RUN {
                let key =
                    SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, band_idx, slice) };
                if let Some(hit) = cache.get(&key) {
                    src_over_layer(layer, &hit);
                } else {
                    let mut band = vec![[0.0f32; 4]; TILE_PIXELS];
                    let mut run_pending = BTreeSet::new();
                    let ok = run_plan_items(params, slice, &mut band, &mut run_pending, rendered_objects, brush_work, resolve_media)?;
                    if !ok {
                        return Ok(false);
                    }
                    src_over_layer(layer, &band);
                    if run_pending.is_empty() {
                        cache.insert(key, Arc::new(band));
                    } else {
                        pending_assets.extend(run_pending);
                    }
                }
                band_idx = band_idx.saturating_add(1);
                continue;
            }
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
        } else {
            let slice = suffix_items.get(pos..pos + 1).unwrap_or_default();
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
            pos += 1;
        }
    }
    Ok(true)
}

fn hash_items_metadata(h: &mut blake3::Hasher, index: &WorldSceneIndex, run: &[(ChronologicalKey, PlanItem)]) {
    h.update(&(run.len() as u64).to_le_bytes());
    for (ckey, item) in run {
        h.update(&ckey.created_rev.to_le_bytes());
        h.update(&[ckey.kind_rank]);
        if let Some(dev) = ckey.device {
            h.update(&[1u8]);
            h.update(dev.as_str().as_bytes());
        } else {
            h.update(&[0u8]);
        }
        h.update(&ckey.object_id);
        match item {
            PlanItem::DirectStroke(id) => {
                h.update(&[1u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Stroke(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::DirectMedia(id) => {
                h.update(&[2u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Media(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::DirectPatch(id) => {
                h.update(&[5u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Patch(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::Summary(skey, epoch) => {
                h.update(&[3u8, epoch.layer, skey.level]);
                h.update(&skey.cx.to_le_bytes());
                h.update(&skey.cy.to_le_bytes());
                h.update(&epoch.min_rev.to_le_bytes());
                h.update(&epoch.max_rev.to_le_bytes());
                h.update(&epoch.object_count.to_le_bytes());
                for &(idx, px) in &epoch.cells {
                    h.update(&[idx]);
                    for ch in px {
                        h.update(&ch.to_bits().to_le_bytes());
                    }
                }
            }
            PlanItem::PreviewStroke(_) => {
                h.update(&[4u8]);
            }
        }
    }
}

fn hash_layer_static_run(index: &WorldSceneIndex, layer_id: u8, band_index: u32, run: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"static-layer-run-v3:");
    h.update(&[layer_id]);
    h.update(&band_index.to_le_bytes());
    hash_items_metadata(&mut h, index, run);
    *h.finalize().as_bytes()
}

fn run_plan_items(
    params: &TileComposeParams<'_>,
    items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    for (step, (_, item)) in items.iter().enumerate() {
        if (step % CANCEL_STROKE_STRIDE) == 0 && params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        match item {
            PlanItem::DirectStroke(id) => {
                if let Some(shared) = params.index.world().strokes.get(id) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                }
            }
            PlanItem::PreviewStroke(pidx) => {
                if let Some(shared) = params.previews.get(*pidx) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                }
            }
            PlanItem::DirectMedia(id) => {
                if let Some(shared) = params.index.world().media.get(id) {
                    composite_media_in_tile(shared, params.tile, params.elapsed_ms, pending_assets, resolve_media, layer, rendered_objects)?;
                }
            }
            PlanItem::DirectPatch(id) => {
                if let Some(shared) = params.index.world().patches.get(id) {
                    composite_patch_in_tile(shared, params.tile, params.patch_assets, pending_assets, layer, rendered_objects)?;
                }
            }
            PlanItem::Summary(skey, epoch) => {
                composite_summary_in_tile(*skey, epoch, params.tile, layer);
                *rendered_objects = rendered_objects.saturating_add(1);
            }
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn composite_stroke_in_tile(
    stroke: &Stroke,
    tile: TileKey,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    allow_parallel: bool,
    cancel: Option<&AtomicBool>,
    brush_work: &mut u64,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            composite_brush_onto_layer(live_raster, layer, TILE_PHYSICAL, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
            return Ok(());
        }
        let mut local_work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut local_work, MAX_BRUSH_WORK_SAMPLES, allow_parallel, cancel)? {
            *brush_work = brush_work.saturating_add(local_work);
            composite_brush_onto_layer(&raster, layer, TILE_PHYSICAL, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
        }
    } else if rasterize_legacy_stroke_in_tile(stroke, tile, layer)? {
        *rendered_objects = rendered_objects.saturating_add(1);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bilinear RasterPatch (`Blend` & `Fill`) and `LiveBlendPreview` compositing
// ---------------------------------------------------------------------------

#[inline]
fn sample_gray8_bilinear(gray: &[u8], w: u32, h: u32, fx: f64, fy: f64) -> f32 {
    if w == 0 || h == 0 {
        return 0.0;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let g = |x: usize, y: usize| -> f32 { gray.get(y.saturating_mul(ws).saturating_add(x)).copied().map_or(0.0, |v| f32::from(v) / 255.0) };
    let v00 = g(x0, y0);
    let v10 = g(x1, y0);
    let v01 = g(x0, y1);
    let v11 = g(x1, y1);
    let top = v00 + (v10 - v00) * tx;
    let bot = v01 + (v11 - v01) * tx;
    (top + (bot - top) * ty).clamp(0.0, 1.0)
}

#[inline]
fn sample_premul_rgba8_bilinear(rgba: &[u8], w: u32, h: u32, fx: f64, fy: f64) -> [f32; 4] {
    if w == 0 || h == 0 {
        return [0.0; 4];
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let px = |x: usize, y: usize| -> [f32; 4] {
        let off = y.saturating_mul(ws).saturating_add(x).saturating_mul(4);
        match rgba.get(off..off + 4) {
            Some(c) => {
                let a = f32::from(c[3]) / 255.0;
                [(f32::from(c[0]) / 255.0).min(a), (f32::from(c[1]) / 255.0).min(a), (f32::from(c[2]) / 255.0).min(a), a]
            }
            None => [0.0; 4],
        }
    };
    bilerp4(px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1), tx, ty)
}

#[inline]
fn sample_f32_bilinear(buf: &[f32], w: u32, h: u32, fx: f64, fy: f64) -> f32 {
    if w == 0 || h == 0 {
        return 0.0;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let g = |x: usize, y: usize| -> f32 { buf.get(y.saturating_mul(ws).saturating_add(x)).copied().filter(|v| v.is_finite()).unwrap_or(0.0).clamp(0.0, 1.0) };
    let v00 = g(x0, y0);
    let v10 = g(x1, y0);
    let v01 = g(x0, y1);
    let v11 = g(x1, y1);
    let top = v00 + (v10 - v00) * tx;
    let bot = v01 + (v11 - v01) * tx;
    (top + (bot - top) * ty).clamp(0.0, 1.0)
}

#[inline]
fn sample_premul_f32_bilinear(buf: &[[f32; 4]], w: u32, h: u32, fx: f64, fy: f64) -> [f32; 4] {
    if w == 0 || h == 0 {
        return [0.0; 4];
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let px = |x: usize, y: usize| -> [f32; 4] {
        match buf.get(y.saturating_mul(ws).saturating_add(x)) {
            Some(p) => {
                let a = if p[3].is_finite() { p[3].clamp(0.0, 1.0) } else { 0.0 };
                let ch = |v: f32| if v.is_finite() { v.clamp(0.0, a) } else { 0.0 };
                [ch(p[0]), ch(p[1]), ch(p[2]), a]
            }
            None => [0.0; 4],
        }
    };
    bilerp4(px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1), tx, ty)
}

#[inline]
fn bilerp4(p00: [f32; 4], p10: [f32; 4], p01: [f32; 4], p11: [f32; 4], tx: f32, ty: f32) -> [f32; 4] {
    let mut out = [0.0f32; 4];
    for c in 0..4 {
        let top = p00[c] + (p10[c] - p00[c]) * tx;
        let bot = p01[c] + (p11[c] - p01[c]) * tx;
        out[c] = top + (bot - top) * ty;
    }
    let a = out[3].clamp(0.0, 1.0);
    [out[0].clamp(0.0, a), out[1].clamp(0.0, a), out[2].clamp(0.0, a), a]
}

struct PatchTileBounds {
    start_x: f64,
    start_y: f64,
    size_x: f64,
    size_y: f64,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
}

#[inline]
fn patch_tile_bounds(patch: &RasterPatch, tile: TileKey) -> Result<Option<PatchTileBounds>> {
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let p0 = coordinates::point(&patch.anchor, patch.offset).map_err(|e| err(e.to_string()))?;
    let p1 = coordinates::point(&patch.anchor, [patch.offset[0] + patch.width, patch.offset[1] + patch.height]).map_err(|e| err(e.to_string()))?;
    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return Ok(None);
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return Ok(None);
    }
    Ok(Some(PatchTileBounds { start_x, start_y, size_x, size_y, x0, x1, y0, y1 }))
}

#[inline]
fn blend_replace_lerp(dst: &mut [f32; 4], patch_premul: [f32; 4], mask: f32) {
    let m = mask.clamp(0.0, 1.0);
    if m <= 0.0 {
        return;
    }
    let pa = patch_premul[3].clamp(0.0, 1.0);
    let pr = patch_premul[0].clamp(0.0, pa);
    let pg = patch_premul[1].clamp(0.0, pa);
    let pb = patch_premul[2].clamp(0.0, pa);
    let inv = 1.0 - m;
    let a = (dst[3] * inv + pa * m).clamp(0.0, 1.0);
    dst[0] = (dst[0] * inv + pr * m).clamp(0.0, a);
    dst[1] = (dst[1] * inv + pg * m).clamp(0.0, a);
    dst[2] = (dst[2] * inv + pb * m).clamp(0.0, a);
    dst[3] = a;
}

#[inline]
fn fill_src_over(dst: &mut [f32; 4], color: Srgba, mask: f32) {
    let m = mask.clamp(0.0, 1.0);
    let src_a = (color.rgba[3].clamp(0.0, 1.0) * m).clamp(0.0, 1.0);
    if src_a <= 0.0 {
        return;
    }
    let sr = color.rgba[0].clamp(0.0, 1.0) * src_a;
    let sg = color.rgba[1].clamp(0.0, 1.0) * src_a;
    let sb = color.rgba[2].clamp(0.0, 1.0) * src_a;
    let inv = 1.0 - src_a;
    let a = (src_a + dst[3] * inv).clamp(0.0, 1.0);
    dst[0] = (sr + dst[0] * inv).clamp(0.0, a);
    dst[1] = (sg + dst[1] * inv).clamp(0.0, a);
    dst[2] = (sb + dst[2] * inv).clamp(0.0, a);
    dst[3] = a;
}

fn composite_patch_in_tile(
    shared: &SharedPatch,
    tile: TileKey,
    patch_assets: Option<&PatchAssetResolver<'_>>,
    pending_assets: &mut BTreeSet<AssetHash>,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    let patch = &shared.patch;
    let Some(PatchTileBounds { start_x, start_y, size_x, size_y, x0, x1, y0, y1 }) = patch_tile_bounds(patch, tile)? else {
        return Ok(());
    };
    let Some(resolve) = patch_assets else {
        for (hash, _) in patch.asset_hashes() {
            pending_assets.insert(hash);
        }
        return Ok(());
    };

    match &patch.kind {
        PatchKind::Blend { asset, mask_asset, .. } => {
            let rgba_opt = resolve(*asset, PatchAssetRole::Rgba8)?;
            let mask_opt = resolve(*mask_asset, PatchAssetRole::Gray8)?;
            let mut missing = false;
            let rgba = match rgba_opt {
                Some(DecodedPatchAsset::Rgba(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => Some(f),
                _ => {
                    pending_assets.insert(*asset);
                    missing = true;
                    None
                }
            };
            let mask = match mask_opt {
                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => Some(f),
                _ => {
                    pending_assets.insert(*mask_asset);
                    missing = true;
                    None
                }
            };
            if missing {
                return Ok(());
            }
            let (Some(rgba), Some(mask)) = (rgba, mask) else {
                return Ok(());
            };
            let pw_f = f64::from(patch.pixel_w);
            let ph_f = f64::from(patch.pixel_h);
            for py in y0..y1 {
                let v = (py as f64 + 0.5 - start_y) / size_y;
                if !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fy = v * ph_f - 0.5;
                let row_base = py * SIDE;
                for px in x0..x1 {
                    let u = (px as f64 + 0.5 - start_x) / size_x;
                    if !(0.0..1.0).contains(&u) {
                        continue;
                    }
                    let fx = u * pw_f - 0.5;
                    let m = sample_gray8_bilinear(&mask.gray, mask.width, mask.height, fx, fy);
                    if m <= 0.0 {
                        continue;
                    }
                    let p = sample_premul_rgba8_bilinear(&rgba.rgba, rgba.width, rgba.height, fx, fy);
                    if let Some(dst) = layer.get_mut(row_base + px) {
                        blend_replace_lerp(dst, p, m);
                    }
                }
            }
            *rendered_objects = rendered_objects.saturating_add(1);
        }
        PatchKind::Fill { color, mask_asset, .. } => {
            let mask = match resolve(*mask_asset, PatchAssetRole::Gray8)? {
                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => f,
                _ => {
                    pending_assets.insert(*mask_asset);
                    return Ok(());
                }
            };
            let pw_f = f64::from(patch.pixel_w);
            let ph_f = f64::from(patch.pixel_h);
            for py in y0..y1 {
                let v = (py as f64 + 0.5 - start_y) / size_y;
                if !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fy = v * ph_f - 0.5;
                let row_base = py * SIDE;
                for px in x0..x1 {
                    let u = (px as f64 + 0.5 - start_x) / size_x;
                    if !(0.0..1.0).contains(&u) {
                        continue;
                    }
                    let fx = u * pw_f - 0.5;
                    let m = sample_gray8_bilinear(&mask.gray, mask.width, mask.height, fx, fy);
                    if m <= 0.0 {
                        continue;
                    }
                    if let Some(dst) = layer.get_mut(row_base + px) {
                        fill_src_over(dst, *color, m);
                    }
                }
            }
            *rendered_objects = rendered_objects.saturating_add(1);
        }
    }
    Ok(())
}

fn composite_live_blend_in_tile(live: &LiveBlendPreview<'_>, tile: TileKey, layer: &mut [[f32; 4]]) {
    let expected = (live.pixel_w as usize).saturating_mul(live.pixel_h as usize);
    if live.pixel_w == 0 || live.pixel_h == 0 || live.premul_rgba.len() != expected || live.mask.len() != expected {
        return;
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let start_x = Double::integer(live.world_rect.min_x - ox).div(pt_d).value();
    let start_y = Double::integer(live.world_rect.min_y - oy).div(pt_d).value();
    let end_x = Double::integer(live.world_rect.max_x - ox).div(pt_d).value();
    let end_y = Double::integer(live.world_rect.max_y - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return;
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let pw_f = f64::from(live.pixel_w);
    let ph_f = f64::from(live.pixel_h);
    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let fy = v * ph_f - 0.5;
        let row_base = py * SIDE;
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let fx = u * pw_f - 0.5;
            let m = sample_f32_bilinear(live.mask, live.pixel_w, live.pixel_h, fx, fy);
            if m <= 0.0 {
                continue;
            }
            let p = sample_premul_f32_bilinear(live.premul_rgba, live.pixel_w, live.pixel_h, fx, fy);
            if let Some(dst) = layer.get_mut(row_base + px) {
                blend_replace_lerp(dst, p, m);
            }
        }
    }
}

/// Exact tile-space antialiased round-capsule rasterizer for legacy (`brush: None`) strokes.
/// Handles both normal scale and `10^24×` deep-zoom ancestor strokes cleanly in `106`-bit `Double`.
fn compute_legacy_stroke_coverage(stroke: &Stroke, tile: TileKey) -> Result<Option<Vec<f32>>> {
    if stroke.points.is_empty() {
        return Ok(None);
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
    let pt_d = Double::integer(pt);
    let scale = Double::integer(anchor_unit).div(pt_d).value();
    if !scale.is_finite() || scale <= 0.0 {
        return Ok(None);
    }
    let width = stroke.width * scale;
    if !width.is_finite() || width <= 0.0 {
        return Ok(None);
    }

    let worlds: Vec<photocraft_scene::Point> =
        stroke.points.iter().map(|p| coordinates::point(&stroke.anchor, *p)).collect::<std::result::Result<_, _>>().map_err(|e| err(e.to_string()))?;

    let mut cov = vec![0.0f32; TILE_PIXELS];
    let mut touched = false;

    if width > 2048.0 {
        let radius = Double::integer(anchor_unit).mul(Double::scalar(stroke.width * 0.5)).div(pt_d);
        if worlds.len() == 1 {
            if let Some(&w0) = worlds.first() {
                touched |= raster_huge_capsule(w0, w0, ox, oy, pt_d, radius, &mut cov);
            }
        } else {
            for pair in worlds.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_huge_capsule(*a, *b, ox, oy, pt_d, radius, &mut cov);
                }
            }
        }
    } else {
        let pts: Vec<[f64; 2]> =
            worlds.iter().map(|w| [Double::integer(w.x.0 - ox).div(pt_d).value(), Double::integer(w.y.0 - oy).div(pt_d).value()]).collect();
        let outer = if width < 1.0 { 1.0 } else { width * 0.5 + 0.5 };
        let sub_scale = if width < 1.0 { width } else { 1.0 };
        if pts.len() == 1 {
            if let Some(&p) = pts.first() {
                touched |= raster_capsule_f64(p, p, outer, sub_scale, &mut cov);
            }
        } else {
            for pair in pts.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_capsule_f64(*a, *b, outer, sub_scale, &mut cov);
                }
            }
        }
    }

    Ok(touched.then_some(cov))
}

fn rasterize_legacy_stroke_in_tile(stroke: &Stroke, tile: TileKey, layer: &mut [[f32; 4]]) -> Result<bool> {
    let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? else {
        return Ok(false);
    };
    let color = stroke.color.rgba;
    for (dst, &c) in layer.iter_mut().zip(&cov) {
        if c <= 0.0 {
            continue;
        }
        if stroke.erase {
            let inv = 1.0 - c;
            for ch in dst.iter_mut() {
                *ch *= inv;
            }
        } else {
            let a = (c * color[3]).clamp(0.0, 1.0);
            let inv = 1.0 - a;
            dst[0] = color[0] * a + dst[0] * inv;
            dst[1] = color[1] * a + dst[1] * inv;
            dst[2] = color[2] * a + dst[2] * inv;
            dst[3] = a + dst[3] * inv;
        }
    }
    Ok(true)
}

fn raster_capsule_f64(a: [f64; 2], b: [f64; 2], outer: f64, sub_scale: f64, cov: &mut [f32]) -> bool {
    let min_x = (a[0].min(b[0]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_x = (a[0].max(b[0]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let min_y = (a[1].min(b[1]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_y = (a[1].max(b[1]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if min_x >= max_x || min_y >= max_y {
        return false;
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    let outer2 = outer * outer;
    let mut touched = false;
    for py in min_y..max_y {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in min_x..max_x {
            let x = px as f64 + 0.5;
            let d2 = if len2 <= 1e-18 {
                let rx = x - a[0];
                let ry = y - a[1];
                rx * rx + ry * ry
            } else {
                let t = (((x - a[0]) * dx + (y - a[1]) * dy) / len2).clamp(0.0, 1.0);
                let rx = x - (a[0] + dx * t);
                let ry = y - (a[1] + dy * t);
                rx * rx + ry * ry
            };
            if d2 >= outer2 {
                continue;
            }
            let c = ((outer - d2.sqrt()).clamp(0.0, 1.0) * sub_scale) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

/// Exact `106`-bit `Double` capsule distance against a `260×260` tile for huge ancestor strokes.
fn raster_huge_capsule(wa: photocraft_scene::Point, wb: photocraft_scene::Point, ox: i128, oy: i128, pt_d: Double, radius: Double, cov: &mut [f32]) -> bool {
    let ax = Double::integer(wa.x.0 - ox).div(pt_d);
    let ay = Double::integer(wa.y.0 - oy).div(pt_d);
    let bx = Double::integer(wb.x.0 - ox).div(pt_d);
    let by = Double::integer(wb.y.0 - oy).div(pt_d);
    let dx = bx.sub(ax);
    let dy = by.sub(ay);
    let len2 = dx.mul(dx).add(dy.mul(dy));
    let len_val = len2.value();

    let dist_at = |x: f64, y: f64| -> f64 {
        let px = Double::scalar(x);
        let py = Double::scalar(y);
        let (rx, ry) = if len_val <= 1e-18 {
            (px.sub(ax), py.sub(ay))
        } else {
            let num = px.sub(ax).mul(dx).add(py.sub(ay).mul(dy));
            let t = num.div(len2).value().clamp(0.0, 1.0);
            let td = Double::scalar(t);
            (px.sub(ax.add(dx.mul(td))), py.sub(ay.add(dy.mul(td))))
        };
        let d2 = rx.mul(rx).add(ry.mul(ry)).value();
        if d2 <= 0.0 { 0.0 } else { d2.sqrt() }
    };

    let r_val = radius.value();
    let s = f64::from(TILE_PHYSICAL);
    let c0 = dist_at(0.5, 0.5);
    let c1 = dist_at(s - 0.5, 0.5);
    let c2 = dist_at(0.5, s - 0.5);
    let c3 = dist_at(s - 0.5, s - 0.5);
    let max_c = c0.max(c1).max(c2).max(c3);
    let min_c = c0.min(c1).min(c2).min(c3);
    if max_c <= r_val - 1.0 {
        cov.fill(1.0);
        return true;
    }
    let tile_diag = s * std::f64::consts::SQRT_2;
    if min_c >= r_val + tile_diag + 2.0 {
        return false;
    }

    let outer = r_val + 0.5;
    let mut touched = false;
    for py in 0..SIDE {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in 0..SIDE {
            let d = dist_at(px as f64 + 0.5, y);
            if d >= outer {
                continue;
            }
            let c = (outer - d).clamp(0.0, 1.0) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

fn composite_media_in_tile(
    shared: &SharedMedia,
    tile: TileKey,
    elapsed_ms: u64,
    pending_assets: &mut BTreeSet<AssetHash>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    let media = &shared.media;
    let (_, descriptor) = media.frame_at(elapsed_ms).map_err(|e| err(e.to_string()))?;
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let p0 = coordinates::point(&media.anchor, media.offset).map_err(|e| err(e.to_string()))?;
    let p1 = coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(|e| err(e.to_string()))?;
    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return Ok(());
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return Ok(());
    }

    let Some(frame) = resolve_media(descriptor)? else {
        pending_assets.insert(descriptor.hash);
        return Ok(());
    };
    if frame.width == 0 || frame.height == 0 {
        return Ok(());
    }

    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let sy = ((v * f64::from(frame.height)).floor() as usize).min(frame.height.saturating_sub(1) as usize);
        let row_base = py * SIDE;
        let src_row = sy.saturating_mul(frame.width as usize);
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let sx = ((u * f64::from(frame.width)).floor() as usize).min(frame.width.saturating_sub(1) as usize);
            let off = src_row.saturating_add(sx).saturating_mul(4);
            let Some(src) = frame.rgba.get(off..off + 4) else { continue };
            let a = f32::from(src[3]) / 255.0;
            if a <= 0.0 {
                continue;
            }
            let inv = 1.0 - a;
            if let Some(dst) = layer.get_mut(row_base + px) {
                dst[0] = f32::from(src[0]) / 255.0 * a + dst[0] * inv;
                dst[1] = f32::from(src[1]) / 255.0 * a + dst[1] * inv;
                dst[2] = f32::from(src[2]) / 255.0 * a + dst[2] * inv;
                dst[3] = a + dst[3] * inv;
            }
        }
    }
    *rendered_objects = rendered_objects.saturating_add(1);
    Ok(())
}

fn composite_summary_in_tile(skey: SummaryKey, epoch: &SummaryEpoch, tile: TileKey, layer: &mut [[f32; 4]]) {
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_f = pt as f64;
    if pt_f <= 0.0 {
        return;
    }
    for &(sub_idx, px) in &epoch.cells {
        if px[3] <= 0.0 {
            continue;
        }
        let rect = skey.subcell_rect(sub_idx);
        let sx0 = ((rect.min_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy0 = ((rect.min_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sx1 = ((rect.max_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy1 = ((rect.max_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let ix0 = sx0.floor() as usize;
        let ix1 = (sx1.ceil() as usize).min(SIDE);
        let iy0 = sy0.floor() as usize;
        let iy1 = (sy1.ceil() as usize).min(SIDE);
        for py in iy0..iy1 {
            let oy_frac = (sy1.min((py + 1) as f64) - sy0.max(py as f64)).clamp(0.0, 1.0) as f32;
            let row = py * SIDE;
            for pxx in ix0..ix1 {
                let ox_frac = (sx1.min((pxx + 1) as f64) - sx0.max(pxx as f64)).clamp(0.0, 1.0) as f32;
                let w = ox_frac * oy_frac;
                if w <= 0.0 {
                    continue;
                }
                let sa = (px[3] * w).clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                if let Some(dst) = layer.get_mut(row + pxx) {
                    dst[0] = (px[0] * w + dst[0] * inv).clamp(0.0, 1.0);
                    dst[1] = (px[1] * w + dst[1] * inv).clamp(0.0, 1.0);
                    dst[2] = (px[2] * w + dst[2] * inv).clamp(0.0, 1.0);
                    dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                }
            }
        }
    }
}

#[inline]
fn src_over_layer(dst: &mut [[f32; 4]], src: &[[f32; 4]]) {
    for (d, s) in dst.iter_mut().zip(src) {
        let a = s[3];
        if a <= 0.0 {
            continue;
        }
        let inv = 1.0 - a;
        let out_a = (a + d[3] * inv).clamp(0.0, 1.0);
        d[0] = (s[0] + d[0] * inv).clamp(0.0, out_a);
        d[1] = (s[1] + d[1] * inv).clamp(0.0, out_a);
        d[2] = (s[2] + d[2] * inv).clamp(0.0, out_a);
        d[3] = out_a;
    }
}

#[inline]
fn src_over_layer_opacity(dst: &mut [[f32; 4]], src: &[[f32; 4]], opacity: f32) {
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.0 {
        return;
    }
    if (op - 1.0).abs() <= 1e-6 {
        src_over_layer(dst, src);
        return;
    }
    for (d, s) in dst.iter_mut().zip(src) {
        let a = (s[3] * op).clamp(0.0, 1.0);
        if a <= 0.0 {
            continue;
        }
        let inv = 1.0 - a;
        let out_a = (a + d[3] * inv).clamp(0.0, 1.0);
        d[0] = (s[0] * op + d[0] * inv).clamp(0.0, out_a);
        d[1] = (s[1] * op + d[1] * inv).clamp(0.0, out_a);
        d[2] = (s[2] * op + d[2] * inv).clamp(0.0, out_a);
        d[3] = out_a;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_color::BlendMode;
    use photocraft_paint::presets;
    use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState};
    use photocraft_scene::spatial::select_target_lod;
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Viewport};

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
}

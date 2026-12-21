use super::err;
use crate::Result;
use photocraft_codecs::{ChannelLayout, DecodeOptions, EncodeOptions, Format, Image, Limits as CodecLimits, SampleType};
use photocraft_color::BlendMode;
use photocraft_paint::{
    BrushSettings, ColorDynamics, Control, DualBrush, Dynamic, GrayTile, MaskMode, Pattern, PatternStyle, Pose, ResponseCurve, Scattering, ShapeDynamics,
    Smoothing, TipShape, Transfer,
    procedural::{bristle_tip, chalk_tip, charcoal_tip, grass_tip, leaf_tip, rake_tip, spatter_tip, sponge_tip, star_tip},
    tile::{b64_decode, b64_encode},
};
use photocraft_scene::Stroke;
use photocraft_scene::brush::{
    BrushBlendMode, BrushColorDynamics, BrushControl, BrushDual, BrushDynamic, BrushMaskMode, BrushPattern, BrushPatternStyle, BrushPose, BrushScattering,
    BrushShapeDynamics, BrushSmoothing, BrushTexture, BrushTip, BrushTransfer, MAX_BRUSH_SIZE, MAX_PREVIEW_B64_BYTES, MAX_SAMPLED_B64_BYTES, MAX_SAMPLED_SIDE,
    MIN_BRUSH_SIZE, ProceduralTipStyle, STROKE_BRUSH_SCHEMA, StrokeBrush,
};
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Built-in procedural tip catalog & bidirectional BrushSettings <-> StrokeBrush
// ---------------------------------------------------------------------------

struct ProceduralEntry {
    style: ProceduralTipStyle,
    size: u32,
    seed: u32,
    param: u32,
    tile: GrayTile,
}

pub(super) fn generate_procedural_tip(style: ProceduralTipStyle, size: u32, seed: u32, param: u32) -> GrayTile {
    let n = size.clamp(8, 256);
    let p = param.min(256);
    match style {
        ProceduralTipStyle::Chalk => chalk_tip(n, seed),
        ProceduralTipStyle::Charcoal => charcoal_tip(n, seed),
        ProceduralTipStyle::Bristle => bristle_tip(n, seed),
        ProceduralTipStyle::Rake => rake_tip(n, seed, p.max(1)),
        ProceduralTipStyle::Sponge => sponge_tip(n, seed),
        ProceduralTipStyle::Spatter => spatter_tip(n, seed, p.max(1)),
        ProceduralTipStyle::Leaf => leaf_tip(n),
        ProceduralTipStyle::Grass => grass_tip(n, seed, p.max(1)),
        ProceduralTipStyle::Star => star_tip(n),
    }
}

fn builtin_procedural_catalog() -> &'static [ProceduralEntry] {
    static CATALOG: OnceLock<Vec<ProceduralEntry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let specs: &[(ProceduralTipStyle, u32, u32, u32)] = &[
            (ProceduralTipStyle::Chalk, 64, 7, 0),
            (ProceduralTipStyle::Charcoal, 64, 4, 0),
            (ProceduralTipStyle::Chalk, 64, 31, 0),
            (ProceduralTipStyle::Bristle, 64, 5, 0),
            (ProceduralTipStyle::Rake, 64, 3, 7),
            (ProceduralTipStyle::Bristle, 64, 41, 0),
            (ProceduralTipStyle::Sponge, 96, 8, 0),
            (ProceduralTipStyle::Spatter, 64, 11, 14),
            (ProceduralTipStyle::Spatter, 64, 77, 40),
            (ProceduralTipStyle::Leaf, 64, 0, 0),
            (ProceduralTipStyle::Grass, 96, 6, 11),
            (ProceduralTipStyle::Star, 64, 0, 0),
            (ProceduralTipStyle::Sponge, 64, 19, 0),
            (ProceduralTipStyle::Spatter, 48, 23, 20),
            (ProceduralTipStyle::Chalk, 64, 17, 0),
            (ProceduralTipStyle::Rake, 64, 23, 5),
        ];
        specs
            .iter()
            .map(|&(style, size, seed, param)| ProceduralEntry { style, size, seed, param, tile: generate_procedural_tip(style, size, seed, param) })
            .collect()
    })
}

fn match_builtin_procedural(tile: &GrayTile) -> Option<(ProceduralTipStyle, u32, u32, u32)> {
    for entry in builtin_procedural_catalog() {
        if tile.width == entry.tile.width && tile.height == entry.tile.height && tile.data == entry.tile.data {
            return Some((entry.style, entry.size, entry.seed, entry.param));
        }
    }
    None
}

fn encode_gray_tile_png(tile: &GrayTile, max_side: u16, max_b64: usize) -> Result<(u16, u16, String)> {
    if !tile.is_valid() {
        return Err(err("Invalid brush bitmap tile"));
    }
    let mut side = u32::from(max_side.min(MAX_SAMPLED_SIDE)).max(8);
    loop {
        let scaled = if tile.width > side || tile.height > side { tile.preview(side) } else { tile.clone() };
        let pixels: Vec<u8> = scaled.data.iter().map(|&v| ((u32::from(v) + 128) / 257) as u8).collect();
        let img = Image::from_u8(scaled.width, scaled.height, ChannelLayout::Gray, pixels).map_err(|e| err(e.to_string()))?;
        let png = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).map_err(|e| err(e.to_string()))?;
        let b64 = b64_encode(&png);
        if b64.len() <= max_b64 {
            let w = u16::try_from(scaled.width).map_err(|_| err("Brush bitmap width overflow"))?;
            let h = u16::try_from(scaled.height).map_err(|_| err("Brush bitmap height overflow"))?;
            return Ok((w, h, b64));
        }
        if side <= 16 {
            return Err(err("Custom brush bitmap exceeds shared-canvas transfer limit"));
        }
        side = (side / 2).max(16);
    }
}

pub(super) fn decode_gray_tile_png(width: u16, height: u16, png_b64: &str) -> Result<GrayTile> {
    let bytes = b64_decode(png_b64).ok_or_else(|| err("Invalid brush bitmap base64"))?;
    let opts = DecodeOptions {
        limits: CodecLimits {
            max_width: u32::from(MAX_SAMPLED_SIDE),
            max_height: u32::from(MAX_SAMPLED_SIDE),
            max_pixels: u64::from(MAX_SAMPLED_SIDE) * u64::from(MAX_SAMPLED_SIDE),
            max_alloc: 4 * 1024 * 1024,
        },
        ..Default::default()
    };
    let img = photocraft_codecs::decode_as_with(Format::Png, &bytes, &opts).map_err(|e| err(format!("Invalid brush bitmap PNG: {e}")))?;
    if img.width() != u32::from(width) || img.height() != u32::from(height) || img.layout() != ChannelLayout::Gray || img.sample_type() != SampleType::U8 {
        return Err(err("Brush bitmap PNG dimensions or format do not match declaration"));
    }
    let raw = img.as_u8().ok_or_else(|| err("Brush bitmap is not 8-bit grayscale"))?;
    let data: Vec<u16> = raw.iter().map(|&v| u16::from(v) * 257).collect();
    let tile = GrayTile { width: u32::from(width), height: u32::from(height), data: data.into() };
    if !tile.is_valid() {
        return Err(err("Decoded brush bitmap has invalid dimensions"));
    }
    Ok(tile)
}

pub fn blend_mode_from_paint(mode: BlendMode) -> BrushBlendMode {
    match mode {
        BlendMode::PassThrough | BlendMode::Normal => BrushBlendMode::Normal,
        BlendMode::Dissolve => BrushBlendMode::Dissolve,
        BlendMode::Darken => BrushBlendMode::Darken,
        BlendMode::Multiply => BrushBlendMode::Multiply,
        BlendMode::ColorBurn => BrushBlendMode::ColorBurn,
        BlendMode::LinearBurn => BrushBlendMode::LinearBurn,
        BlendMode::DarkerColor => BrushBlendMode::DarkerColor,
        BlendMode::Lighten => BrushBlendMode::Lighten,
        BlendMode::Screen => BrushBlendMode::Screen,
        BlendMode::ColorDodge => BrushBlendMode::ColorDodge,
        BlendMode::LinearDodge => BrushBlendMode::LinearDodge,
        BlendMode::LighterColor => BrushBlendMode::LighterColor,
        BlendMode::Overlay => BrushBlendMode::Overlay,
        BlendMode::SoftLight => BrushBlendMode::SoftLight,
        BlendMode::HardLight => BrushBlendMode::HardLight,
        BlendMode::VividLight => BrushBlendMode::VividLight,
        BlendMode::LinearLight => BrushBlendMode::LinearLight,
        BlendMode::PinLight => BrushBlendMode::PinLight,
        BlendMode::HardMix => BrushBlendMode::HardMix,
        BlendMode::Difference => BrushBlendMode::Difference,
        BlendMode::Exclusion => BrushBlendMode::Exclusion,
        BlendMode::Subtract => BrushBlendMode::Subtract,
        BlendMode::Divide => BrushBlendMode::Divide,
        BlendMode::Hue => BrushBlendMode::Hue,
        BlendMode::Saturation => BrushBlendMode::Saturation,
        BlendMode::Color => BrushBlendMode::Color,
        BlendMode::Luminosity => BrushBlendMode::Luminosity,
        BlendMode::Reflect => BrushBlendMode::Reflect,
        BlendMode::Glow => BrushBlendMode::Glow,
        BlendMode::Negation => BrushBlendMode::Negation,
        BlendMode::Xor => BrushBlendMode::Xor,
        BlendMode::PaintNetColorBurn => BrushBlendMode::PaintNetColorBurn,
        BlendMode::PaintNetColorDodge => BrushBlendMode::PaintNetColorDodge,
    }
}

pub fn blend_mode_to_paint(mode: BrushBlendMode) -> BlendMode {
    match mode {
        BrushBlendMode::Normal => BlendMode::Normal,
        BrushBlendMode::Dissolve => BlendMode::Dissolve,
        BrushBlendMode::Darken => BlendMode::Darken,
        BrushBlendMode::Multiply => BlendMode::Multiply,
        BrushBlendMode::ColorBurn => BlendMode::ColorBurn,
        BrushBlendMode::LinearBurn => BlendMode::LinearBurn,
        BrushBlendMode::DarkerColor => BlendMode::DarkerColor,
        BrushBlendMode::Lighten => BlendMode::Lighten,
        BrushBlendMode::Screen => BlendMode::Screen,
        BrushBlendMode::ColorDodge => BlendMode::ColorDodge,
        BrushBlendMode::LinearDodge => BlendMode::LinearDodge,
        BrushBlendMode::LighterColor => BlendMode::LighterColor,
        BrushBlendMode::Overlay => BlendMode::Overlay,
        BrushBlendMode::SoftLight => BlendMode::SoftLight,
        BrushBlendMode::HardLight => BlendMode::HardLight,
        BrushBlendMode::VividLight => BlendMode::VividLight,
        BrushBlendMode::LinearLight => BlendMode::LinearLight,
        BrushBlendMode::PinLight => BlendMode::PinLight,
        BrushBlendMode::HardMix => BlendMode::HardMix,
        BrushBlendMode::Difference => BlendMode::Difference,
        BrushBlendMode::Exclusion => BlendMode::Exclusion,
        BrushBlendMode::Subtract => BlendMode::Subtract,
        BrushBlendMode::Divide => BlendMode::Divide,
        BrushBlendMode::Hue => BlendMode::Hue,
        BrushBlendMode::Saturation => BlendMode::Saturation,
        BrushBlendMode::Color => BlendMode::Color,
        BrushBlendMode::Luminosity => BlendMode::Luminosity,
        BrushBlendMode::Reflect => BlendMode::Reflect,
        BrushBlendMode::Glow => BlendMode::Glow,
        BrushBlendMode::Negation => BlendMode::Negation,
        BrushBlendMode::Xor => BlendMode::Xor,
        BrushBlendMode::PaintNetColorBurn => BlendMode::PaintNetColorBurn,
        BrushBlendMode::PaintNetColorDodge => BlendMode::PaintNetColorDodge,
    }
}

/// Exhaustive 1:1 converter from shared-canvas [`photocraft_scene::shared::LayerBlendMode`]
/// to [`photocraft_color::BlendMode`].
pub fn to_color_blend_mode(mode: photocraft_scene::shared::LayerBlendMode) -> BlendMode {
    use photocraft_scene::shared::LayerBlendMode;
    match mode {
        LayerBlendMode::Normal => BlendMode::Normal,
        LayerBlendMode::Darken => BlendMode::Darken,
        LayerBlendMode::Multiply => BlendMode::Multiply,
        LayerBlendMode::ColorBurn => BlendMode::ColorBurn,
        LayerBlendMode::Lighten => BlendMode::Lighten,
        LayerBlendMode::Screen => BlendMode::Screen,
        LayerBlendMode::ColorDodge => BlendMode::ColorDodge,
        LayerBlendMode::Overlay => BlendMode::Overlay,
        LayerBlendMode::SoftLight => BlendMode::SoftLight,
        LayerBlendMode::HardLight => BlendMode::HardLight,
        LayerBlendMode::Difference => BlendMode::Difference,
        LayerBlendMode::Exclusion => BlendMode::Exclusion,
        LayerBlendMode::Hue => BlendMode::Hue,
        LayerBlendMode::Saturation => BlendMode::Saturation,
        LayerBlendMode::Color => BlendMode::Color,
        LayerBlendMode::Luminosity => BlendMode::Luminosity,
    }
}

fn control_from_paint(c: Control) -> BrushControl {
    match c {
        Control::Off => BrushControl::Off,
        Control::Fade => BrushControl::Fade,
        Control::PenPressure => BrushControl::PenPressure,
        Control::PenTilt => BrushControl::PenTilt,
        Control::StylusWheel => BrushControl::StylusWheel,
        Control::Rotation => BrushControl::Rotation,
        Control::InitialDirection => BrushControl::InitialDirection,
        Control::Direction => BrushControl::Direction,
    }
}

fn control_to_paint(c: BrushControl) -> Control {
    match c {
        BrushControl::Off => Control::Off,
        BrushControl::Fade => Control::Fade,
        BrushControl::PenPressure => Control::PenPressure,
        BrushControl::PenTilt => Control::PenTilt,
        BrushControl::StylusWheel => Control::StylusWheel,
        BrushControl::Rotation => Control::Rotation,
        BrushControl::InitialDirection => Control::InitialDirection,
        BrushControl::Direction => Control::Direction,
    }
}

fn mask_mode_from_paint(m: MaskMode) -> BrushMaskMode {
    match m {
        MaskMode::Multiply => BrushMaskMode::Multiply,
        MaskMode::Subtract => BrushMaskMode::Subtract,
        MaskMode::Darken => BrushMaskMode::Darken,
        MaskMode::Overlay => BrushMaskMode::Overlay,
        MaskMode::ColorDodge => BrushMaskMode::ColorDodge,
        MaskMode::ColorBurn => BrushMaskMode::ColorBurn,
        MaskMode::LinearBurn => BrushMaskMode::LinearBurn,
        MaskMode::HardMix => BrushMaskMode::HardMix,
        MaskMode::LinearHeight => BrushMaskMode::LinearHeight,
        MaskMode::Height => BrushMaskMode::Height,
    }
}

pub(super) fn mask_mode_to_paint(m: BrushMaskMode) -> MaskMode {
    match m {
        BrushMaskMode::Multiply => MaskMode::Multiply,
        BrushMaskMode::Subtract => MaskMode::Subtract,
        BrushMaskMode::Darken => MaskMode::Darken,
        BrushMaskMode::Overlay => MaskMode::Overlay,
        BrushMaskMode::ColorDodge => MaskMode::ColorDodge,
        BrushMaskMode::ColorBurn => MaskMode::ColorBurn,
        BrushMaskMode::LinearBurn => MaskMode::LinearBurn,
        BrushMaskMode::HardMix => MaskMode::HardMix,
        BrushMaskMode::LinearHeight => MaskMode::LinearHeight,
        BrushMaskMode::Height => MaskMode::Height,
    }
}

fn pattern_style_from_paint(s: PatternStyle) -> BrushPatternStyle {
    match s {
        PatternStyle::Noise => BrushPatternStyle::Noise,
        PatternStyle::Canvas => BrushPatternStyle::Canvas,
        PatternStyle::Paper => BrushPatternStyle::Paper,
        PatternStyle::Dots => BrushPatternStyle::Dots,
    }
}

pub(super) fn pattern_style_to_paint(s: BrushPatternStyle) -> PatternStyle {
    match s {
        BrushPatternStyle::Noise => PatternStyle::Noise,
        BrushPatternStyle::Canvas => PatternStyle::Canvas,
        BrushPatternStyle::Paper => PatternStyle::Paper,
        BrushPatternStyle::Dots => PatternStyle::Dots,
    }
}

fn dynamic_from_paint(d: &Dynamic, max_jitter: f32) -> BrushDynamic {
    let jitter = if d.jitter.is_finite() { d.jitter.clamp(0.0, max_jitter) } else { 0.0 };
    let minimum = if d.minimum.is_finite() { d.minimum.clamp(0.0, 1.0) } else { 0.0 };
    let fade_steps = d.fade_steps.clamp(1, 100_000);
    let curve = (!d.curve.is_linear()).then(|| d.curve.points());
    BrushDynamic { jitter, control: control_from_paint(d.control), fade_steps, minimum, curve }
}

fn dynamic_to_paint(d: &BrushDynamic) -> Dynamic {
    Dynamic {
        jitter: d.jitter,
        control: control_to_paint(d.control),
        fade_steps: d.fade_steps,
        minimum: d.minimum,
        curve: d.curve.as_deref().map_or(ResponseCurve::LINEAR, ResponseCurve::new),
    }
}

fn tip_from_paint(tip: &TipShape, preview: bool) -> Result<BrushTip> {
    let Some(bitmap) = tip.bitmap() else {
        return Ok(BrushTip::Round);
    };
    if let Some((style, size, seed, param)) = match_builtin_procedural(bitmap) {
        return Ok(BrushTip::Procedural { style, size, seed, param });
    }
    let (max_side, max_b64) = if preview { (48, MAX_PREVIEW_B64_BYTES) } else { (MAX_SAMPLED_SIDE, MAX_SAMPLED_B64_BYTES) };
    let (width, height, png_b64) = encode_gray_tile_png(bitmap, max_side, max_b64)?;
    Ok(BrushTip::Sampled { width, height, png_b64 })
}

fn tip_to_paint(tip: &BrushTip) -> Result<TipShape> {
    match tip {
        BrushTip::Round => Ok(TipShape::Round),
        BrushTip::Procedural { style, size, seed, param } => Ok(TipShape::Sampled(generate_procedural_tip(*style, *size, *seed, *param))),
        BrushTip::Sampled { width, height, png_b64 } => Ok(TipShape::Sampled(decode_gray_tile_png(*width, *height, png_b64)?)),
    }
}

fn pattern_from_paint(pattern: &Pattern, preview: bool) -> Result<BrushPattern> {
    match pattern {
        Pattern::Procedural { style, size, seed } => {
            Ok(BrushPattern::Procedural { style: pattern_style_from_paint(*style), size: (*size).clamp(8, 256), seed: *seed })
        }
        _ => {
            let Some(bitmap) = pattern.bitmap() else {
                return Ok(BrushPattern::default());
            };
            let (max_side, max_b64) = if preview { (48, MAX_PREVIEW_B64_BYTES) } else { (MAX_SAMPLED_SIDE, MAX_SAMPLED_B64_BYTES) };
            let (width, height, png_b64) = encode_gray_tile_png(bitmap, max_side, max_b64)?;
            Ok(BrushPattern::Tile { width, height, png_b64 })
        }
    }
}

fn pattern_to_paint(pattern: &BrushPattern) -> Result<Pattern> {
    match pattern {
        BrushPattern::Procedural { style, size, seed } => {
            Ok(Pattern::Procedural { style: pattern_style_to_paint(*style), size: (*size).clamp(8, 256), seed: *seed })
        }
        BrushPattern::Tile { width, height, png_b64 } => Ok(Pattern::Tile(decode_gray_tile_png(*width, *height, png_b64)?)),
    }
}

/// Convert live editor `BrushSettings` into a validated, compact `StrokeBrush`
/// suitable for durable storage or transient peer previews (`preview = true`).
pub fn to_stroke_brush(brush: &BrushSettings, smoothing_zoom: f32, preview: bool) -> Result<StrokeBrush> {
    let b = brush.bounded_for_render();
    let authored_size = if b.size.is_finite() { b.size.clamp(MIN_BRUSH_SIZE, MAX_BRUSH_SIZE) } else { 20.0 };
    let hardness = if b.hardness.is_finite() { b.hardness.clamp(0.0, 1.0) } else { 1.0 };
    let spacing = if b.spacing.is_finite() { b.spacing.clamp(0.01, 10.0) } else { 0.1 };
    let opacity = if b.opacity.is_finite() { b.opacity.clamp(0.0, 1.0) } else { 1.0 };
    let flow = if b.flow.is_finite() { b.flow.clamp(0.0, 1.0) } else { 1.0 };
    let angle = if b.angle.is_finite() { b.angle.rem_euclid(360.0) } else { 0.0 };
    let angle = if angle > 180.0 { angle - 360.0 } else { angle };
    let roundness = if b.roundness.is_finite() { b.roundness.clamp(0.01, 1.0) } else { 1.0 };
    let background = b.background.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 });

    let shape_dynamics = b.shape_dynamics.enabled.then(|| BrushShapeDynamics {
        size: dynamic_from_paint(&b.shape_dynamics.size, 1.0),
        tilt_scale: if b.shape_dynamics.tilt_scale.is_finite() { b.shape_dynamics.tilt_scale.clamp(0.0, 2.0) } else { 0.0 },
        angle: dynamic_from_paint(&b.shape_dynamics.angle, 1.0),
        roundness: dynamic_from_paint(&b.shape_dynamics.roundness, 1.0),
        flip_x_jitter: b.shape_dynamics.flip_x_jitter,
        flip_y_jitter: b.shape_dynamics.flip_y_jitter,
        brush_projection: b.shape_dynamics.brush_projection,
    });

    let scattering = b.scattering.enabled.then(|| BrushScattering {
        scatter: dynamic_from_paint(&b.scattering.scatter, photocraft_scene::brush::MAX_SCATTER),
        both_axes: b.scattering.both_axes,
        count: b.scattering.count.clamp(1, 16),
        count_jitter: dynamic_from_paint(&b.scattering.count_jitter, 1.0),
    });

    let texture = if b.texture.enabled {
        Some(BrushTexture {
            pattern: pattern_from_paint(&b.texture.pattern, preview)?,
            invert: b.texture.invert,
            scale: if b.texture.scale.is_finite() { b.texture.scale.clamp(0.01, 20.0) } else { 1.0 },
            brightness: if b.texture.brightness.is_finite() { b.texture.brightness.clamp(-1.0, 1.0) } else { 0.0 },
            contrast: if b.texture.contrast.is_finite() { b.texture.contrast.clamp(-1.0, 1.0) } else { 0.0 },
            each_tip: b.texture.each_tip,
            mode: mask_mode_from_paint(b.texture.mode),
            depth: if b.texture.depth.is_finite() { b.texture.depth.clamp(0.0, 1.0) } else { 1.0 },
            depth_jitter: dynamic_from_paint(&b.texture.depth_jitter, 1.0),
        })
    } else {
        None
    };

    let dual_brush = if b.dual_brush.enabled {
        let dual_angle = if b.dual_brush.angle.is_finite() { b.dual_brush.angle.rem_euclid(360.0) } else { 0.0 };
        let dual_angle = if dual_angle > 180.0 { dual_angle - 360.0 } else { dual_angle };
        Some(Box::new(BrushDual {
            mode: mask_mode_from_paint(b.dual_brush.mode),
            tip: tip_from_paint(&b.dual_brush.tip, preview)?,
            size: if b.dual_brush.size.is_finite() { b.dual_brush.size.clamp(MIN_BRUSH_SIZE, MAX_BRUSH_SIZE) } else { 20.0 },
            hardness: if b.dual_brush.hardness.is_finite() { b.dual_brush.hardness.clamp(0.0, 1.0) } else { 1.0 },
            roundness: if b.dual_brush.roundness.is_finite() { b.dual_brush.roundness.clamp(0.01, 1.0) } else { 1.0 },
            angle: dual_angle,
            spacing: if b.dual_brush.spacing.is_finite() { b.dual_brush.spacing.clamp(0.01, 10.0) } else { 0.25 },
            scatter: if b.dual_brush.scatter.is_finite() { b.dual_brush.scatter.clamp(0.0, photocraft_scene::brush::MAX_SCATTER) } else { 0.0 },
            both_axes: b.dual_brush.both_axes,
            count: b.dual_brush.count.clamp(1, 16),
            flip: b.dual_brush.flip,
        }))
    } else {
        None
    };

    let color_dynamics = b.color_dynamics.enabled.then(|| BrushColorDynamics {
        per_tip: b.color_dynamics.per_tip,
        fg_bg: dynamic_from_paint(&b.color_dynamics.fg_bg, 1.0),
        hue_jitter: if b.color_dynamics.hue_jitter.is_finite() { b.color_dynamics.hue_jitter.clamp(0.0, 1.0) } else { 0.0 },
        saturation_jitter: if b.color_dynamics.saturation_jitter.is_finite() { b.color_dynamics.saturation_jitter.clamp(0.0, 1.0) } else { 0.0 },
        brightness_jitter: if b.color_dynamics.brightness_jitter.is_finite() { b.color_dynamics.brightness_jitter.clamp(0.0, 1.0) } else { 0.0 },
        purity: if b.color_dynamics.purity.is_finite() { b.color_dynamics.purity.clamp(-1.0, 1.0) } else { 0.0 },
    });

    let transfer =
        b.transfer.enabled.then(|| BrushTransfer { opacity: dynamic_from_paint(&b.transfer.opacity, 1.0), flow: dynamic_from_paint(&b.transfer.flow, 1.0) });

    let pose = b.pose.enabled.then(|| BrushPose {
        tilt_x: if b.pose.tilt_x.is_finite() { b.pose.tilt_x.clamp(-90.0, 90.0) } else { 0.0 },
        tilt_y: if b.pose.tilt_y.is_finite() { b.pose.tilt_y.clamp(-90.0, 90.0) } else { 0.0 },
        rotation: if b.pose.rotation.is_finite() { b.pose.rotation.rem_euclid(360.0) } else { 0.0 },
        pressure: if b.pose.pressure.is_finite() { b.pose.pressure.clamp(0.0, 1.0) } else { 1.0 },
        override_tilt_x: b.pose.override_tilt_x,
        override_tilt_y: b.pose.override_tilt_y,
        override_rotation: b.pose.override_rotation,
        override_pressure: b.pose.override_pressure,
    });

    let smoothing = (b.smoothing.enabled && b.smoothing.amount.is_finite() && b.smoothing.amount > 0.0).then(|| BrushSmoothing {
        amount: b.smoothing.amount.clamp(0.0, 1.0),
        pulled_string: b.smoothing.pulled_string,
        catch_up: b.smoothing.catch_up,
        catch_up_on_end: b.smoothing.catch_up_on_end,
        adjust_for_zoom: b.smoothing.adjust_for_zoom,
        zoom: if smoothing_zoom.is_finite() { smoothing_zoom.clamp(0.01, 1000.0) } else { 1.0 },
    });

    let out = StrokeBrush {
        schema: STROKE_BRUSH_SCHEMA,
        authored_size,
        hardness,
        spacing,
        spacing_enabled: b.spacing_enabled,
        opacity,
        flow,
        pressure_size: b.pressure_size,
        pressure_opacity: b.pressure_opacity,
        background: if color_dynamics.is_some() { background } else { [1.0, 1.0, 1.0, 1.0] },
        behind: b.behind && !b.erase,
        mode: if b.erase { BrushBlendMode::Normal } else { blend_mode_from_paint(b.mode) },
        tip: tip_from_paint(&b.tip, preview)?,
        angle,
        roundness,
        flip_x: b.flip_x,
        flip_y: b.flip_y,
        aliased: b.aliased,
        square: b.square,
        shape_dynamics,
        scattering,
        texture,
        dual_brush,
        color_dynamics,
        transfer,
        pose,
        noise: b.noise,
        wet_edges: b.wet_edges,
        build_up: b.build_up,
        build_up_rate: if b.build_up && b.build_up_rate.is_finite() { b.build_up_rate.clamp(0.1, 1000.0) } else { 20.0 },
        smoothing,
        seed: b.seed,
    };
    if preview {
        out.validate_preview().map_err(|e| err(e.to_string()))?;
    } else {
        out.validate().map_err(|e| err(e.to_string()))?;
    }
    Ok(out)
}

/// Validate any embedded custom PNG tip or texture tiles inside a `StrokeBrush`.
pub fn validate_stroke_brush_assets(brush: &StrokeBrush) -> Result<()> {
    brush.validate().map_err(|e| err(e.to_string()))?;
    if let BrushTip::Sampled { width, height, png_b64 } = &brush.tip {
        let _ = decode_gray_tile_png(*width, *height, png_b64)?;
    }
    if let Some(tx) = &brush.texture
        && let BrushPattern::Tile { width, height, png_b64 } = &tx.pattern
    {
        let _ = decode_gray_tile_png(*width, *height, png_b64)?;
    }
    if let Some(dual) = &brush.dual_brush
        && let BrushTip::Sampled { width, height, png_b64 } = &dual.tip
    {
        let _ = decode_gray_tile_png(*width, *height, png_b64)?;
    }
    Ok(())
}

/// Convert a shared-canvas `Stroke` + `StrokeBrush` into `photocraft_paint::BrushSettings`
/// operating in canonical brush-space (`size == brush.authored_size`).
pub fn to_paint_settings(stroke: &Stroke, brush: &StrokeBrush) -> Result<BrushSettings> {
    let mut settings = to_generator_settings(stroke, brush);
    settings.tip = tip_to_paint(&brush.tip)?;
    if let Some(tx) = &brush.texture {
        settings.texture.pattern = pattern_to_paint(&tx.pattern)?;
    }
    if let Some(dual) = &brush.dual_brush {
        settings.dual_brush.tip = tip_to_paint(&dual.tip)?;
    }
    Ok(settings)
}

/// Lightweight `BrushSettings` converter for `DabGenerator`, which never reads `tip`,
/// `dual_brush.tip`, or `texture.pattern` (those are cached in `PreparedAssets`).
/// Avoids regenerating procedural tips or decoding PNGs on every stroke rasterization.
pub(super) fn to_generator_settings(stroke: &Stroke, brush: &StrokeBrush) -> BrushSettings {
    let mut settings = BrushSettings {
        size: brush.authored_size,
        hardness: brush.hardness,
        spacing: brush.spacing,
        spacing_enabled: brush.spacing_enabled,
        opacity: brush.opacity,
        flow: brush.flow,
        pressure_size: brush.pressure_size,
        pressure_opacity: brush.pressure_opacity,
        // Opacity lives exclusively on `brush.opacity`; `stroke.color.rgba[3]` may carry a
        // summary opacity value for metadata/thumbnails and must never multiply opacity twice.
        color: [stroke.color.rgba[0], stroke.color.rgba[1], stroke.color.rgba[2], 1.0],
        color_cmyk: None,
        background: brush.background,
        erase: stroke.erase,
        behind: brush.behind && !stroke.erase,
        mode: blend_mode_to_paint(brush.mode),
        tip: TipShape::Round,
        angle: brush.angle,
        roundness: brush.roundness,
        flip_x: brush.flip_x,
        flip_y: brush.flip_y,
        aliased: brush.aliased,
        square: brush.square,
        noise: brush.noise,
        wet_edges: brush.wet_edges,
        build_up: brush.build_up,
        build_up_rate: brush.build_up_rate,
        seed: brush.seed,
        ..Default::default()
    };
    if let Some(sd) = &brush.shape_dynamics {
        settings.shape_dynamics = ShapeDynamics {
            enabled: true,
            size: dynamic_to_paint(&sd.size),
            tilt_scale: sd.tilt_scale,
            angle: dynamic_to_paint(&sd.angle),
            roundness: dynamic_to_paint(&sd.roundness),
            flip_x_jitter: sd.flip_x_jitter,
            flip_y_jitter: sd.flip_y_jitter,
            brush_projection: sd.brush_projection,
        };
    }
    if let Some(sc) = &brush.scattering {
        settings.scattering = Scattering {
            enabled: true,
            scatter: dynamic_to_paint(&sc.scatter),
            both_axes: sc.both_axes,
            count: sc.count,
            count_jitter: dynamic_to_paint(&sc.count_jitter),
        };
    }
    if let Some(tx) = &brush.texture {
        settings.texture = photocraft_paint::Texture {
            enabled: true,
            pattern: Pattern::default(),
            invert: tx.invert,
            scale: tx.scale,
            brightness: tx.brightness,
            contrast: tx.contrast,
            each_tip: tx.each_tip,
            mode: mask_mode_to_paint(tx.mode),
            depth: tx.depth,
            depth_jitter: dynamic_to_paint(&tx.depth_jitter),
        };
    }
    if let Some(dual) = &brush.dual_brush {
        settings.dual_brush = DualBrush {
            enabled: true,
            mode: mask_mode_to_paint(dual.mode),
            tip: TipShape::Round,
            size: dual.size,
            hardness: dual.hardness,
            roundness: dual.roundness,
            angle: dual.angle,
            spacing: dual.spacing,
            scatter: dual.scatter,
            both_axes: dual.both_axes,
            count: dual.count,
            flip: dual.flip,
        };
    }
    if let Some(cd) = &brush.color_dynamics {
        settings.color_dynamics = ColorDynamics {
            enabled: true,
            per_tip: cd.per_tip,
            fg_bg: dynamic_to_paint(&cd.fg_bg),
            hue_jitter: cd.hue_jitter,
            saturation_jitter: cd.saturation_jitter,
            brightness_jitter: cd.brightness_jitter,
            purity: cd.purity,
        };
    }
    if let Some(tr) = &brush.transfer {
        settings.transfer = Transfer {
            enabled: true,
            opacity: dynamic_to_paint(&tr.opacity),
            flow: dynamic_to_paint(&tr.flow),
            wetness: Dynamic::default(),
            mix: Dynamic::default(),
        };
    }
    if let Some(pose) = &brush.pose {
        settings.pose = Pose {
            enabled: true,
            tilt_x: pose.tilt_x,
            tilt_y: pose.tilt_y,
            rotation: pose.rotation,
            pressure: pose.pressure,
            override_tilt_x: pose.override_tilt_x,
            override_tilt_y: pose.override_tilt_y,
            override_rotation: pose.override_rotation,
            override_pressure: pose.override_pressure,
        };
    }
    if let Some(sm) = &brush.smoothing {
        settings.smoothing = Smoothing {
            enabled: true,
            amount: sm.amount,
            pulled_string: sm.pulled_string,
            catch_up: sm.catch_up,
            catch_up_on_end: sm.catch_up_on_end,
            adjust_for_zoom: sm.adjust_for_zoom,
        };
    } else {
        settings.smoothing = Smoothing { enabled: false, amount: 0.0, ..Default::default() };
    }
    settings
}

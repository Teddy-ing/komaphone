//! Built-in brush presets (our own designs; sampled tips and textures are generated procedurally).
//!
//! Grouped like Photoshop's default Brushes panel folders: General, Dry Media, Wet Media and
//! Special Effects. Every preset is plain [`BrushSettings`] data, so it serialises, journals and
//! can be edited like any user preset.

use crate::brush::{
    BrushPreset, BrushSettings, ColorDynamics, Control, DualBrush, Dynamic, MaskMode, Pattern, PatternStyle, Scattering, ShapeDynamics, Smoothing, Texture,
    TipShape, Transfer,
};
use crate::procedural::{bristle_tip, chalk_tip, charcoal_tip, grass_tip, leaf_tip, rake_tip, spatter_tip, sponge_tip, star_tip};
use crate::smudge::{SmudgeMode, SmudgeSettings};

/// Preset groups, in panel order.
pub const GROUPS: [&str; 5] = ["General", "Dry Media", "Wet Media", "Special Effects", "Blenders"];

fn preset(group: &str, name: &str, brush: BrushSettings) -> BrushPreset {
    BrushPreset { name: name.to_string(), brush, builtin: true, group: group.to_string(), folder: Vec::new(), captures: Default::default() }
}

fn pressure() -> Dynamic {
    Dynamic::controlled(Control::PenPressure)
}

fn pressure_min(minimum: f32) -> Dynamic {
    Dynamic { minimum, ..pressure() }
}

fn size_dyn(size: Dynamic) -> ShapeDynamics {
    ShapeDynamics { enabled: true, size, ..Default::default() }
}

fn transfer(opacity: Dynamic, flow: Dynamic) -> Transfer {
    Transfer { enabled: true, opacity, flow, ..Default::default() }
}

fn paper(seed: u32, depth: f32) -> Texture {
    Texture { enabled: true, pattern: Pattern::Procedural { style: PatternStyle::Paper, size: 128, seed }, depth, ..Default::default() }
}

fn procedural_tex(style: PatternStyle, size: u32, seed: u32, scale: f32, depth: f32) -> Texture {
    Texture { enabled: true, pattern: Pattern::Procedural { style, size, seed }, scale, depth, ..Default::default() }
}

fn general(base: &BrushSettings) -> Vec<BrushPreset> {
    let g = |n: &str, b: BrushSettings| preset("General", n, b);
    // Dense dabs keep large hard-round outlines and pressure-opacity tapers continuous (#8842).
    let hard_round = BrushSettings { spacing: 0.05, ..base.clone() };
    vec![
        g("Hard Round", BrushSettings { size: 30.0, hardness: 1.0, ..hard_round.clone() }),
        g("Soft Round", BrushSettings { size: 45.0, hardness: 0.0, ..base.clone() }),
        g("Hard Round Fine", BrushSettings { size: 5.0, hardness: 1.0, ..hard_round.clone() }),
        g("Soft Round Large", BrushSettings { size: 300.0, hardness: 0.0, spacing: 0.15, ..base.clone() }),
        g("Hard Round Pressure Size", BrushSettings { size: 30.0, hardness: 1.0, shape_dynamics: size_dyn(pressure()), ..hard_round.clone() }),
        g("Soft Round Pressure Size", BrushSettings { size: 45.0, hardness: 0.0, shape_dynamics: size_dyn(pressure()), ..base.clone() }),
        g("Hard Round Pressure Opacity", BrushSettings { size: 30.0, hardness: 1.0, transfer: transfer(pressure(), Dynamic::default()), ..hard_round.clone() }),
        g("Soft Round Pressure Opacity", BrushSettings { size: 45.0, hardness: 0.0, transfer: transfer(pressure(), Dynamic::default()), ..base.clone() }),
        g("Hard Round Pressure Opacity and Flow", BrushSettings { size: 30.0, hardness: 0.9, transfer: transfer(pressure(), pressure_min(0.2)), ..hard_round }),
        g("Airbrush Soft", BrushSettings { size: 80.0, hardness: 0.0, flow: 0.1, spacing: 0.1, build_up: true, build_up_rate: 25.0, ..base.clone() }),
        g(
            "Airbrush Pressure Flow",
            BrushSettings {
                size: 120.0,
                hardness: 0.0,
                flow: 0.15,
                spacing: 0.1,
                build_up: true,
                build_up_rate: 30.0,
                transfer: transfer(Dynamic::default(), pressure()),
                ..base.clone()
            },
        ),
        g("Calligraphy Flat", BrushSettings { size: 28.0, hardness: 1.0, roundness: 0.2, angle: 45.0, spacing: 0.05, ..base.clone() }),
        g(
            "Technical Liner",
            BrushSettings { size: 3.0, hardness: 1.0, spacing: 0.06, smoothing: Smoothing { amount: 0.3, ..Default::default() }, ..base.clone() },
        ),
        g(
            "Monoline Pen",
            BrushSettings { size: 8.0, hardness: 0.98, spacing: 0.05, smoothing: Smoothing { amount: 0.45, ..Default::default() }, ..base.clone() },
        ),
        g(
            "Airbrush Fine",
            BrushSettings { size: 32.0, hardness: 0.0, opacity: 0.95, flow: 0.18, spacing: 0.12, build_up: true, build_up_rate: 22.0, ..base.clone() },
        ),
        g(
            "Airbrush Wide",
            BrushSettings {
                size: 180.0,
                hardness: 0.0,
                opacity: 0.9,
                flow: 0.14,
                spacing: 0.18,
                build_up: true,
                build_up_rate: 18.0,
                transfer: transfer(Dynamic::default(), pressure_min(0.45)),
                ..base.clone()
            },
        ),
        g(
            "Soft Shader",
            BrushSettings {
                size: 42.0,
                hardness: 0.35,
                opacity: 0.95,
                flow: 0.55,
                spacing: 0.1,
                shape_dynamics: size_dyn(pressure_min(0.55)),
                transfer: transfer(Dynamic::default(), pressure_min(0.45)),
                ..base.clone()
            },
        ),
        g("Pixel Square", BrushSettings { size: 4.0, hardness: 1.0, aliased: true, square: true, spacing: 0.1, ..base.clone() }),
    ]
}

fn dry_media(base: &BrushSettings) -> Vec<BrushPreset> {
    let g = |n: &str, b: BrushSettings| preset("Dry Media", n, b);
    vec![
        g("Hard Pencil", BrushSettings { size: 3.0, hardness: 1.0, aliased: true, spacing: 0.1, ..base.clone() }),
        g(
            "Soft Pencil",
            BrushSettings {
                size: 6.0,
                hardness: 0.6,
                spacing: 0.08,
                shape_dynamics: size_dyn(pressure_min(0.4)),
                transfer: transfer(pressure_min(0.15), Dynamic::default()),
                texture: Texture { scale: 0.5, ..paper(21, 0.8) },
                ..base.clone()
            },
        ),
        g(
            "Chalk",
            BrushSettings {
                size: 40.0,
                tip: TipShape::Sampled(chalk_tip(64, 7)),
                spacing: 0.2,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    angle: Dynamic::jitter(1.0),
                    size: Dynamic { jitter: 0.15, ..Default::default() },
                    ..Default::default()
                },
                texture: paper(3, 0.6),
                ..base.clone()
            },
        ),
        g(
            "Charcoal",
            BrushSettings {
                size: 45.0,
                tip: TipShape::Sampled(charcoal_tip(64, 4)),
                spacing: 0.12,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.5), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                transfer: transfer(pressure_min(0.3), Dynamic::default()),
                // Subtract takes paint away where the pattern is light (#3340); inverting keeps
                // these presets as they were designed, with the dark parts taking it away.
                texture: Texture { mode: MaskMode::Subtract, invert: true, ..paper(5, 0.7) },
                ..base.clone()
            },
        ),
        g(
            "Pastel",
            BrushSettings {
                size: 50.0,
                tip: TipShape::Sampled(chalk_tip(64, 31)),
                spacing: 0.15,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    angle: Dynamic::jitter(1.0),
                    roundness: Dynamic { jitter: 0.3, minimum: 0.5, ..Default::default() },
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.25), ..Default::default() },
                texture: Texture {
                    enabled: true,
                    pattern: Pattern::Procedural { style: PatternStyle::Canvas, size: 64, seed: 2 },
                    depth: 0.55,
                    mode: MaskMode::Subtract,
                    invert: true,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Wax Crayon",
            BrushSettings {
                size: 22.0,
                hardness: 0.85,
                roundness: 0.7,
                spacing: 0.08,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                texture: Texture { each_tip: true, mode: MaskMode::HardMix, depth_jitter: Dynamic::jitter(0.3), ..paper(17, 0.9) },
                ..base.clone()
            },
        ),
        g(
            "Dry Bristle",
            BrushSettings {
                size: 50.0,
                tip: TipShape::Sampled(bristle_tip(64, 5)),
                spacing: 0.04,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                transfer: Transfer {
                    enabled: true,
                    flow: Dynamic { control: Control::Fade, fade_steps: 400, minimum: 0.1, ..Default::default() },
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Rake",
            BrushSettings {
                size: 60.0,
                tip: TipShape::Sampled(rake_tip(64, 3, 7)),
                // `rake_tip` places its row of bristles along the tip X axis; rotating 90° keeps
                // the bristles swept perpendicular to `Control::Direction`.
                angle: 90.0,
                spacing: 0.03,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                transfer: transfer(pressure_min(0.25), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Mechanical Pencil",
            BrushSettings {
                size: 2.5,
                hardness: 0.85,
                opacity: 0.92,
                flow: 0.9,
                spacing: 0.08,
                texture: Texture { scale: 0.35, ..paper(100, 0.3) },
                smoothing: Smoothing { amount: 0.2, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "HB Pencil",
            BrushSettings {
                size: 5.0,
                hardness: 0.7,
                opacity: 0.88,
                flow: 0.8,
                spacing: 0.08,
                shape_dynamics: size_dyn(pressure_min(0.6)),
                transfer: transfer(pressure_min(0.5), Dynamic::default()),
                texture: Texture { scale: 0.45, ..paper(101, 0.5) },
                ..base.clone()
            },
        ),
        g(
            "2B Pencil",
            BrushSettings {
                size: 9.0,
                hardness: 0.55,
                roundness: 0.8,
                angle: 25.0,
                opacity: 0.92,
                flow: 0.75,
                spacing: 0.09,
                shape_dynamics: size_dyn(pressure_min(0.5)),
                transfer: transfer(pressure_min(0.45), Dynamic::default()),
                texture: Texture { scale: 0.6, mode: MaskMode::Subtract, invert: true, ..paper(102, 0.48) },
                ..base.clone()
            },
        ),
        g(
            "6B Pencil",
            BrushSettings {
                size: 18.0,
                roundness: 0.62,
                angle: 30.0,
                tip: TipShape::Sampled(chalk_tip(64, 17)),
                opacity: 0.95,
                flow: 0.72,
                spacing: 0.1,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.5), angle: Dynamic::jitter(0.12), ..Default::default() },
                transfer: transfer(pressure_min(0.45), Dynamic::default()),
                texture: Texture { scale: 0.75, mode: MaskMode::Subtract, invert: true, ..paper(103, 0.55) },
                ..base.clone()
            },
        ),
        g(
            "Colored Pencil",
            BrushSettings {
                size: 10.0,
                tip: TipShape::Sampled(chalk_tip(64, 7)),
                opacity: 0.84,
                flow: 0.7,
                spacing: 0.08,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    angle: Dynamic::jitter(1.0),
                    size: Dynamic { jitter: 0.08, minimum: 0.55, ..pressure() },
                    ..Default::default()
                },
                transfer: transfer(pressure_min(0.45), Dynamic::default()),
                texture: Texture { scale: 0.5, each_tip: true, mode: MaskMode::HardMix, ..paper(104, 0.55) },
                ..base.clone()
            },
        ),
        g(
            "Conte Crayon",
            BrushSettings {
                size: 26.0,
                tip: TipShape::Sampled(charcoal_tip(64, 4)),
                roundness: 0.75,
                angle: 90.0,
                spacing: 0.1,
                opacity: 0.94,
                flow: 0.85,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.55), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                texture: Texture { scale: 0.85, ..paper(105, 0.52) },
                ..base.clone()
            },
        ),
        g(
            "Dry Brush Flat",
            BrushSettings {
                size: 48.0,
                tip: TipShape::Sampled(bristle_tip(64, 5)),
                roundness: 0.85,
                spacing: 0.06,
                opacity: 0.92,
                flow: 0.68,
                noise: true,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.55), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                texture: Texture { mode: MaskMode::Subtract, invert: true, ..procedural_tex(PatternStyle::Canvas, 64, 106, 0.95, 0.48) },
                ..base.clone()
            },
        ),
    ]
}

fn wet_media(base: &BrushSettings) -> Vec<BrushPreset> {
    let g = |n: &str, b: BrushSettings| preset("Wet Media", n, b);
    vec![
        g(
            "Watercolor Wet Edges",
            BrushSettings {
                size: 60.0,
                hardness: 0.3,
                wet_edges: true,
                texture: Texture { scale: 1.5, ..paper(9, 0.35) }.with_pattern_size(256),
                ..base.clone()
            },
        ),
        g(
            "Watercolor Wash",
            BrushSettings {
                size: 140.0,
                hardness: 0.0,
                flow: 0.35,
                spacing: 0.12,
                wet_edges: true,
                shape_dynamics: size_dyn(pressure_min(0.35)),
                transfer: transfer(Dynamic::default(), Dynamic { jitter: 0.2, ..pressure() }),
                texture: Texture { scale: 2.0, ..paper(13, 0.25) }.with_pattern_size(256),
                ..base.clone()
            },
        ),
        g(
            "Ink Pen",
            BrushSettings {
                size: 8.0,
                hardness: 1.0,
                spacing: 0.05,
                shape_dynamics: size_dyn(pressure_min(0.15)),
                smoothing: Smoothing { amount: 0.35, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Oil Bristle",
            BrushSettings {
                size: 70.0,
                tip: TipShape::Sampled(bristle_tip(64, 41)),
                spacing: 0.03,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), size: pressure_min(0.6), ..Default::default() },
                color_dynamics: ColorDynamics { enabled: true, per_tip: false, fg_bg: Dynamic::jitter(0.15), brightness_jitter: 0.05, ..Default::default() },
                texture: Texture {
                    enabled: true,
                    pattern: Pattern::Procedural { style: PatternStyle::Canvas, size: 64, seed: 4 },
                    depth: 0.3,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Gouache Flat",
            BrushSettings {
                size: 40.0,
                hardness: 0.9,
                roundness: 0.35,
                spacing: 0.05,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                transfer: transfer(Dynamic::default(), Dynamic { control: Control::Fade, fade_steps: 600, minimum: 0.35, ..Default::default() }),
                ..base.clone()
            },
        ),
        g(
            "Ink Wash Sponge",
            BrushSettings {
                size: 70.0,
                tip: TipShape::Sampled(sponge_tip(96, 8)),
                spacing: 0.3,
                flow: 0.6,
                wet_edges: true,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::jitter(1.0), size: Dynamic::jitter(0.2), ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "G-Pen",
            BrushSettings {
                size: 7.0,
                hardness: 0.98,
                spacing: 0.05,
                shape_dynamics: size_dyn(pressure_min(0.35)),
                smoothing: Smoothing { amount: 0.35, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Brush Pen",
            BrushSettings {
                size: 14.0,
                hardness: 0.92,
                roundness: 0.85,
                spacing: 0.05,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.35), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                smoothing: Smoothing { amount: 0.4, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Chisel Marker",
            BrushSettings {
                size: 26.0,
                hardness: 0.95,
                roundness: 0.26,
                angle: 35.0,
                spacing: 0.05,
                opacity: 0.78,
                flow: 0.95,
                smoothing: Smoothing { amount: 0.15, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Alcohol Marker",
            BrushSettings {
                size: 28.0,
                hardness: 0.8,
                roundness: 0.78,
                angle: 20.0,
                spacing: 0.07,
                opacity: 0.62,
                flow: 0.9,
                transfer: transfer(pressure_min(0.6), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Flat Paint",
            BrushSettings {
                size: 46.0,
                hardness: 0.9,
                roundness: 0.32,
                angle: 90.0,
                spacing: 0.06,
                opacity: 0.96,
                flow: 0.9,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.55), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                texture: procedural_tex(PatternStyle::Canvas, 64, 201, 1.0, 0.22),
                ..base.clone()
            },
        ),
        g(
            "Round Paint",
            BrushSettings {
                size: 34.0,
                hardness: 0.78,
                spacing: 0.07,
                opacity: 0.95,
                flow: 0.85,
                shape_dynamics: size_dyn(pressure_min(0.5)),
                transfer: transfer(Dynamic::default(), pressure_min(0.5)),
                texture: procedural_tex(PatternStyle::Paper, 128, 202, 1.1, 0.2),
                ..base.clone()
            },
        ),
        g(
            "Filbert Paint",
            BrushSettings {
                size: 44.0,
                tip: TipShape::Sampled(bristle_tip(64, 41)),
                roundness: 0.62,
                spacing: 0.06,
                opacity: 0.94,
                flow: 0.84,
                shape_dynamics: ShapeDynamics { enabled: true, size: pressure_min(0.55), angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                texture: procedural_tex(PatternStyle::Canvas, 64, 203, 0.9, 0.28),
                ..base.clone()
            },
        ),
    ]
}

fn special_effects(base: &BrushSettings) -> Vec<BrushPreset> {
    let g = |n: &str, b: BrushSettings| preset("Special Effects", n, b);
    vec![
        g(
            "Spatter",
            BrushSettings {
                size: 60.0,
                tip: TipShape::Sampled(spatter_tip(64, 11, 14)),
                spacing: 0.6,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.6, minimum: 0.2, ..Default::default() },
                    angle: Dynamic::jitter(1.0),
                    flip_x_jitter: true,
                    flip_y_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(1.5), both_axes: true, count: 2, count_jitter: Dynamic::jitter(0.5) },
                ..base.clone()
            },
        ),
        g(
            "Stipple",
            BrushSettings {
                size: 40.0,
                tip: TipShape::Sampled(spatter_tip(64, 77, 40)),
                spacing: 0.5,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::jitter(1.0), flip_x_jitter: true, ..Default::default() },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.6), both_axes: true, ..Default::default() },
                transfer: transfer(pressure(), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Confetti",
            BrushSettings {
                size: 24.0,
                hardness: 1.0,
                roundness: 0.5,
                spacing: 1.2,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::jitter(1.0), size: Dynamic::jitter(0.5), ..Default::default() },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(3.0), both_axes: true, count: 3, ..Default::default() },
                color_dynamics: ColorDynamics { enabled: true, per_tip: true, hue_jitter: 1.0, saturation_jitter: 0.2, purity: 0.5, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Foliage",
            BrushSettings {
                size: 50.0,
                tip: TipShape::Sampled(leaf_tip(64)),
                spacing: 0.35,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.5, minimum: 0.3, ..Default::default() },
                    angle: Dynamic::jitter(1.0),
                    roundness: Dynamic { jitter: 0.4, minimum: 0.4, ..Default::default() },
                    flip_y_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(1.2), both_axes: true, count: 2, count_jitter: Dynamic::jitter(0.5) },
                color_dynamics: ColorDynamics {
                    enabled: true,
                    per_tip: true,
                    fg_bg: Dynamic::jitter(0.6),
                    hue_jitter: 0.04,
                    brightness_jitter: 0.12,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Grass",
            BrushSettings {
                size: 70.0,
                tip: TipShape::Sampled(grass_tip(96, 6, 11)),
                spacing: 0.25,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.4, minimum: 0.4, ..pressure() },
                    angle: Dynamic::jitter(0.06),
                    flip_x_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.3), ..Default::default() },
                color_dynamics: ColorDynamics { enabled: true, per_tip: true, fg_bg: Dynamic::jitter(0.7), hue_jitter: 0.03, ..Default::default() },
                ..base.clone()
            },
        ),
        g(
            "Sparkle",
            BrushSettings {
                size: 40.0,
                tip: TipShape::Sampled(star_tip(64)),
                spacing: 1.5,
                shape_dynamics: ShapeDynamics { enabled: true, size: Dynamic { jitter: 0.8, minimum: 0.15, ..Default::default() }, ..Default::default() },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(2.5), both_axes: true, ..Default::default() },
                transfer: transfer(Dynamic::jitter(0.5), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Sponge Texture",
            BrushSettings {
                size: 60.0,
                tip: TipShape::Sampled(sponge_tip(64, 19)),
                spacing: 0.45,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::jitter(1.0), ..Default::default() },
                transfer: transfer(Dynamic::jitter(0.3), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Canvas Texture",
            BrushSettings {
                size: 50.0,
                hardness: 0.8,
                texture: Texture {
                    enabled: true,
                    pattern: Pattern::Procedural { style: PatternStyle::Canvas, size: 64, seed: 1 },
                    mode: MaskMode::Subtract,
                    invert: true,
                    depth: 0.7,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Halftone Dots",
            BrushSettings {
                size: 80.0,
                hardness: 0.5,
                texture: Texture {
                    enabled: true,
                    pattern: Pattern::Procedural { style: PatternStyle::Dots, size: 64, seed: 1 },
                    mode: MaskMode::HardMix,
                    depth: 1.0,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Dual Grain",
            BrushSettings {
                size: 50.0,
                hardness: 0.6,
                noise: true,
                dual_brush: DualBrush {
                    enabled: true,
                    tip: TipShape::Sampled(spatter_tip(48, 23, 20)),
                    size: 30.0,
                    spacing: 0.3,
                    scatter: 1.0,
                    both_axes: true,
                    count: 2,
                    flip: true,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Fine Speckle",
            BrushSettings {
                size: 34.0,
                tip: TipShape::Sampled(spatter_tip(64, 77, 40)),
                spacing: 0.38,
                opacity: 0.88,
                flow: 0.78,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.35, minimum: 0.45, ..Default::default() },
                    angle: Dynamic::jitter(1.0),
                    flip_x_jitter: true,
                    flip_y_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.75), both_axes: true, count: 2, count_jitter: Dynamic::jitter(0.35) },
                ..base.clone()
            },
        ),
        g(
            "Soft Stipple",
            BrushSettings {
                size: 32.0,
                tip: TipShape::Sampled(spatter_tip(48, 23, 20)),
                spacing: 0.3,
                opacity: 0.92,
                flow: 0.72,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    angle: Dynamic::jitter(1.0),
                    size: Dynamic { jitter: 0.25, minimum: 0.5, ..Default::default() },
                    flip_x_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.45), both_axes: true, count: 2, ..Default::default() },
                transfer: transfer(pressure_min(0.45), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Halftone Screen",
            BrushSettings {
                size: 64.0,
                hardness: 0.35,
                spacing: 0.14,
                opacity: 0.9,
                flow: 0.85,
                texture: Texture { contrast: 0.25, mode: MaskMode::HardMix, ..procedural_tex(PatternStyle::Dots, 64, 301, 0.55, 0.85) },
                transfer: transfer(pressure_min(0.5), Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Cloud Puff",
            BrushSettings {
                size: 110.0,
                hardness: 0.0,
                spacing: 0.22,
                opacity: 0.88,
                flow: 0.48,
                shape_dynamics: ShapeDynamics { enabled: true, size: Dynamic { jitter: 0.25, minimum: 0.55, ..pressure() }, ..Default::default() },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.35), both_axes: true, count: 1, ..Default::default() },
                dual_brush: DualBrush {
                    enabled: true,
                    tip: TipShape::Sampled(sponge_tip(64, 19)),
                    size: 70.0,
                    spacing: 0.32,
                    scatter: 0.45,
                    both_axes: true,
                    count: 1,
                    flip: true,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
        g(
            "Soft Sparkle",
            BrushSettings {
                size: 30.0,
                tip: TipShape::Sampled(star_tip(64)),
                spacing: 0.85,
                opacity: 0.95,
                flow: 0.9,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.55, minimum: 0.35, ..Default::default() },
                    angle: Dynamic::jitter(0.08),
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(1.6), both_axes: true, count: 2, count_jitter: Dynamic::jitter(0.5) },
                transfer: transfer(Dynamic { jitter: 0.45, minimum: 0.4, ..Default::default() }, Dynamic::default()),
                ..base.clone()
            },
        ),
        g(
            "Leaf Canopy",
            BrushSettings {
                size: 46.0,
                tip: TipShape::Sampled(leaf_tip(64)),
                spacing: 0.26,
                opacity: 0.95,
                flow: 0.9,
                shape_dynamics: ShapeDynamics {
                    enabled: true,
                    size: Dynamic { jitter: 0.35, minimum: 0.5, ..pressure() },
                    angle: Dynamic::jitter(1.0),
                    roundness: Dynamic { jitter: 0.25, minimum: 0.6, ..Default::default() },
                    flip_x_jitter: true,
                    flip_y_jitter: true,
                    ..Default::default()
                },
                scattering: Scattering { enabled: true, scatter: Dynamic::jitter(0.65), both_axes: true, count: 2, count_jitter: Dynamic::jitter(0.35) },
                color_dynamics: ColorDynamics {
                    enabled: true,
                    per_tip: true,
                    fg_bg: Dynamic::jitter(0.3),
                    hue_jitter: 0.03,
                    saturation_jitter: 0.08,
                    brightness_jitter: 0.14,
                    ..Default::default()
                },
                ..base.clone()
            },
        ),
    ]
}

impl Texture {
    fn with_pattern_size(mut self, n: u32) -> Self {
        if let Pattern::Procedural { size, .. } = &mut self.pattern {
            *size = n;
        }
        self
    }
}

/// Built-in Krita-style Color Smudge / Blender presets (group `"Blenders"`).
pub fn blender_presets() -> Vec<BrushPreset> {
    let base = BrushSettings { pressure_size: false, spacing: 0.25, ..Default::default() };
    let g = |n: &str, b: BrushSettings| preset("Blenders", n, b);
    vec![
        g(
            "Blender Blur",
            BrushSettings {
                size: 48.0,
                hardness: 0.0,
                spacing: 0.12,
                smudge: Some(SmudgeSettings {
                    mode: SmudgeMode::Blur,
                    smudge_length: 0.25,
                    smudge_radius: 0.85,
                    color_rate: 0.0,
                    blur_strength: Some(0.80),
                    sample_all_layers: false,
                }),
                ..base.clone()
            },
        ),
        g(
            "Blender Basic",
            BrushSettings {
                size: 40.0,
                hardness: 0.35,
                spacing: 0.08,
                smudge: Some(SmudgeSettings {
                    mode: SmudgeMode::Dulling,
                    smudge_length: 0.72,
                    smudge_radius: 0.45,
                    color_rate: 0.0,
                    blur_strength: None,
                    sample_all_layers: false,
                }),
                ..base.clone()
            },
        ),
        g(
            "Blender Knife Edge",
            BrushSettings {
                size: 48.0,
                hardness: 0.90,
                roundness: 0.12,
                spacing: 0.06,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                smudge: Some(SmudgeSettings {
                    mode: SmudgeMode::Smearing,
                    smudge_length: 0.88,
                    smudge_radius: 0.15,
                    color_rate: 0.0,
                    blur_strength: None,
                    sample_all_layers: false,
                }),
                ..base.clone()
            },
        ),
        g(
            "Blender Textured Soft",
            BrushSettings {
                size: 48.0,
                tip: TipShape::Sampled(chalk_tip(64, 17)),
                spacing: 0.14,
                texture: paper(17, 0.55),
                smudge: Some(SmudgeSettings {
                    mode: SmudgeMode::Smearing,
                    smudge_length: 0.68,
                    smudge_radius: 0.35,
                    color_rate: 0.0,
                    blur_strength: None,
                    sample_all_layers: false,
                }),
                ..base.clone()
            },
        ),
        g(
            "Blender Rake",
            BrushSettings {
                size: 64.0,
                tip: TipShape::Sampled(rake_tip(64, 23, 5)),
                // `rake_tip` places its row of bristles along the tip X axis; rotating 90° keeps
                // the bristles swept perpendicular to `Control::Direction`.
                angle: 90.0,
                spacing: 0.08,
                shape_dynamics: ShapeDynamics { enabled: true, angle: Dynamic::controlled(Control::Direction), ..Default::default() },
                smudge: Some(SmudgeSettings {
                    mode: SmudgeMode::Smearing,
                    smudge_length: 0.85,
                    smudge_radius: 0.10,
                    color_rate: 0.0,
                    blur_strength: None,
                    sample_all_layers: false,
                }),
                ..base
            },
        ),
    ]
}

/// The built-in preset set, in display order (grouped by [`GROUPS`]).
pub fn builtin() -> Vec<BrushPreset> {
    let base = BrushSettings { pressure_size: false, spacing: 0.25, ..Default::default() };
    let mut v = general(&base);
    v.extend(dry_media(&base));
    v.extend(wet_media(&base));
    v.extend(special_effects(&base));
    v.extend(blender_presets());
    v
}

/// Find a preset by name (case-insensitive).
pub fn find<'a>(presets: &'a [BrushPreset], name: &str) -> Option<&'a BrushPreset> {
    presets.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_grouped_and_unique() {
        let v = builtin();
        assert!((60..=75).contains(&v.len()), "{}", v.len());
        let mut names: Vec<String> = v.iter().map(|p| p.name.to_ascii_lowercase()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), v.len(), "duplicate preset names");
        for g in GROUPS {
            assert!(v.iter().filter(|p| p.group == g).count() >= 5, "{g}");
        }
        assert_eq!(blender_presets().len(), 5);
        assert!(blender_presets().iter().all(|p| p.group == "Blenders" && p.brush.smudge.is_some()));
        assert!(v.iter().all(|p| p.builtin && GROUPS.contains(&p.group.as_str())));
        // Groups are contiguous, in panel order.
        let order: Vec<usize> = v.iter().filter_map(|p| GROUPS.iter().position(|g| *g == p.group)).collect();
        assert!(order.windows(2).all(|w| w[0] <= w[1]));
        // Pressure variants respond to pressure.
        let ps = find(&v, "Hard Round Pressure Size").map(|p| p.brush.shape_dynamics.size.control);
        assert_eq!(ps, Some(Control::PenPressure));
    }

    #[test]
    fn rake_preset_rotates_bristles_perpendicular_to_stroke_direction() {
        let presets = builtin();
        let rake = find(&presets, "Rake").expect("built-in Rake preset exists");
        assert_eq!(rake.brush.angle, 90.0, "Rake preset must rotate rake_tip 90° perpendicular to stroke direction");

        let mut surface = photocraft_raster::Surface::new(photocraft_color::PixelFormat::RGBA8);
        let mut brush = rake.brush.clone();
        brush.color = [0.0, 0.0, 0.0, 1.0];
        let stroke = crate::Stroke { brush, points: vec![crate::StrokePoint::new(20.0, 60.0, 1.0), crate::StrokePoint::new(140.0, 60.0, 1.0)] };
        crate::apply_stroke(&mut surface, &stroke, None, false);

        // Sample a vertical cross-section at the middle of the horizontal stroke (x = 80).
        // With 90° rotation, 7 bristles fan out vertically across ~60 px producing multiple
        // separated paint bands with lower-alpha gaps between them rather than a single thin line.
        let alphas: Vec<f32> = (20..100).map(|y| surface.rgba(80, y)[3]).collect();
        let first_ink = alphas.iter().position(|&a| a > 0.25).expect("stroke painted");
        let last_ink = alphas.iter().rposition(|&a| a > 0.25).expect("stroke painted");
        let span = last_ink - first_ink;
        assert!(span >= 35, "perpendicular rake bristles should span vertically across brush size, got {span}px");
        let mut peaks = 0usize;
        let mut in_peak = false;
        for &a in &alphas[first_ink..=last_ink] {
            if a > 0.35 && !in_peak {
                peaks += 1;
                in_peak = true;
            } else if a < 0.20 {
                in_peak = false;
            }
        }
        assert!(peaks >= 3, "horizontal Rake stroke must render separated parallel bristle tracks, got {peaks} peaks");
    }

    #[test]
    fn blender_blur_preset_decouples_blur_strength_from_smudge_length() {
        let presets = blender_presets();
        let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Blender Blur", "Blender Basic", "Blender Knife Edge", "Blender Textured Soft", "Blender Rake"]);
        assert!(presets.iter().all(|p| p.builtin));
        let blur = find(&presets, "Blender Blur").unwrap().brush.smudge.unwrap();
        assert_eq!(blur.mode, SmudgeMode::Blur);
        assert!(blur.blur_strength.is_some_and(|v| v >= 0.70));
        assert!(blur.smudge_length < 0.40);
    }

    const EXISTING_BY_GROUP: [(&str, &[&str]); 5] = [
        (
            "General",
            &[
                "Hard Round",
                "Soft Round",
                "Hard Round Fine",
                "Soft Round Large",
                "Hard Round Pressure Size",
                "Soft Round Pressure Size",
                "Hard Round Pressure Opacity",
                "Soft Round Pressure Opacity",
                "Hard Round Pressure Opacity and Flow",
                "Airbrush Soft",
                "Airbrush Pressure Flow",
                "Calligraphy Flat",
            ],
        ),
        ("Dry Media", &["Hard Pencil", "Soft Pencil", "Chalk", "Charcoal", "Pastel", "Wax Crayon", "Dry Bristle", "Rake"]),
        ("Wet Media", &["Watercolor Wet Edges", "Watercolor Wash", "Ink Pen", "Oil Bristle", "Gouache Flat", "Ink Wash Sponge"]),
        (
            "Special Effects",
            &["Spatter", "Stipple", "Confetti", "Foliage", "Grass", "Sparkle", "Sponge Texture", "Canvas Texture", "Halftone Dots", "Dual Grain"],
        ),
        ("Blenders", &["Blender Blur", "Blender Basic", "Blender Knife Edge", "Blender Textured Soft", "Blender Rake"]),
    ];

    const ADDED_BY_GROUP: [(&str, &[&str]); 4] = [
        ("General", &["Technical Liner", "Monoline Pen", "Airbrush Fine", "Airbrush Wide", "Soft Shader", "Pixel Square"]),
        ("Dry Media", &["Mechanical Pencil", "HB Pencil", "2B Pencil", "6B Pencil", "Colored Pencil", "Conte Crayon", "Dry Brush Flat"]),
        ("Wet Media", &["G-Pen", "Brush Pen", "Chisel Marker", "Alcohol Marker", "Flat Paint", "Round Paint", "Filbert Paint"]),
        ("Special Effects", &["Fine Speckle", "Soft Stipple", "Halftone Screen", "Cloud Puff", "Soft Sparkle", "Leaf Canopy"]),
    ];

    fn assert_in_range(name: &str, field: &str, value: f32, min: f32, max: f32) {
        assert!(value.is_finite() && (min..=max).contains(&value), "{name}.{field} = {value} out of {min}..={max}");
    }

    fn assert_dynamic_valid(name: &str, field: &str, d: &Dynamic, max_jitter: f32) {
        assert_in_range(name, &format!("{field}.jitter"), d.jitter, 0.0, max_jitter);
        assert_in_range(name, &format!("{field}.minimum"), d.minimum, 0.0, 1.0);
        assert!((1..=100_000).contains(&d.fade_steps), "{name}.{field}.fade_steps = {}", d.fade_steps);
        assert!(d.curve.is_linear(), "{name}.{field} should use linear response curve");
    }

    fn assert_brush_fields_safe(name: &str, b: &BrushSettings) {
        assert_in_range(name, "size", b.size, 0.5, 500.0);
        assert_in_range(name, "hardness", b.hardness, 0.0, 1.0);
        assert_in_range(name, "spacing", b.spacing, 0.01, 10.0);
        assert_in_range(name, "opacity", b.opacity, 0.0, 1.0);
        assert_in_range(name, "flow", b.flow, 0.0, 1.0);
        assert_in_range(name, "angle", b.angle, -180.0, 180.0);
        assert_in_range(name, "roundness", b.roundness, 0.01, 1.0);
        assert_in_range(name, "build_up_rate", b.build_up_rate, 0.1, 1000.0);
        assert_in_range(name, "smoothing.amount", b.smoothing.amount, 0.0, 1.0);
        for ch in b.color.into_iter().chain(b.background) {
            assert_in_range(name, "color", ch, 0.0, 1.0);
        }
        assert_dynamic_valid(name, "shape.size", &b.shape_dynamics.size, 1.0);
        assert_dynamic_valid(name, "shape.angle", &b.shape_dynamics.angle, 1.0);
        assert_dynamic_valid(name, "shape.roundness", &b.shape_dynamics.roundness, 1.0);
        assert_in_range(name, "shape.tilt_scale", b.shape_dynamics.tilt_scale, 0.0, 2.0);
        assert_dynamic_valid(name, "scatter", &b.scattering.scatter, crate::MAX_SCATTER);
        assert!((1..=16).contains(&b.scattering.count), "{name}.scattering.count = {}", b.scattering.count);
        assert_dynamic_valid(name, "scatter.count_jitter", &b.scattering.count_jitter, 1.0);
        assert_in_range(name, "texture.scale", b.texture.scale, 0.01, 20.0);
        assert_in_range(name, "texture.brightness", b.texture.brightness, -1.0, 1.0);
        assert_in_range(name, "texture.contrast", b.texture.contrast, -1.0, 1.0);
        assert_in_range(name, "texture.depth", b.texture.depth, 0.0, 1.0);
        assert_dynamic_valid(name, "texture.depth_jitter", &b.texture.depth_jitter, 1.0);
        assert_in_range(name, "dual.size", b.dual_brush.size, 0.5, 500.0);
        assert_in_range(name, "dual.hardness", b.dual_brush.hardness, 0.0, 1.0);
        assert_in_range(name, "dual.roundness", b.dual_brush.roundness, 0.01, 1.0);
        assert_in_range(name, "dual.angle", b.dual_brush.angle, -180.0, 180.0);
        assert_in_range(name, "dual.spacing", b.dual_brush.spacing, 0.01, 10.0);
        assert_in_range(name, "dual.scatter", b.dual_brush.scatter, 0.0, crate::MAX_SCATTER);
        assert!((1..=16).contains(&b.dual_brush.count), "{name}.dual_brush.count = {}", b.dual_brush.count);
        assert_dynamic_valid(name, "color.fg_bg", &b.color_dynamics.fg_bg, 1.0);
        assert_in_range(name, "color.hue_jitter", b.color_dynamics.hue_jitter, 0.0, 1.0);
        assert_in_range(name, "color.saturation_jitter", b.color_dynamics.saturation_jitter, 0.0, 1.0);
        assert_in_range(name, "color.brightness_jitter", b.color_dynamics.brightness_jitter, 0.0, 1.0);
        assert_in_range(name, "color.purity", b.color_dynamics.purity, -1.0, 1.0);
        assert_dynamic_valid(name, "transfer.opacity", &b.transfer.opacity, 1.0);
        assert_dynamic_valid(name, "transfer.flow", &b.transfer.flow, 1.0);
        assert_in_range(name, "pose.tilt_x", b.pose.tilt_x, -90.0, 90.0);
        assert_in_range(name, "pose.tilt_y", b.pose.tilt_y, -90.0, 90.0);
        assert_in_range(name, "pose.rotation", b.pose.rotation, 0.0, 360.0);
        assert_in_range(name, "pose.pressure", b.pose.pressure, 0.0, 1.0);
    }

    /// Mirrors `photocraft_engine::world_brush::convert::builtin_procedural_catalog` so every
    /// built-in sampled tip encodes symbolically in Shared Canvas without falling back to PNG.
    fn cataloged_procedural_tips() -> Vec<crate::GrayTile> {
        vec![
            chalk_tip(64, 7),
            charcoal_tip(64, 4),
            chalk_tip(64, 31),
            bristle_tip(64, 5),
            rake_tip(64, 3, 7),
            bristle_tip(64, 41),
            sponge_tip(96, 8),
            spatter_tip(64, 11, 14),
            spatter_tip(64, 77, 40),
            leaf_tip(64),
            grass_tip(96, 6, 11),
            star_tip(64),
            sponge_tip(64, 19),
            spatter_tip(48, 23, 20),
            chalk_tip(64, 17),
            rake_tip(64, 23, 5),
        ]
    }

    fn assert_tip_cataloged(name: &str, tip: &TipShape, catalog: &[crate::GrayTile]) {
        match tip {
            TipShape::Round => {}
            TipShape::Sampled(tile) => {
                assert!(tile.is_valid(), "{name}: invalid sampled tip");
                assert!(catalog.contains(tile), "{name}: sampled tip not in shared-canvas procedural catalog");
            }
            TipShape::Stored(_) => panic!("{name}: built-in preset must not use TipShape::Stored"),
        }
    }

    fn assert_pressure_floor(name: &str, field: &str, d: &Dynamic) {
        if d.control == Control::PenPressure {
            assert!((0.35..=0.75).contains(&d.minimum), "{name}.{field} pressure minimum {} must stay mouse-usable", d.minimum);
        }
    }

    fn stroke_alpha_sum(brush: &BrushSettings, pressure: f32) -> (usize, photocraft_geom::Rect, f32) {
        let pts: Vec<crate::StrokePoint> =
            (0..=20).map(|i| crate::StrokePoint { time: f64::from(i) * 16.0, ..crate::StrokePoint::new(30.0 + f64::from(i) * 8.0, 120.0, pressure) }).collect();
        let stroke = crate::Stroke { brush: BrushSettings { seed: 42, color: [0.0, 0.0, 0.0, 1.0], ..brush.clone() }, points: pts };
        let dabs = crate::dabs(&stroke);
        let mut surface = photocraft_raster::Surface::new(photocraft_color::PixelFormat::RGBA8);
        let dmg = crate::apply_stroke(&mut surface, &stroke, None, false);
        let mut sum = 0.0f32;
        for y in dmg.y0..dmg.y1 {
            for x in dmg.x0..dmg.x1 {
                sum += surface.rgba(x, y)[3];
            }
        }
        (dabs.len(), dmg, sum)
    }

    fn assert_added_preset_name_safe(group: &str, name: &str) {
        let lower = name.to_ascii_lowercase();
        assert!(!lower.contains("blend") && !lower.contains("smudge") && !lower.contains("eraser"), "{name}");
        assert!(!name.starts_with("Hard Round"), "{name}: avoid matching Hard Round taper harness");
        assert!(!matches!(lower.as_str(), "pencil" | "ink" | "airbrush"), "{name}: avoid preempting quick wheel");
        assert!(group != "General" || (!lower.contains("pencil") && !lower.contains("ink")), "{name}: avoid preempting quick wheel");
        assert!(group != "Dry Media" || !lower.contains("ink"), "{name}: avoid preempting quick wheel");
    }

    fn assert_added_preset_valid(group: &str, p: &BrushPreset) {
        let name = p.name.as_str();
        assert_eq!(p.group, group);
        assert!(p.builtin && p.brush.smudge.is_none());
        assert_eq!(p.brush.mode, photocraft_color::BlendMode::Normal);
        assert!(!p.brush.erase && !p.brush.behind);
        assert!(!p.brush.pressure_size && !p.brush.pressure_opacity);
        assert_added_preset_name_safe(group, name);
        assert!(p.brush.size < 80.0 || p.brush.spacing >= 0.15, "{name}: large brush spacing too tight ({})", p.brush.spacing);
        assert_pressure_floor(name, "shape.size", &p.brush.shape_dynamics.size);
        assert_pressure_floor(name, "transfer.opacity", &p.brush.transfer.opacity);
        assert_pressure_floor(name, "transfer.flow", &p.brush.transfer.flow);

        let encoded = serde_json::to_string(p).unwrap_or_else(|e| panic!("{name} serialize: {e}"));
        let decoded: BrushPreset = serde_json::from_str(&encoded).unwrap_or_else(|e| panic!("{name} deserialize: {e}"));
        assert_eq!(&decoded, p, "{name} serde round-trip mismatch");

        for pressure in [0.0f32, 1.0f32] {
            let (dab_count, dmg, alpha) = stroke_alpha_sum(&p.brush, pressure);
            assert!((1..=800).contains(&dab_count), "{name} p={pressure}: unexpected dab count {dab_count}");
            assert!(!dmg.is_empty(), "{name} p={pressure}: empty damage rect");
            assert!(alpha > 10.0, "{name} p={pressure}: stroke too faint (alpha_sum={alpha})");
        }
    }

    #[test]
    fn existing_and_expanded_builtin_presets_preserve_order_and_invariants() {
        assert_eq!(GROUPS, ["General", "Dry Media", "Wet Media", "Special Effects", "Blenders"]);
        let all = builtin();
        assert_eq!(all, builtin(), "built-in presets must be deterministic");
        assert_eq!(all.len(), 67, "expected 41 legacy + 26 added presets");

        for (group, expected_prefix) in EXISTING_BY_GROUP {
            let names: Vec<&str> = all.iter().filter(|p| p.group == group).map(|p| p.name.as_str()).collect();
            let extra = ADDED_BY_GROUP.iter().find(|(g, _)| *g == group).map_or(&[][..], |(_, a)| *a);
            assert!(names.starts_with(expected_prefix), "group {group} changed existing prefix order: {names:?}");
            assert_eq!(names.len(), expected_prefix.len() + extra.len(), "group {group} count mismatch");
        }

        let catalog = cataloged_procedural_tips();
        for p in &all {
            assert_brush_fields_safe(&p.name, &p.brush);
            assert_tip_cataloged(&p.name, &p.brush.tip, &catalog);
            if p.brush.dual_brush.enabled {
                assert_tip_cataloged(&p.name, &p.brush.dual_brush.tip, &catalog);
            }
            if p.brush.texture.enabled {
                match p.brush.texture.pattern {
                    Pattern::Procedural { size, .. } => assert!((8..=256).contains(&size), "{}: pattern size {size}", p.name),
                    _ => panic!("{}: built-in texture must be procedural", p.name),
                }
            }
        }

        for (group, added) in ADDED_BY_GROUP {
            for &name in added {
                let p = find(&all, name).unwrap_or_else(|| panic!("missing added preset {name}"));
                assert_added_preset_valid(group, p);
            }
        }
    }
}

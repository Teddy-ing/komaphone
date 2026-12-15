//! `retouch.colorSmudge`: Krita-style Color Smudge / Blender command for Workroom and Advanced
//! workspaces. Runs [`photocraft_paint::smudge::apply_smudge_stroke_masked`] with undo/redo,
//! deterministic journal replay, depth/colour generality, optional `sampleAllLayers`, and strict
//! parameter validation.

use photocraft_color::PixelFormat;
use photocraft_paint::smudge::{SmudgeMode, SmudgeSettings, apply_smudge_stroke_masked, smudge_stroke_read_bounds};
use photocraft_paint::{BrushSettings, MAX_BRUSH_SIZE, Stroke};
use photocraft_raster::Surface;
use serde_json::{Value, json};

use super::{MAX_STROKE_PIXELS, bad, damage_json, reject_huge_stroke, run_stroke, targets_pixels};
use crate::{Result, Session};

const CMD: &str = "retouch.colorSmudge";

fn opt_range(p: &Value, key: &str, lo: f32, hi: f32) -> Result<Option<f32>> {
    let Some(v) = p.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let n = v.as_f64().ok_or_else(|| bad(CMD, format!("`{key}` must be a number in {lo}..={hi}")))?;
    let f = n as f32;
    if !n.is_finite() || !f.is_finite() || f < lo || f > hi {
        return Err(bad(CMD, format!("`{key}` ({n}) out of range ({lo}..={hi})")));
    }
    Ok(Some(f))
}

fn opt_bool(p: &Value, key: &str) -> Result<Option<bool>> {
    let Some(v) = p.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    v.as_bool().map(Some).ok_or_else(|| bad(CMD, format!("`{key}` must be a boolean")))
}

fn parse_mode(v: &Value) -> Result<SmudgeMode> {
    let s = v.as_str().ok_or_else(|| bad(CMD, "`mode` must be a string (blur|dulling|smearing)"))?;
    match s {
        "blur" => Ok(SmudgeMode::Blur),
        "dulling" => Ok(SmudgeMode::Dulling),
        "smearing" => Ok(SmudgeMode::Smearing),
        other => Err(bad(CMD, format!("unknown mode `{other}` (blur|dulling|smearing)"))),
    }
}

fn parse_color(p: &Value, default: [f32; 4]) -> Result<[f32; 4]> {
    let Some(v) = p.get("color") else {
        return Ok(default);
    };
    if v.is_null() {
        return Ok(default);
    }
    match v {
        Value::Array(a) if a.len() == 3 || a.len() == 4 => {
            let mut out = [0.0f32, 0.0, 0.0, 1.0];
            for (i, item) in a.iter().enumerate() {
                let n = item.as_f64().ok_or_else(|| bad(CMD, "`color` components must be numbers in 0..=1"))?;
                let f = n as f32;
                if !n.is_finite() || !f.is_finite() || !(0.0..=1.0).contains(&f) {
                    return Err(bad(CMD, format!("`color[{i}]` ({n}) out of range (0..=1)")));
                }
                if let Some(slot) = out.get_mut(i) {
                    *slot = f;
                }
            }
            Ok(out)
        }
        Value::String(hex) => {
            let h = hex.trim_start_matches('#');
            if h.len() != 6 && h.len() != 8 {
                return Err(bad(CMD, "`color` hex string must be #RRGGBB or #RRGGBBAA"));
            }
            let byte = |i: usize| -> Result<f32> {
                let slice = h.get(i..i + 2).ok_or_else(|| bad(CMD, "invalid hex colour"))?;
                let u = u8::from_str_radix(slice, 16).map_err(|_| bad(CMD, "invalid hex colour"))?;
                Ok(f32::from(u) / 255.0)
            };
            let a = if h.len() == 8 { byte(6)? } else { 1.0 };
            Ok([byte(0)?, byte(2)?, byte(4)?, a])
        }
        _ => Err(bad(CMD, "`color` must be [r,g,b,a?] or #RRGGBB(AA)")),
    }
}

fn resolve_brush(s: &Session, p: &Value) -> Result<BrushSettings> {
    let mut b = s.tools.brush.clone();
    if let Some(pv) = p.get("preset")
        && !pv.is_null()
    {
        let name = pv.as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad(CMD, "`preset` must be a non-empty string"))?;
        let preset = photocraft_paint::presets::find(&s.tools.presets, name).ok_or_else(|| bad(CMD, format!("no brush preset named `{name}`")))?;
        b = preset.picked_over(&s.tools.brush);
    }
    if let Some(patch) = p.get("brush")
        && !patch.is_null()
    {
        if !patch.is_object() {
            return Err(bad(CMD, "`brush` must be a JSON object"));
        }
        b = crate::brush_cmds::merge_brush(&b, patch, CMD)?;
    }
    s.load_brush_tips(&mut b).map_err(|e| bad(CMD, e))?;
    if let Some(size) = opt_range(p, "size", 1.0, MAX_BRUSH_SIZE)? {
        b.resize_with_dual_brush(size);
    }
    if let Some(hardness) = opt_range(p, "hardness", 0.0, 100.0)? {
        b.hardness = hardness / 100.0;
    }
    if let Some(opacity) = opt_range(p, "opacity", 1.0, 100.0)? {
        b.opacity = opacity / 100.0;
    }
    if let Some(flow) = opt_range(p, "flow", 1.0, 100.0)? {
        b.flow = flow / 100.0;
    }
    if let Some(spacing) = opt_range(p, "spacing", 1.0, 1000.0)? {
        b.spacing = spacing / 100.0;
    }
    b.erase = false;
    b.seed = match p.get("seed") {
        None | Some(Value::Null) => photocraft_paint::rng::seed_from_bytes(p.get("points").map(|v| v.to_string()).unwrap_or_default().as_bytes()),
        Some(v) => v.as_u64().ok_or_else(|| bad(CMD, "`seed` must be a non-negative integer"))?,
    };
    crate::brush_cmds::validate_brush(&b, CMD)?;
    Ok(b)
}

fn resolve_smudge(brush: &BrushSettings, p: &Value) -> Result<SmudgeSettings> {
    let mut cfg = brush.smudge.unwrap_or_default();
    if let Some(sv) = p.get("smudge")
        && !sv.is_null()
    {
        if !sv.is_object() {
            return Err(bad(CMD, "`smudge` must be a JSON object"));
        }
        let parsed: SmudgeSettings = serde_json::from_value(sv.clone()).map_err(|e| bad(CMD, format!("invalid `smudge`: {e}")))?;
        for (name, val) in [("smudgeLength", parsed.smudge_length), ("smudgeRadius", parsed.smudge_radius), ("colorRate", parsed.color_rate)] {
            if !val.is_finite() || !(0.0..=1.0).contains(&val) {
                return Err(bad(CMD, format!("`smudge.{name}` ({val}) out of range (0..=1)")));
            }
        }
        if let Some(blur) = parsed.blur_strength
            && (!blur.is_finite() || !(0.0..=1.0).contains(&blur))
        {
            return Err(bad(CMD, format!("`smudge.blurStrength` ({blur}) out of range (0..=1)")));
        }
        cfg = parsed;
    }
    if let Some(mv) = p.get("mode")
        && !mv.is_null()
    {
        cfg.mode = parse_mode(mv)?;
    }
    if let Some(len) = opt_range(p, "smudgeLength", 0.0, 1.0)? {
        cfg.smudge_length = len;
    }
    if let Some(rad) = opt_range(p, "smudgeRadius", 0.0, 1.0)? {
        cfg.smudge_radius = rad;
    }
    if let Some(rate) = opt_range(p, "colorRate", 0.0, 1.0)? {
        cfg.color_rate = rate;
    }
    if let Some(blur) = opt_range(p, "blurStrength", 0.0, 1.0)? {
        cfg.blur_strength = Some(blur);
    }
    if let Some(all) = opt_bool(p, "sampleAllLayers")? {
        cfg.sample_all_layers = all;
    }
    Ok(cfg)
}

pub(super) fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let points = crate::brush_cmds::parse_points(p, CMD)?;
    let brush = resolve_brush(s, p)?;
    let settings = resolve_smudge(&brush, p)?;
    let fg_color = parse_color(p, s.tools.foreground)?;
    let id = if crate::channel_cmds::is_channel_target(p) { None } else { Some(crate::commands::layer_param(s, p)?) };
    let stroke = Stroke { brush, points };
    reject_huge_stroke(CMD, &stroke)?;
    let (_bounds, outer) = smudge_stroke_read_bounds(&stroke, &settings);
    let outer_pixels = u64::from(outer.width()).saturating_mul(u64::from(outer.height()));
    if outer_pixels > MAX_STROKE_PIXELS {
        return Err(bad(CMD, format!("stroke too large ({}×{} px, at most {MAX_STROKE_PIXELS})", outer.width(), outer.height())));
    }
    let sample_all = settings.sample_all_layers && targets_pixels(p);
    let dmg = run_stroke(s, "Color Smudge", id, p, |pre, surf, sel, lock| {
        if sample_all && !outer.is_empty() {
            let buf = photocraft_compose::render(pre, outer);
            let mut composite = Surface::new(PixelFormat::RGBA32F);
            let mut flat = Vec::with_capacity(buf.px.len().saturating_mul(4));
            for px in &buf.px {
                flat.extend_from_slice(px);
            }
            composite.write_region(outer, &flat);
            Ok(apply_smudge_stroke_masked(surf, Some(&composite), &stroke, &settings, fg_color, sel, lock))
        } else {
            Ok(apply_smudge_stroke_masked(surf, None, &stroke, &settings, fg_color, sel, lock))
        }
    })?;
    Ok(json!({ "damage": damage_json(dmg) }))
}

#[cfg(test)]
mod tests {
    use photocraft_geom::Rect;
    use serde_json::json;

    use crate::Session;

    fn session(w: u32, h: u32, depth: u64, mode: &str) -> Session {
        let mut s = Session::new();
        s.execute("file.new", json!({"width": w, "height": h, "depth": depth, "mode": mode, "background": "transparent"})).unwrap();
        s
    }

    fn paint_layer(s: &mut Session, f: impl Fn(i32, i32) -> [f32; 4]) {
        let (w, h) = {
            let st = s.active().unwrap();
            (st.doc.size.width as i32, st.doc.size.height as i32)
        };
        s.edit("setup", |doc, _| {
            let id = doc.layers[0].id;
            let surf = doc.layer_mut(id).unwrap().surface_mut().unwrap();
            let fmt = surf.format();
            let n = fmt.channels();
            let mut data = vec![0.0f32; (w * h) as usize * n];
            let mut enc = [0.0f32; 8];
            for y in 0..h {
                for x in 0..w {
                    photocraft_raster::from_rgba_into(&fmt, f(x, y), &mut enc);
                    let i = (y * w + x) as usize * n;
                    data[i..i + n].copy_from_slice(&enc[..n]);
                }
            }
            surf.write_region(Rect::new(0, 0, w, h), &data);
            Ok(Rect::new(0, 0, w, h))
        })
        .unwrap();
    }

    fn rgba(s: &Session, x: i32, y: i32) -> [f32; 4] {
        let st = s.active().unwrap();
        let id = st.active_layer.unwrap();
        st.doc.layer(id).unwrap().surface().unwrap().rgba(x, y)
    }

    #[test]
    fn color_smudge_works_at_u8_u16_and_f32_with_undo_and_replay() {
        for depth in [8u64, 16, 32] {
            let mut s = session(120, 48, depth, "rgb");
            paint_layer(&mut s, |x, _| if x < 48 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
            let before = rgba(&s, 62, 24);
            assert!(before[0] < 0.01 && before[2] > 0.99);

            let params = json!({
                "points": [[32, 24], [88, 24]],
                "size": 24,
                "hardness": 35,
                "spacing": 8,
                "mode": "dulling",
                "smudgeLength": 0.80,
                "smudgeRadius": 0.45,
                "colorRate": 0.0
            });
            let res = s.execute("retouch.colorSmudge", params.clone()).unwrap();
            assert!(res["damage"].is_array());

            let after = rgba(&s, 60, 24);
            assert!(after[0] > 0.15, "depth {depth}: red should smudge across edge: {after:?}");
            assert!(rgba(&s, 60, 2)[0] < 0.01, "depth {depth}: off-stroke untouched");

            // Undo restores exact pre-stroke pixels; redo reapplies cleanly.
            s.execute("edit.undo", json!({})).unwrap();
            let undone = rgba(&s, 60, 24);
            assert!(undone[0] < 0.01 && undone[2] > 0.99, "depth {depth}: undo failed: {undone:?}");
            s.execute("edit.redo", json!({})).unwrap();
            let redone = rgba(&s, 60, 24);
            assert!((redone[0] - after[0]).abs() < 1e-3, "depth {depth}: redo mismatch");

            // Replay from journal into a fresh identical session produces identical pixels.
            let mut s2 = session(120, 48, depth, "rgb");
            paint_layer(&mut s2, |x, _| if x < 48 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
            s2.execute("retouch.colorSmudge", params).unwrap();
            for x in 40..85 {
                let a = rgba(&s, x, 24);
                let b = rgba(&s2, x, 24);
                for c in 0..4 {
                    assert!((a[c] - b[c]).abs() < 1e-5, "depth {depth} replay diff at x={x} c={c}: {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn color_smudge_sample_all_layers_blends_from_lower_layer_onto_empty_top_layer() {
        let mut s = session(120, 48, 8, "rgb");
        paint_layer(&mut s, |x, _| if x < 48 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0, 1.0] });
        // Add an empty transparent layer on top.
        s.execute("layer.new.layer", json!({})).unwrap();
        assert_eq!(rgba(&s, 56, 24)[3], 0.0);

        // Without sampleAllLayers, smudging an empty layer leaves it transparent.
        s.execute(
            "retouch.colorSmudge",
            json!({
                "points": [[32, 24], [84, 24]],
                "size": 24,
                "mode": "smearing",
                "smudgeLength": 0.85,
                "smudgeRadius": 0.1,
                "sampleAllLayers": false
            }),
        )
        .unwrap();
        assert!(rgba(&s, 56, 24)[3] < 0.01, "without sampleAllLayers top layer stays transparent");

        // With sampleAllLayers, the empty top layer picks up and blends red/green from below.
        s.execute(
            "retouch.colorSmudge",
            json!({
                "points": [[32, 24], [84, 24]],
                "size": 24,
                "mode": "smearing",
                "smudgeLength": 0.85,
                "smudgeRadius": 0.1,
                "sampleAllLayers": true
            }),
        )
        .unwrap();
        let px = rgba(&s, 56, 24);
        assert!(px[3] > 0.5, "sampleAllLayers should deposit blended paint onto active layer: {px:?}");
        assert!(px[0] > 0.25, "red dragged across boundary onto top layer: {px:?}");
        assert_eq!(rgba(&s, 56, 2)[3], 0.0, "untouched area of top layer remains transparent");
    }

    #[test]
    fn color_smudge_supports_blender_presets_and_color_rate() {
        let mut s = session(120, 48, 8, "rgb");
        paint_layer(&mut s, |x, _| if x < 50 { [1.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        s.execute(
            "retouch.colorSmudge",
            json!({
                "preset": "Blender Blur",
                "points": [[35, 24], [75, 24]]
            }),
        )
        .unwrap();
        let edge = rgba(&s, 51, 24);
        assert!(edge[1] > 0.1 && edge[1] < 0.9, "Blender Blur should soften edge: {edge:?}");

        // colorRate mixes foreground colour into the stroke.
        let mut s2 = session(80, 40, 8, "rgb");
        s2.execute("tools.setColors", json!({"foreground": "#0000ff"})).unwrap();
        s2.execute(
            "retouch.colorSmudge",
            json!({
                "points": [[20, 20], [60, 20]],
                "size": 20,
                "mode": "dulling",
                "smudgeLength": 0.5,
                "colorRate": 0.8
            }),
        )
        .unwrap();
        let p = rgba(&s2, 40, 20);
        assert!(p[3] > 0.4 && p[2] > 0.9 && p[0] < 0.05, "colorRate should deposit blue foreground: {p:?}");
    }

    #[test]
    fn color_smudge_rejects_adversarial_and_invalid_params() {
        let mut s = session(40, 40, 8, "rgb");
        let bad_cases = [
            json!({}),
            json!({"points": []}),
            json!({"points": [[1e9, 0], [0, 0]]}),
            json!({"points": [[10, 10], [20, 20]], "mode": "bogus"}),
            json!({"points": [[10, 10], [20, 20]], "mode": 42}),
            json!({"points": [[10, 10], [20, 20]], "smudgeLength": -0.1}),
            json!({"points": [[10, 10], [20, 20]], "smudgeLength": 1.5}),
            json!({"points": [[10, 10], [20, 20]], "smudgeRadius": 2.0}),
            json!({"points": [[10, 10], [20, 20]], "colorRate": -1.0}),
            json!({"points": [[10, 10], [20, 20]], "blurStrength": -0.1}),
            json!({"points": [[10, 10], [20, 20]], "blurStrength": 1.5}),
            json!({"points": [[10, 10], [20, 20]], "blurStrength": "fast"}),
            json!({"points": [[10, 10], [20, 20]], "sampleAllLayers": "yes"}),
            json!({"points": [[10, 10], [20, 20]], "size": 0}),
            json!({"points": [[10, 10], [20, 20]], "size": 999999}),
            json!({"points": [[10, 10], [20, 20]], "opacity": 0}),
            json!({"points": [[10, 10], [20, 20]], "hardness": 150}),
            json!({"points": [[10, 10], [20, 20]], "preset": "NonExistentPreset"}),
            json!({"points": [[10, 10], [20, 20]], "smudge": "not-an-object"}),
            json!({"points": [[10, 10], [20, 20]], "smudge": {"smudgeLength": 5.0}}),
            json!({"points": [[10, 10], [20, 20]], "smudge": {"blurStrength": 2.0}}),
            json!({"points": [[10, 10], [20, 20]], "smudge": {"blurStrength": -0.5}}),
            json!({"points": [[10, 10], [20, 20]], "color": "#zzz"}),
            json!({"points": [[10, 10], [20, 20]], "color": [2.0, 0.0, 0.0]}),
            json!({"points": [[10, 10], [20, 20]], "layer": 999999}),
        ];
        for p in bad_cases {
            assert!(s.execute("retouch.colorSmudge", p.clone()).is_err(), "expected Err for {p}");
        }
    }

    #[test]
    fn color_smudge_blur_strength_zero_is_identity_and_positive_blurs() {
        let mut s = session(100, 48, 8, "rgb");
        paint_layer(&mut s, |x, _| if x < 50 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        s.execute(
            "retouch.colorSmudge",
            json!({
                "points": [[30, 24], [70, 24]],
                "size": 24,
                "mode": "blur",
                "smudgeLength": 0.0,
                "smudgeRadius": 0.85,
                "colorRate": 0.0,
                "blurStrength": 0.0
            }),
        )
        .unwrap();
        assert!(rgba(&s, 50, 24)[0] < 0.01 && rgba(&s, 50, 24)[2] > 0.99, "blurStrength=0 & smudgeLength=0 must be identity");

        s.execute(
            "retouch.colorSmudge",
            json!({
                "points": [[30, 24], [70, 24]],
                "size": 24,
                "mode": "blur",
                "smudgeLength": 0.0,
                "smudgeRadius": 0.85,
                "colorRate": 0.0,
                "blurStrength": 0.80
            }),
        )
        .unwrap();
        let edge = rgba(&s, 50, 24);
        assert!(edge[0] > 0.15 && edge[2] < 0.85, "blurStrength=0.80 should soften edge: {edge:?}");
    }
}

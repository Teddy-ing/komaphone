//! The painting cursor for brushes with a tip shape: sampled tip outlines and rotated or
//! flattened round tips. Everything else falls back to the plain circle (`tool_cursor`).

use std::sync::Arc;

use egui::{CursorIcon, Painter, Pos2, Vec2};
use photocraft_paint::brush::{BrushSettings, TipShape};

/// Below this on-screen radius an outline is unreadable: show the crosshair instead.
const MIN_RADIUS: f32 = 3.0;

/// Minimum pointer displacement (in logical screen points) before updating the dynamic
/// directional brush cursor heading, preventing idle hover jitter.
pub(crate) const DIRECTION_DEADZONE_PT: f32 = 3.0;

/// Tracks recent pointer motion in screen points to drive `Control::Direction` and
/// `Control::InitialDirection` cursor outlines for both mouse and stylus input.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DirectionalCursorTracker {
    last_pos: Option<Pos2>,
    heading: Option<Vec2>,
    initial_heading: Option<Vec2>,
    was_pressed: bool,
}

fn vec_to_direction_rad(v: Vec2) -> Option<f32> {
    if !v.x.is_finite() || !v.y.is_finite() || (v.x == 0.0 && v.y == 0.0) {
        return None;
    }
    let rad = (-v.y).atan2(v.x);
    rad.is_finite().then_some(rad)
}

impl DirectionalCursorTracker {
    /// Feed a screen pointer position and primary-press state, returning
    /// `(direction_rad, initial_direction_rad)` in screen-oriented document coordinates
    /// (`(-dy).atan2(dx)`).
    pub(crate) fn update(&mut self, pos: Pos2, pressed: bool) -> (Option<f32>, Option<f32>) {
        if pos.x.is_finite() && pos.y.is_finite() {
            match self.last_pos {
                None => {
                    self.last_pos = Some(pos);
                }
                Some(prev) => {
                    let delta = pos - prev;
                    let dist = delta.length();
                    if dist.is_finite() && dist >= DIRECTION_DEADZONE_PT {
                        let unit = delta / dist;
                        if unit.x.is_finite() && unit.y.is_finite() {
                            let next = match self.heading {
                                Some(prev_dir) => {
                                    let alpha = (dist / 10.0).clamp(0.55, 1.0);
                                    let blended = prev_dir * (1.0 - alpha) + unit * alpha;
                                    let len = blended.length();
                                    if len.is_finite() && len > 1e-4 { blended / len } else { unit }
                                }
                                None => unit,
                            };
                            if next.x.is_finite() && next.y.is_finite() {
                                self.heading = Some(next);
                            }
                            self.last_pos = Some(pos);
                        }
                    }
                }
            }
        }
        if pressed {
            if !self.was_pressed || self.initial_heading.is_none() {
                self.initial_heading = self.heading;
            }
        } else {
            self.initial_heading = None;
        }
        self.was_pressed = pressed;
        (self.direction_rad(), self.initial_direction_rad())
    }

    /// Same as [`Self::update`], mapping the tracked screen headings into document space
    /// through `xf` so rotated/flipped views keep the outline aligned with strokes.
    pub(crate) fn update_for_view(&mut self, xf: &crate::canvas::ViewXform, pos: Pos2, pressed: bool) -> (Option<f32>, Option<f32>) {
        let _ = self.update(pos, pressed);
        let dir = self.heading.and_then(|h| vec_to_direction_rad(xf.unmap_vec(h)));
        let init_h = if self.was_pressed { self.initial_heading } else { self.heading };
        let init_dir = init_h.and_then(|h| vec_to_direction_rad(xf.unmap_vec(h)));
        (dir, init_dir)
    }

    pub(crate) fn direction_rad(&self) -> Option<f32> {
        self.heading.and_then(vec_to_direction_rad)
    }

    pub(crate) fn initial_direction_rad(&self) -> Option<f32> {
        let h = if self.was_pressed { self.initial_heading } else { self.heading };
        h.and_then(vec_to_direction_rad)
    }
}

/// Update the per-viewport/canvas [`DirectionalCursorTracker`] stored in `egui::Context`
/// temp data and return `(direction_rad, initial_direction_rad)`. When `xf` is `Some`, the
/// tracked screen heading is mapped through `xf` into document space so rotated/flipped views
/// keep the outline aligned with strokes.
pub(crate) fn track_pointer_direction(
    ctx: &egui::Context,
    id: egui::Id,
    xf: Option<&crate::canvas::ViewXform>,
    pos: Pos2,
    pressed: bool,
) -> (Option<f32>, Option<f32>) {
    ctx.data_mut(|d| {
        let tracker = d.get_temp_mut_or_default::<DirectionalCursorTracker>(id);
        match xf {
            Some(xf) => tracker.update_for_view(xf, pos, pressed),
            None => tracker.update(pos, pressed),
        }
    })
}

#[derive(Clone)]
struct Cached {
    key: Key,
    rings: Option<Arc<Vec<Vec<[f32; 2]>>>>,
}

/// The brush fields an outline depends on.
#[derive(Clone)]
struct Key {
    tip: TipShape,
    angle: f32,
    roundness: f32,
    hardness: f32,
    flip_x: bool,
    flip_y: bool,
    full: bool,
}

impl Key {
    fn of(b: &BrushSettings, full: bool) -> Self {
        Self { tip: b.tip.clone(), angle: b.angle, roundness: b.roundness, hardness: b.hardness, flip_x: b.flip_x, flip_y: b.flip_y, full }
    }
    fn matches(&self, b: &BrushSettings, full: bool) -> bool {
        self.tip == b.tip
            && self.angle == b.angle
            && self.roundness == b.roundness
            && self.hardness == b.hardness
            && self.flip_x == b.flip_x
            && self.flip_y == b.flip_y
            && self.full == full
    }
}

/// The screen vectors of one tip radius (`size / 2` document pixels) along the document's x and
/// y axes: the view's zoom, rotation, flip and pixel aspect, which the outline follows as the
/// stroke does.
pub(crate) fn tip_axes(xf: &crate::canvas::ViewXform, size: f32) -> [Vec2; 2] {
    let r = if size.is_finite() { size.max(0.0) / 2.0 } else { 0.0 };
    [xf.map_vec(Vec2::new(r, 0.0)), xf.map_vec(Vec2::new(0.0, r))]
}

/// Apply pen and directional orientation after the cached tip shape, in document space before
/// the view. Keeping this outside `rings` avoids retracing a sampled tip on every tablet sample.
#[cfg(test)]
pub(crate) fn pen_axes(xf: &crate::canvas::ViewXform, brush: &BrushSettings, pen: Option<crate::stylus::PenSample>) -> [Vec2; 2] {
    pen_axes_with_direction(xf, brush, pen, None, None)
}

/// Apply pen and/or pointer-motion orientation (`Control::Direction`, `Control::InitialDirection`)
/// in document space before the view. `direction_rad` and `initial_direction_rad` follow
/// `dynamics.rs` (`(-dy).atan2(dx)` in document coordinates) and work even when `pen` is `None`.
pub(crate) fn pen_axes_with_direction(
    xf: &crate::canvas::ViewXform,
    brush: &BrushSettings,
    pen: Option<crate::stylus::PenSample>,
    direction_rad: Option<f32>,
    initial_direction_rad: Option<f32>,
) -> [Vec2; 2] {
    use photocraft_paint::brush::Control;
    use photocraft_paint::dynamics::{StepInput, apply_pose, control_angle};
    let axes = tip_axes(xf, brush.size);
    if !brush.shape_dynamics.enabled {
        return axes;
    }
    let sd = &brush.shape_dynamics;
    let direction = direction_rad.filter(|a| a.is_finite()).unwrap_or(0.0);
    let initial_direction = initial_direction_rad.filter(|a| a.is_finite()).unwrap_or(0.0);
    let point = pen.map(|sample| {
        let sample = sample.sanitized();
        apply_pose(
            brush,
            photocraft_paint::StrokePoint {
                pressure: sample.pressure,
                tilt_x: sample.tilt_x,
                tilt_y: sample.tilt_y,
                rotation: sample.rotation,
                ..Default::default()
            },
        )
    });
    let step = StepInput { point: point.unwrap_or_default(), direction, initial_direction, step: 0 };
    let mut angle = match sd.angle.control {
        Control::PenTilt | Control::Rotation if point.is_some() => control_angle(sd.angle.control, sd.angle.fade_steps, &step),
        Control::Direction | Control::InitialDirection => control_angle(sd.angle.control, sd.angle.fade_steps, &step),
        _ => 0.0,
    };
    if let Some(pt) = point
        && sd.brush_projection
    {
        angle += pt.rotation;
    }
    if !angle.is_finite() {
        angle = 0.0;
    }
    let (sn, cs) = angle.to_radians().sin_cos();
    let project = |v: Vec2| {
        let Some(pt) = point else {
            return v;
        };
        if !sd.brush_projection {
            return v;
        }
        let tilt = pt.tilt_x.hypot(pt.tilt_y).clamp(0.0, 90.0);
        if !tilt.is_finite() || tilt == 0.0 {
            return v;
        }
        let direction = Vec2::new(pt.tilt_x, pt.tilt_y).normalized();
        v + direction * v.dot(direction) * (tilt.to_radians().cos().max(0.05) - 1.0)
    };
    let x = project(Vec2::new(cs, -sn));
    let y = project(Vec2::new(sn, cs));
    let out = [axes[0] * x.x + axes[1] * x.y, axes[0] * y.x + axes[1] * y.y];
    if out.iter().all(|v| v.x.is_finite() && v.y.is_finite()) { out } else { axes }
}

/// Rings in radius units (document orientation) on screen, through [`tip_axes`].
fn on_screen(rings: &[Vec<[f32; 2]>], axes: [Vec2; 2]) -> Vec<Vec<Vec2>> {
    rings.iter().map(|r| r.iter().map(|p| axes[0] * p[0] + axes[1] * p[1]).collect()).collect()
}

/// The brush cursor at `at`. `radius` is the tip's screen radius (size / 2 at the current zoom),
/// for the plain circle; `axes` comes from [`tip_axes`], for a traced outline. `normal` is
/// Preferences › Cursors "Normal Brush Tip" (the 50 % contour, not the full tip).
pub(crate) fn cursor(painter: &Painter, at: Pos2, brush: &BrushSettings, radius: f32, axes: [Vec2; 2], normal: bool, centre: bool) -> CursorIcon {
    let anisotropic = (axes[0].length_sq() - axes[1].length_sq()).abs() > 0.001 || axes[0].dot(axes[1]).abs() > 0.001;
    let outline = rings(painter.ctx(), brush, !normal).or_else(|| {
        // A round tip becomes an ellipse under projection (or a non-square pixel aspect).
        anisotropic.then(|| photocraft_paint::outline::tip_outline(brush, !normal).map(Arc::new)).flatten()
    });
    if let Some(rings) = outline {
        let pts = on_screen(&rings, axes);
        let extent = pts.iter().flatten().fold(0.0f32, |m, p| m.max(p.length()));
        if extent < MIN_RADIUS {
            return crate::tool_cursor::crosshair(painter, at, 4.0, 0.0);
        }
        return crate::tool_cursor::outline(painter, at, pts, centre);
    }
    let r = if normal { photocraft_paint::half_coverage_radius(radius, brush.hardness).max(1.0) } else { radius };
    crate::tool_cursor::circle(painter, at, r, centre)
}

/// The tip outline in radius units, cached across frames; `None` when the plain circle says it all
/// (a plain round tip) or the tip has no traceable shape.
pub(crate) fn rings(ctx: &egui::Context, brush: &BrushSettings, full: bool) -> Option<Arc<Vec<Vec<[f32; 2]>>>> {
    if matches!(brush.tip, TipShape::Round) && brush.angle == 0.0 && brush.roundness >= 1.0 {
        return None;
    }
    let id = egui::Id::unique("photocraft-tip-outline");
    if let Some(c) = ctx.data(|d| d.get_temp::<Cached>(id))
        && c.key.matches(brush, full)
    {
        return c.rings;
    }
    let traced = photocraft_paint::outline::tip_outline(brush, full).map(Arc::new);
    ctx.data_mut(|d| d.insert_temp(id, Cached { key: Key::of(brush, full), rings: traced.clone() }));
    traced
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::ViewXform;
    use egui::{Rect, pos2};

    fn view(rotation: f32, flip: bool, aspect: f32) -> ViewXform {
        ViewXform { rect: Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(400.0, 300.0)), zoom: 2.0, center: [50.0, 40.0], flip, rotation, aspect }
    }

    fn close(a: Vec2, b: Vec2) -> bool {
        (a - b).length() < 1e-4
    }

    /// Component timing only: outline transformation and OS bitmap generation, not presentation
    /// or tablet latency. Run explicitly in release mode on the same runner for both cases.
    #[test]
    #[ignore]
    fn pen_cursor_cost_probe() {
        let mut brush = BrushSettings { size: 60.0, roundness: 0.25, hardness: 1.0, ..Default::default() };
        brush.shape_dynamics.enabled = true;
        brush.shape_dynamics.angle.control = photocraft_paint::brush::Control::Rotation;
        let xf = view(0.0, false, 1.0);
        for dynamic in [false, true] {
            let ctx = egui::Context::default();
            for sample in 0..5 {
                let start = std::time::Instant::now();
                let _ = ctx.run_ui(Default::default(), |ui| {
                    for i in 0..360 {
                        let axes = if dynamic {
                            pen_axes(&xf, &brush, Some(crate::stylus::PenSample { rotation: i as f32, ..Default::default() }))
                        } else {
                            tip_axes(&xf, brush.size)
                        };
                        std::hint::black_box(cursor(ui.painter(), pos2(100.0, 100.0), &brush, 60.0, axes, false, false));
                    }
                });
                println!("PEN_CURSOR_COST dynamic={dynamic} sample={sample} us_per_update={:.3}", start.elapsed().as_secs_f64() * 1e6 / 360.0);
            }
        }
    }

    #[test]
    fn pen_orientation_preserves_mouse_and_disabled_dynamics() {
        let mut brush = BrushSettings::default();
        brush.shape_dynamics.angle.control = photocraft_paint::brush::Control::Rotation;
        let pen = crate::stylus::PenSample { rotation: 90.0, ..Default::default() };
        let xf = view(30.0, true, 2.0);
        assert_eq!(pen_axes(&xf, &brush, Some(pen)), tip_axes(&xf, brush.size));
        brush.shape_dynamics.enabled = true;
        assert_eq!(pen_axes(&xf, &brush, None), tip_axes(&xf, brush.size));
    }

    #[test]
    fn pen_pose_rotation_precedes_the_view_and_reuses_the_tip_cache() {
        let mut brush = BrushSettings { size: 20.0, roundness: 0.25, ..Default::default() };
        brush.shape_dynamics.enabled = true;
        brush.shape_dynamics.angle.control = photocraft_paint::brush::Control::Rotation;
        brush.pose.enabled = true;
        brush.pose.override_rotation = true;
        brush.pose.rotation = 90.0;
        let ctx = egui::Context::default();
        let cached = rings(&ctx, &brush, true).unwrap();
        for (rotation, flip, aspect) in [(0.0, false, 1.0), (30.0, true, 2.0)] {
            let xf = view(rotation, flip, aspect);
            let axes = pen_axes(&xf, &brush, Some(crate::stylus::PenSample::default()));
            assert!(close(axes[0], xf.map_vec(Vec2::new(0.0, -10.0))));
            assert!(close(axes[1], xf.map_vec(Vec2::new(10.0, 0.0))));
            assert!(Arc::ptr_eq(&cached, &rings(&ctx, &brush, true).unwrap()));
        }
    }

    #[test]
    fn brush_projection_shortens_the_tilt_axis() {
        let mut brush = BrushSettings { size: 20.0, ..Default::default() };
        brush.shape_dynamics.enabled = true;
        brush.shape_dynamics.brush_projection = true;
        let xf = view(0.0, false, 1.0);
        let axes = pen_axes(&xf, &brush, Some(crate::stylus::PenSample { tilt_x: 60.0, ..Default::default() }));
        assert!(close(axes[0], Vec2::new(10.0, 0.0)));
        assert!(close(axes[1], Vec2::new(0.0, 20.0)));
        assert_eq!(pen_axes(&xf, &brush, Some(crate::stylus::PenSample::default())), tip_axes(&xf, brush.size));
    }

    /// The axes are the screen offsets of the document points one radius right of and below the
    /// pointer, whatever the view does.
    #[test]
    fn tip_axes_follow_the_view_like_to_screen() {
        for (rotation, flip, aspect) in [(0.0, false, 1.0), (30.0, false, 1.0), (-90.0, true, 1.0), (45.0, true, 2.0), (200.0, false, 0.5)] {
            let xf = view(rotation, flip, aspect);
            let [ex, ey] = tip_axes(&xf, 20.0);
            let o = xf.to_screen(60.0, 30.0);
            assert!(close(ex, xf.to_screen(70.0, 30.0) - o), "x axis at {rotation}°, flip {flip}, aspect {aspect}");
            assert!(close(ey, xf.to_screen(60.0, 40.0) - o), "y axis at {rotation}°, flip {flip}, aspect {aspect}");
        }
    }

    /// An unrotated, unflipped view gives what upstream's radius scaling gave.
    #[test]
    fn a_plain_view_scales_the_outline_by_the_screen_radius() {
        let rings = vec![vec![[1.0, 0.0], [0.0, 0.5], [-1.0, 0.0]]];
        let pts = on_screen(&rings, tip_axes(&view(0.0, false, 1.0), 20.0));
        let want = [Vec2::new(20.0, 0.0), Vec2::new(0.0, 10.0), Vec2::new(-20.0, 0.0)];
        assert!(pts[0].iter().zip(want).all(|(a, b)| close(*a, b)), "{pts:?}");
    }

    /// A tip pointing along the document's x axis points down the screen in a view turned 90°,
    /// and left in a flipped one.
    #[test]
    fn the_outline_turns_and_flips_with_the_view() {
        let rings = vec![vec![[1.0, 0.0]]];
        let turned = on_screen(&rings, tip_axes(&view(90.0, false, 1.0), 20.0));
        assert!(close(turned[0][0], Vec2::new(0.0, 20.0)), "{turned:?}");
        let flipped = on_screen(&rings, tip_axes(&view(0.0, true, 1.0), 20.0));
        assert!(close(flipped[0][0], Vec2::new(-20.0, 0.0)), "{flipped:?}");
    }

    #[test]
    fn hostile_sizes_give_finite_axes() {
        for size in [f32::NAN, f32::INFINITY, -5.0, 0.0] {
            let [ex, ey] = tip_axes(&view(30.0, true, 1.0), size);
            assert!(ex.x.is_finite() && ex.y.is_finite() && ey.x.is_finite() && ey.y.is_finite(), "size {size}");
        }
    }

    #[test]
    fn directional_cursor_rotates_with_motion_and_respects_deadzone() {
        let presets = photocraft_paint::presets::builtin();
        let rake = photocraft_paint::presets::find(&presets, "Rake").expect("Rake preset").brush.clone();
        let blender_rake = photocraft_paint::presets::find(&presets, "Blender Rake").expect("Blender Rake preset").brush.clone();
        let xf = view(0.0, false, 1.0);
        let ctx = egui::Context::default();
        let id = egui::Id::unique("test-directional-cursor");

        // 1. First sample establishes anchor without a heading yet.
        assert_eq!(track_pointer_direction(&ctx, id, None, pos2(100.0, 100.0), false), (None, None));
        // Zero-delta stays finite and preserves None.
        assert_eq!(track_pointer_direction(&ctx, id, None, pos2(100.0, 100.0), false), (None, None));
        // Sub-deadzone (< 3.0 pt) jitter does not invent a heading.
        assert_eq!(track_pointer_direction(&ctx, id, None, pos2(102.0, 101.0), false), (None, None));

        // 2. Move right >= 3.0 pt -> direction = 0.0 rad (east).
        let (dir_right, init_right) = track_pointer_direction(&ctx, id, None, pos2(120.0, 100.0), false);
        assert!(dir_right.is_some_and(|d| d.abs() < 1e-4), "expected 0 rad moving right, got {dir_right:?}");
        assert_eq!(init_right, dir_right);

        // 3. Idle hover jitter (< 3.0 pt around (120, 100)) freezes the last valid heading.
        for jitter in [pos2(121.0, 101.5), pos2(118.5, 99.0), pos2(120.0, 102.5)] {
            let (d, _) = track_pointer_direction(&ctx, id, None, jitter, false);
            assert_eq!(d, dir_right, "sub-deadzone jitter at {jitter:?} must preserve heading");
        }

        // 4. Slow steady drag (1.5 pt per step) accumulates past 3.0 pt from anchor and updates cleanly.
        assert_eq!(track_pointer_direction(&ctx, id, None, pos2(120.0, 101.5), false).0, dir_right);
        let (dir_down_step, _) = track_pointer_direction(&ctx, id, None, pos2(120.0, 103.5), false);
        assert!(dir_down_step.is_some_and(|d| d < -0.5), "accumulated downward drag must rotate heading, got {dir_down_step:?}");

        // 5. Large downward move -> -FRAC_PI_2 (-90 deg).
        let (dir_down, _) = track_pointer_direction(&ctx, id, None, pos2(120.0, 130.0), false);
        assert!(dir_down.is_some_and(|d| (d + std::f32::consts::FRAC_PI_2).abs() < 1e-3), "expected -pi/2 downward, got {dir_down:?}");

        // 6. Verify Rake and Blender Rake (mouse, pen = None) rotate outline polygons perpendicular to motion!
        for (name, brush) in [("Rake", &rake), ("Blender Rake", &blender_rake)] {
            let tip_rings = rings(&ctx, brush, true).expect("rake brush has traced outline");
            // Moving right: Rake's angle=90 places bristles vertically (tall height > narrow width).
            let axes_right = pen_axes_with_direction(&xf, brush, None, dir_right, dir_right);
            // Moving down: direction=-90 rotates bristles horizontally (wide width > short height).
            let axes_down = pen_axes_with_direction(&xf, brush, None, dir_down, dir_down);
            assert!(
                !close(axes_right[0], axes_down[0]) || !close(axes_right[1], axes_down[1]),
                "{name}: mouse axes must rotate between rightward and downward motion"
            );

            let span = |pts: &[Vec<Vec2>]| -> (f32, f32) {
                let (mut x0, mut x1, mut y0, mut y1) = (f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::NEG_INFINITY);
                for p in pts.iter().flatten() {
                    x0 = x0.min(p.x);
                    x1 = x1.max(p.x);
                    y0 = y0.min(p.y);
                    y1 = y1.max(p.y);
                }
                (x1 - x0, y1 - y0)
            };
            let (w_r, h_r) = span(&on_screen(&tip_rings, axes_right));
            let (w_d, h_d) = span(&on_screen(&tip_rings, axes_down));
            assert!(h_r > w_r * 2.0, "{name}: moving right should align bristles vertically (h={h_r} > w={w_r})");
            assert!(w_d > h_d * 2.0, "{name}: moving down should align bristles horizontally (w={w_d} > h={h_d})");
        }

        // 7. Pointer-down locks initial_direction while Direction continues updating; release unlocks.
        let mut tracker = DirectionalCursorTracker::default();
        assert_eq!(tracker.update(pos2(10.0, 10.0), false), (None, None));
        let (d0, i0) = tracker.update(pos2(30.0, 10.0), false); // east (0 rad)
        assert!(d0.is_some_and(|a| a.abs() < 1e-4));
        assert_eq!(i0, d0);
        // Press down at east heading, then drag south.
        let (d_press, i_press) = tracker.update(pos2(30.0, 10.0), true);
        assert_eq!(d_press, d0);
        assert_eq!(i_press, d0);
        let (d_drag, i_drag) = tracker.update(pos2(30.0, 35.0), true);
        assert!(d_drag.is_some_and(|a| (a + std::f32::consts::FRAC_PI_2).abs() < 1e-3));
        assert_eq!(i_drag, d0, "initial_direction must stay locked while pressed");

        let mut init_brush = rake.clone();
        init_brush.shape_dynamics.angle.control = photocraft_paint::brush::Control::InitialDirection;
        let axes_locked = pen_axes_with_direction(&xf, &init_brush, None, d_drag, i_drag);
        let axes_initial = pen_axes_with_direction(&xf, &init_brush, None, d0, d0);
        assert!(close(axes_locked[0], axes_initial[0]) && close(axes_locked[1], axes_initial[1]));

        // Release unlocks initial_direction back to current heading.
        let (d_rel, i_rel) = tracker.update(pos2(30.0, 35.0), false);
        assert_eq!(i_rel, d_rel);

        // 8. Hostile NaN / Inf / non-finite angles stay finite and never panic.
        let (d_nan, i_nan) = tracker.update(pos2(f32::NAN, f32::INFINITY), true);
        assert!(d_nan.is_some_and(f32::is_finite) && i_nan.is_some_and(f32::is_finite));
        for bad in [Some(f32::NAN), Some(f32::INFINITY), Some(f32::NEG_INFINITY)] {
            let axes = pen_axes_with_direction(&xf, &rake, None, bad, bad);
            assert!(axes.iter().all(|v| v.x.is_finite() && v.y.is_finite()));
        }

        // 9. View rotation / flip keeps screen motion aligned with document direction.
        let xf_rot = view(90.0, false, 1.0);
        let mut rot_tracker = DirectionalCursorTracker::default();
        rot_tracker.update_for_view(&xf_rot, pos2(50.0, 50.0), false);
        let (doc_dir, _) = rot_tracker.update_for_view(&xf_rot, pos2(50.0, 70.0), false);
        // Moving down on a 90° CW-rotated view corresponds to moving +x (0 rad) in document space.
        assert!(doc_dir.is_some_and(|a| a.abs() < 1e-3), "90° rotated view downward motion -> 0 doc rad, got {doc_dir:?}");
    }
}

//! Shared continuous-canvas draft stroke and frame-sample helpers used by both
//! `komaphone_canvas` and `komaphone_world`.

use photocraft_engine::scene::{self, RegionKey, Srgba, Viewport, coordinates};
use serde::Serialize;
use std::collections::VecDeque;

pub(crate) const MAX_FRAME_SAMPLES: usize = 240;

/// Previous eframe CPU UI/tessellation duration and wall frame-start interval.
/// CPU time excludes surface acquisition, queue submission and presentation.
/// The interval includes scheduling/display waits, but neither value measures
/// GPU completion or input-to-display latency.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CanvasFrameSample {
    pub frame: u64,
    pub cpu_ms: f64,
    pub interval_ms: Option<f64>,
}

/// Retain a bounded measurement ring without persisting transient timings.
pub(crate) fn record_frame_sample(
    frame_samples: &mut VecDeque<CanvasFrameSample>,
    previous_frame_time: &mut Option<f64>,
    frame: u64,
    cpu_ms: f64,
    at_seconds: f64,
) {
    if !cpu_ms.is_finite() || cpu_ms < 0.0 || !at_seconds.is_finite() || at_seconds < 0.0 || frame_samples.back().is_some_and(|sample| sample.frame >= frame) {
        return;
    }
    let interval_ms = match *previous_frame_time {
        Some(previous) => {
            let elapsed = (at_seconds - previous) * 1000.0;
            if !elapsed.is_finite() || elapsed <= 0.0 {
                return;
            }
            Some(elapsed)
        }
        None => None,
    };
    if frame_samples.len() >= MAX_FRAME_SAMPLES {
        frame_samples.pop_front();
    }
    frame_samples.push_back(CanvasFrameSample { frame, cpu_ms, interval_ms });
    *previous_frame_time = Some(at_seconds);
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DraftStroke {
    pub(crate) viewport: Viewport,
    pub(crate) anchor: RegionKey,
    pub(crate) points: Vec<[f64; 2]>,
    pub(crate) width: f64,
    pub(crate) color: Srgba,
    pub(crate) erase: bool,
    pub(crate) warning: Option<String>,
}

pub(crate) fn append_draft(draft: &mut DraftStroke, screen: [f64; 2]) -> Result<(), String> {
    let point = coordinates::screen_to_point(&draft.viewport, screen)
        .and_then(|point| coordinates::local_at(&draft.anchor, point))
        .map_err(|error| error.to_string())?;
    if point.iter().any(|value| value.abs() > scene::MAX_STROKE_LOCAL) {
        return Err("This stroke reached its local extent. Release the mouse and start another stroke to continue.".into());
    }
    if draft.points.last().is_some_and(|last| ((last[0] - point[0]).hypot(last[1] - point[1]) * draft.viewport.camera.zoom) < 0.25) {
        return Ok(());
    }
    if draft.points.len() >= scene::MAX_POINTS {
        return Err("This stroke reached its sample limit. Release the mouse and start another stroke to continue.".into());
    }
    draft.points.push(point);
    Ok(())
}

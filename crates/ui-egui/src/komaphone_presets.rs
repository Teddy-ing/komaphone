//! Komaphone brush preset metadata, filtering, per-preset remembered overrides,
//! and right-dock split ratios, persisted inside `Preferences::komaphone_view`.
//!
//! All data is local-only (never synced to the server or other users). Missing
//! or malformed fields in saved JSON fall back cleanly to bounded defaults.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use photocraft_color::BlendMode;
use photocraft_engine::BrushSettings;
use photocraft_paint::{BrushPreset, MAX_BRUSH_SIZE};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::komaphone_quick_wheel::{QuickWheelState, RECENT_COLOR_LIMIT};
use crate::komaphone_workspace::{hides_blender_ui, is_blender_preset};
use crate::{PhotocraftApp, Tool};

/// Default vertical fraction for the top Color pane.
pub const DEFAULT_COLOR_FRAC: f32 = 0.28;
/// Default vertical fraction for the middle Layers pane (Brush Presets gets the rest).
pub const DEFAULT_LAYERS_FRAC: f32 = 0.44;
/// Maximum number of favorited preset names persisted.
pub const MAX_FAVORITES: usize = 256;
/// Maximum number of distinct custom tags persisted.
pub const MAX_CUSTOM_TAGS: usize = 64;
/// Maximum number of tags assigned to a single preset.
pub const MAX_TAGS_PER_PRESET: usize = 16;
/// Maximum Unicode scalar value length of a custom tag.
pub const MAX_TAG_CHARS: usize = 32;
/// Maximum number of per-preset override entries persisted.
pub const MAX_PRESET_OVERRIDES: usize = 512;

const MIN_SPLIT_FRAC: f32 = 0.05;
const MAX_SPLIT_FRAC: f32 = 0.90;
const SPLIT_EPS: f32 = 1e-4;
const SIZE_EPS: f32 = 1e-3;
const UNIT_EPS: f32 = 1e-4;
const ANGLE_EPS: f32 = 1e-3;

const RESERVED_FILTER_NAMES: [&str; 2] = ["All", "Favorites"];

/// Normalized vertical split fractions for the 3-pane stacked right dock:
/// `color` (top), `layers` (middle), and `1.0 - color - layers` (Brush Presets, bottom).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DockSplits {
    pub color: f32,
    pub layers: f32,
}

impl Default for DockSplits {
    fn default() -> Self {
        Self { color: DEFAULT_COLOR_FRAC, layers: DEFAULT_LAYERS_FRAC }
    }
}

impl DockSplits {
    /// Returns a finite, clamped copy so no split collapses to zero or overflows.
    pub fn sanitized(self) -> Self {
        let color = if self.color.is_finite() { self.color.clamp(MIN_SPLIT_FRAC, MAX_SPLIT_FRAC) } else { DEFAULT_COLOR_FRAC };
        let max_layers = (1.0 - color - MIN_SPLIT_FRAC).max(MIN_SPLIT_FRAC);
        let layers = if self.layers.is_finite() { self.layers.clamp(MIN_SPLIT_FRAC, max_layers) } else { DEFAULT_LAYERS_FRAC.min(max_layers) };
        Self { color, layers }
    }

    /// True when both ratios match the compiled defaults.
    pub fn is_default(self) -> bool {
        (self.color - DEFAULT_COLOR_FRAC).abs() < SPLIT_EPS && (self.layers - DEFAULT_LAYERS_FRAC).abs() < SPLIT_EPS
    }

    /// Computes `[color_h, layers_h, brushes_h]` summing to `total_h` while respecting `mins`.
    /// When `total_h` is smaller than the sum of `mins`, minimums are scaled proportionally so
    /// no pane ever overflows `total_h` or collapses to zero.
    pub fn resolve_heights(self, total_h: f32, mins: [f32; 3]) -> [f32; 3] {
        if !total_h.is_finite() || total_h <= 0.0 {
            return [0.0, 0.0, 0.0];
        }
        let s = self.sanitized();
        let raw_mins = mins.map(|m| if m.is_finite() && m > 0.0 { m } else { 0.0 });
        let min_sum = raw_mins[0] + raw_mins[1] + raw_mins[2];
        let [m0, m1, m2] = if min_sum > total_h && min_sum > 0.0 {
            let scale = total_h / min_sum;
            [raw_mins[0] * scale, raw_mins[1] * scale, raw_mins[2] * scale]
        } else {
            raw_mins
        };
        let h0 = (total_h * s.color).clamp(m0, (total_h - m1 - m2).max(m0));
        let h1 = (total_h * s.layers).clamp(m1, (total_h - h0 - m2).max(m1));
        let h2 = (total_h - h0 - h1).max(0.0);
        [h0, h1, h2]
    }
}

/// Active filter selection in the Brush Presets dock pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PresetFilter {
    #[default]
    All,
    Favorites,
    Group(String),
    Tag(String),
}

impl PresetFilter {
    /// Human-readable label shown inside the filter dropdown.
    pub fn label(&self) -> String {
        match self {
            Self::All => "All".to_owned(),
            Self::Favorites => "Favorites".to_owned(),
            Self::Group(group) => group.clone(),
            Self::Tag(tag) => format!("#{tag}"),
        }
    }
}

/// User-adjusted brush fields stored per preset relative to its stock defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PresetOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardness: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_amount: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_pulled_string: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_catch_up: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_catch_up_on_end: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smoothing_adjust_for_zoom: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roundness: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub angle: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spacing: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<BlendMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behind: Option<bool>,
}

fn diff_f32(stock: f32, current: f32, lo: f32, hi: f32, eps: f32) -> Option<f32> {
    if !current.is_finite() {
        return None;
    }
    let c = current.clamp(lo, hi);
    let s = if stock.is_finite() { stock.clamp(lo, hi) } else { c };
    ((c - s).abs() > eps).then_some(c)
}

fn sanitize_opt_f32(value: Option<f32>, lo: f32, hi: f32) -> Option<f32> {
    value.filter(|v| v.is_finite()).map(|v| v.clamp(lo, hi))
}

impl PresetOverride {
    /// Computes only the tracked fields where `current` diverges from `stock`.
    pub fn diff(stock: &BrushSettings, current: &BrushSettings) -> Self {
        Self {
            size: diff_f32(stock.size, current.size, 0.5, MAX_BRUSH_SIZE, SIZE_EPS),
            opacity: diff_f32(stock.opacity, current.opacity, 0.0, 1.0, UNIT_EPS),
            flow: diff_f32(stock.flow, current.flow, 0.0, 1.0, UNIT_EPS),
            hardness: diff_f32(stock.hardness, current.hardness, 0.0, 1.0, UNIT_EPS),
            smoothing_enabled: (current.smoothing.enabled != stock.smoothing.enabled).then_some(current.smoothing.enabled),
            smoothing_amount: diff_f32(stock.smoothing.amount, current.smoothing.amount, 0.0, 1.0, UNIT_EPS),
            smoothing_pulled_string: (current.smoothing.pulled_string != stock.smoothing.pulled_string).then_some(current.smoothing.pulled_string),
            smoothing_catch_up: (current.smoothing.catch_up != stock.smoothing.catch_up).then_some(current.smoothing.catch_up),
            smoothing_catch_up_on_end: (current.smoothing.catch_up_on_end != stock.smoothing.catch_up_on_end).then_some(current.smoothing.catch_up_on_end),
            smoothing_adjust_for_zoom: (current.smoothing.adjust_for_zoom != stock.smoothing.adjust_for_zoom).then_some(current.smoothing.adjust_for_zoom),
            roundness: diff_f32(stock.roundness, current.roundness, 0.01, 1.0, UNIT_EPS),
            angle: diff_f32(stock.angle, current.angle, -180.0, 180.0, ANGLE_EPS),
            spacing: diff_f32(stock.spacing, current.spacing, 0.01, 10.0, UNIT_EPS),
            mode: (current.mode != stock.mode && current.mode != BlendMode::PassThrough).then_some(current.mode),
            behind: (current.behind != stock.behind).then_some(current.behind),
        }
    }

    /// Drops non-finite values and clamps every numeric field into its valid engine range.
    pub fn sanitized(self) -> Self {
        Self {
            size: sanitize_opt_f32(self.size, 0.5, MAX_BRUSH_SIZE),
            opacity: sanitize_opt_f32(self.opacity, 0.0, 1.0),
            flow: sanitize_opt_f32(self.flow, 0.0, 1.0),
            hardness: sanitize_opt_f32(self.hardness, 0.0, 1.0),
            smoothing_enabled: self.smoothing_enabled,
            smoothing_amount: sanitize_opt_f32(self.smoothing_amount, 0.0, 1.0),
            smoothing_pulled_string: self.smoothing_pulled_string,
            smoothing_catch_up: self.smoothing_catch_up,
            smoothing_catch_up_on_end: self.smoothing_catch_up_on_end,
            smoothing_adjust_for_zoom: self.smoothing_adjust_for_zoom,
            roundness: sanitize_opt_f32(self.roundness, 0.01, 1.0),
            angle: sanitize_opt_f32(self.angle, -180.0, 180.0),
            spacing: sanitize_opt_f32(self.spacing, 0.01, 10.0),
            mode: self.mode.filter(|m| *m != BlendMode::PassThrough),
            behind: self.behind,
        }
    }

    /// Filters out any stored override fields that already match `stock` defaults.
    pub fn relative_to(&self, stock: &BrushSettings) -> Self {
        Self {
            size: self.size.and_then(|v| diff_f32(stock.size, v, 0.5, MAX_BRUSH_SIZE, SIZE_EPS)),
            opacity: self.opacity.and_then(|v| diff_f32(stock.opacity, v, 0.0, 1.0, UNIT_EPS)),
            flow: self.flow.and_then(|v| diff_f32(stock.flow, v, 0.0, 1.0, UNIT_EPS)),
            hardness: self.hardness.and_then(|v| diff_f32(stock.hardness, v, 0.0, 1.0, UNIT_EPS)),
            smoothing_enabled: self.smoothing_enabled.filter(|&v| v != stock.smoothing.enabled),
            smoothing_amount: self.smoothing_amount.and_then(|v| diff_f32(stock.smoothing.amount, v, 0.0, 1.0, UNIT_EPS)),
            smoothing_pulled_string: self.smoothing_pulled_string.filter(|&v| v != stock.smoothing.pulled_string),
            smoothing_catch_up: self.smoothing_catch_up.filter(|&v| v != stock.smoothing.catch_up),
            smoothing_catch_up_on_end: self.smoothing_catch_up_on_end.filter(|&v| v != stock.smoothing.catch_up_on_end),
            smoothing_adjust_for_zoom: self.smoothing_adjust_for_zoom.filter(|&v| v != stock.smoothing.adjust_for_zoom),
            roundness: self.roundness.and_then(|v| diff_f32(stock.roundness, v, 0.01, 1.0, UNIT_EPS)),
            angle: self.angle.and_then(|v| diff_f32(stock.angle, v, -180.0, 180.0, ANGLE_EPS)),
            spacing: self.spacing.and_then(|v| diff_f32(stock.spacing, v, 0.01, 10.0, UNIT_EPS)),
            mode: self.mode.filter(|&v| v != stock.mode && v != BlendMode::PassThrough),
            behind: self.behind.filter(|&v| v != stock.behind),
        }
    }

    /// True when no field differs from stock defaults.
    pub fn is_empty(&self) -> bool {
        self.size.is_none()
            && self.opacity.is_none()
            && self.flow.is_none()
            && self.hardness.is_none()
            && self.smoothing_enabled.is_none()
            && self.smoothing_amount.is_none()
            && self.smoothing_pulled_string.is_none()
            && self.smoothing_catch_up.is_none()
            && self.smoothing_catch_up_on_end.is_none()
            && self.smoothing_adjust_for_zoom.is_none()
            && self.roundness.is_none()
            && self.angle.is_none()
            && self.spacing.is_none()
            && self.mode.is_none()
            && self.behind.is_none()
    }

    /// Builds a scalar-only `tools.setBrush` `"brush"` patch without cloning tip bitmaps.
    pub fn to_brush_patch(&self, smoothing_locked: bool) -> Value {
        let mut obj = Map::new();
        if let Some(v) = self.size.filter(|v| v.is_finite()) {
            obj.insert("size".into(), json!(v.clamp(0.5, MAX_BRUSH_SIZE)));
        }
        if let Some(v) = self.opacity.filter(|v| v.is_finite()) {
            obj.insert("opacity".into(), json!(v.clamp(0.0, 1.0)));
        }
        if let Some(v) = self.flow.filter(|v| v.is_finite()) {
            obj.insert("flow".into(), json!(v.clamp(0.0, 1.0)));
        }
        if let Some(v) = self.hardness.filter(|v| v.is_finite()) {
            obj.insert("hardness".into(), json!(v.clamp(0.0, 1.0)));
        }
        if !smoothing_locked
            && (self.smoothing_enabled.is_some()
                || self.smoothing_amount.is_some()
                || self.smoothing_pulled_string.is_some()
                || self.smoothing_catch_up.is_some()
                || self.smoothing_catch_up_on_end.is_some()
                || self.smoothing_adjust_for_zoom.is_some())
        {
            let mut sm = Map::new();
            if let Some(enabled) = self.smoothing_enabled {
                sm.insert("enabled".into(), Value::Bool(enabled));
            }
            if let Some(amount) = self.smoothing_amount.filter(|v| v.is_finite()) {
                sm.insert("amount".into(), json!(amount.clamp(0.0, 1.0)));
            }
            if let Some(pulled_string) = self.smoothing_pulled_string {
                sm.insert("pulledString".into(), Value::Bool(pulled_string));
            }
            if let Some(catch_up) = self.smoothing_catch_up {
                sm.insert("catchUp".into(), Value::Bool(catch_up));
            }
            if let Some(catch_up_on_end) = self.smoothing_catch_up_on_end {
                sm.insert("catchUpOnEnd".into(), Value::Bool(catch_up_on_end));
            }
            if let Some(adjust_for_zoom) = self.smoothing_adjust_for_zoom {
                sm.insert("adjustForZoom".into(), Value::Bool(adjust_for_zoom));
            }
            if !sm.is_empty() {
                obj.insert("smoothing".into(), Value::Object(sm));
            }
        }
        if let Some(v) = self.roundness.filter(|v| v.is_finite()) {
            obj.insert("roundness".into(), json!(v.clamp(0.01, 1.0)));
        }
        if let Some(v) = self.angle.filter(|v| v.is_finite()) {
            obj.insert("angle".into(), json!(v.clamp(-180.0, 180.0)));
        }
        if let Some(v) = self.spacing.filter(|v| v.is_finite()) {
            obj.insert("spacing".into(), json!(v.clamp(0.01, 10.0)));
        }
        if let Some(mode) = self.mode.filter(|m| *m != BlendMode::PassThrough)
            && let Ok(val) = serde_json::to_value(mode)
        {
            obj.insert("mode".into(), val);
        }
        if let Some(behind) = self.behind {
            obj.insert("behind".into(), Value::Bool(behind));
        }
        Value::Object(obj)
    }

    /// Builds a scalar-only `tools.setBrush` `"brush"` patch restoring all 11 tracked fields
    /// directly from `stock` (including `smoothing`, which `BrushPreset::picked_over` otherwise
    /// preserves from the previous brush).
    pub fn stock_reset_patch(stock: &BrushSettings) -> Value {
        let mut obj = Map::new();
        if stock.size.is_finite() {
            obj.insert("size".into(), json!(stock.size.clamp(0.5, MAX_BRUSH_SIZE)));
        }
        if stock.opacity.is_finite() {
            obj.insert("opacity".into(), json!(stock.opacity.clamp(0.0, 1.0)));
        }
        if stock.flow.is_finite() {
            obj.insert("flow".into(), json!(stock.flow.clamp(0.0, 1.0)));
        }
        if stock.hardness.is_finite() {
            obj.insert("hardness".into(), json!(stock.hardness.clamp(0.0, 1.0)));
        }
        let mut sm = Map::new();
        sm.insert("enabled".into(), Value::Bool(stock.smoothing.enabled));
        if stock.smoothing.amount.is_finite() {
            sm.insert("amount".into(), json!(stock.smoothing.amount.clamp(0.0, 1.0)));
        }
        sm.insert("pulledString".into(), Value::Bool(stock.smoothing.pulled_string));
        sm.insert("catchUp".into(), Value::Bool(stock.smoothing.catch_up));
        sm.insert("catchUpOnEnd".into(), Value::Bool(stock.smoothing.catch_up_on_end));
        sm.insert("adjustForZoom".into(), Value::Bool(stock.smoothing.adjust_for_zoom));
        obj.insert("smoothing".into(), Value::Object(sm));
        if stock.roundness.is_finite() {
            obj.insert("roundness".into(), json!(stock.roundness.clamp(0.01, 1.0)));
        }
        if stock.angle.is_finite() {
            obj.insert("angle".into(), json!(stock.angle.clamp(-180.0, 180.0)));
        }
        if stock.spacing.is_finite() {
            obj.insert("spacing".into(), json!(stock.spacing.clamp(0.01, 10.0)));
        }
        if stock.mode != BlendMode::PassThrough
            && let Ok(val) = serde_json::to_value(stock.mode)
        {
            obj.insert("mode".into(), val);
        }
        obj.insert("behind".into(), Value::Bool(stock.behind));
        Value::Object(obj)
    }

    /// Builds a scalar-only `tools.setBrush` `"brush"` patch for selecting `stock` with `self`
    /// applied on top, ensuring stock `smoothing` is restored when `!smoothing_locked` so a prior
    /// preset's smoothing does not leak across switches.
    pub fn to_brush_patch_over_stock(&self, stock: &BrushSettings, smoothing_locked: bool) -> Value {
        let mut val = self.to_brush_patch(smoothing_locked);
        if !smoothing_locked && let Some(obj) = val.as_object_mut() {
            let mut sm = Map::new();
            sm.insert("enabled".into(), Value::Bool(self.smoothing_enabled.unwrap_or(stock.smoothing.enabled)));
            let amt = self.smoothing_amount.unwrap_or(stock.smoothing.amount);
            if amt.is_finite() {
                sm.insert("amount".into(), json!(amt.clamp(0.0, 1.0)));
            }
            sm.insert("pulledString".into(), Value::Bool(self.smoothing_pulled_string.unwrap_or(stock.smoothing.pulled_string)));
            sm.insert("catchUp".into(), Value::Bool(self.smoothing_catch_up.unwrap_or(stock.smoothing.catch_up)));
            sm.insert("catchUpOnEnd".into(), Value::Bool(self.smoothing_catch_up_on_end.unwrap_or(stock.smoothing.catch_up_on_end)));
            sm.insert("adjustForZoom".into(), Value::Bool(self.smoothing_adjust_for_zoom.unwrap_or(stock.smoothing.adjust_for_zoom)));
            obj.insert("smoothing".into(), Value::Object(sm));
        }
        val
    }

    fn hash_into(&self, h: &mut impl Hasher) {
        let hf = |v: Option<f32>, h: &mut _| {
            v.is_some().hash(h);
            if let Some(x) = v {
                x.to_bits().hash(h);
            }
        };
        hf(self.size, h);
        hf(self.opacity, h);
        hf(self.flow, h);
        hf(self.hardness, h);
        self.smoothing_enabled.hash(h);
        hf(self.smoothing_amount, h);
        self.smoothing_pulled_string.hash(h);
        self.smoothing_catch_up.hash(h);
        self.smoothing_catch_up_on_end.hash(h);
        self.smoothing_adjust_for_zoom.hash(h);
        hf(self.roundness, h);
        hf(self.angle, h);
        hf(self.spacing, h);
        self.mode.hash(h);
        self.behind.hash(h);
    }

    /// Formats a concise human-readable summary of concrete non-default overridden fields
    /// (e.g. `"Color Burn · 50% · 43 px"`) for preset hover tooltips.
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(mode) = self.mode.filter(|m| *m != BlendMode::PassThrough) {
            parts.push(mode.label().to_owned());
        }
        if let Some(behind) = self.behind {
            parts.push(if behind { "Behind".to_owned() } else { "Normal stack".to_owned() });
        }
        if let Some(opacity) = self.opacity.filter(|v| v.is_finite()) {
            parts.push(format!("{}%", (opacity.clamp(0.0, 1.0) * 100.0).round() as i32));
        }
        if let Some(flow) = self.flow.filter(|v| v.is_finite()) {
            parts.push(format!("Flow {}%", (flow.clamp(0.0, 1.0) * 100.0).round() as i32));
        }
        if let Some(size) = self.size.filter(|v| v.is_finite()) {
            parts.push(format!("{:.0} px", size.clamp(0.5, MAX_BRUSH_SIZE)));
        }
        if let Some(hardness) = self.hardness.filter(|v| v.is_finite()) {
            parts.push(format!("Hard {}%", (hardness.clamp(0.0, 1.0) * 100.0).round() as i32));
        }
        match (self.smoothing_enabled, self.smoothing_amount.filter(|v| v.is_finite())) {
            (Some(false), _) => parts.push("Smooth Off".to_owned()),
            (_, Some(sm)) => parts.push(format!("Smooth {}%", (sm.clamp(0.0, 1.0) * 100.0).round() as i32)),
            (Some(true), None) => parts.push("Smooth On".to_owned()),
            (None, None) => {}
        }
        if let Some(pulled_string) = self.smoothing_pulled_string {
            parts.push(if pulled_string { "Pulled String".to_owned() } else { "Standard Smooth".to_owned() });
        }
        if let Some(catch_up) = self.smoothing_catch_up {
            parts.push(if catch_up { "Catch-Up On".to_owned() } else { "Catch-Up Off".to_owned() });
        }
        if let Some(catch_up_on_end) = self.smoothing_catch_up_on_end {
            parts.push(if catch_up_on_end { "End Catch-Up On".to_owned() } else { "End Catch-Up Off".to_owned() });
        }
        if let Some(adjust_for_zoom) = self.smoothing_adjust_for_zoom {
            parts.push(if adjust_for_zoom { "Zoom Smooth On".to_owned() } else { "Zoom Smooth Off".to_owned() });
        }
        if let Some(roundness) = self.roundness.filter(|v| v.is_finite()) {
            parts.push(format!("Round {}%", (roundness.clamp(0.01, 1.0) * 100.0).round() as i32));
        }
        if let Some(angle) = self.angle.filter(|v| v.is_finite()) {
            parts.push(format!("Angle {:.0}°", angle.clamp(-180.0, 180.0)));
        }
        if let Some(spacing) = self.spacing.filter(|v| v.is_finite()) {
            parts.push(format!("Spacing {}%", (spacing.clamp(0.01, 10.0) * 100.0).round() as i32));
        }
        parts.join(" · ")
    }
}

/// Persistent and transient state for Komaphone's shared stacked right dock and preset browser.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct KomaphoneDockState {
    pub splits: DockSplits,
    pub favorites: Vec<String>,
    pub custom_tags: Vec<String>,
    pub preset_tags: BTreeMap<String, Vec<String>>,
    pub overrides: BTreeMap<String, PresetOverride>,
    #[serde(skip)]
    pub filter: PresetFilter,
    #[serde(skip)]
    pub search: String,
    #[serde(skip)]
    pub new_tag_input: String,
    #[serde(skip)]
    pub new_tag_error: Option<String>,
    #[serde(skip)]
    pub(crate) color_mode_initialized: bool,
    #[serde(skip)]
    pub(crate) color_pick_dirty: bool,
    #[serde(skip)]
    pub(crate) tracked_preset: Option<String>,
    #[serde(skip)]
    pub(crate) tracked_brush_rev: u64,
    #[serde(skip)]
    pub(crate) last_saved_sig: Option<u64>,
}

/// Normalizes and validates a user-entered custom tag name.
pub fn normalize_tag(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a tag name.");
    }
    if trimmed.chars().count() > MAX_TAG_CHARS {
        return Err("Tag must be 32 characters or fewer.");
    }
    if RESERVED_FILTER_NAMES.iter().chain(photocraft_paint::presets::GROUPS.iter()).any(|r| r.eq_ignore_ascii_case(trimmed)) {
        return Err("That name is reserved for a built-in category.");
    }
    Ok(trimmed.to_owned())
}

impl KomaphoneDockState {
    /// Returns true if `name` is in the user's favorites (case-insensitive).
    pub fn is_favorite(&self, name: &str) -> bool {
        self.favorites.iter().any(|f| f.eq_ignore_ascii_case(name))
    }

    /// Toggles `name` in favorites, preserving deterministic uniqueness and `MAX_FAVORITES`.
    pub fn toggle_favorite(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(pos) = self.favorites.iter().position(|f| f.eq_ignore_ascii_case(trimmed)) {
            self.favorites.remove(pos);
            return false;
        }
        if self.favorites.len() >= MAX_FAVORITES {
            return false;
        }
        self.favorites.push(trimmed.to_owned());
        self.favorites.sort_by_key(|s| s.to_ascii_lowercase());
        true
    }

    /// Returns all known custom tags sorted deterministically (case-insensitive).
    pub fn sorted_tags(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for tag in self.custom_tags.iter().chain(self.preset_tags.values().flatten()) {
            let key = tag.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(tag.clone());
            }
        }
        out.sort_by_key(|s| s.to_ascii_lowercase());
        out
    }

    /// Returns tags assigned to `preset` (empty slice if none).
    pub fn tags_for(&self, preset: &str) -> &[String] {
        self.preset_tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(preset)).map_or(&[], |(_, v)| v.as_slice())
    }

    /// Returns true if `preset` carries `tag` (case-insensitive).
    pub fn has_tag(&self, preset: &str, tag: &str) -> bool {
        self.tags_for(preset).iter().any(|t| t.eq_ignore_ascii_case(tag))
    }

    /// Adds a custom tag to the known tag list (and returns its canonical name).
    pub fn add_custom_tag(&mut self, raw: &str) -> Result<String, &'static str> {
        let clean = normalize_tag(raw)?;
        if let Some(existing) = self.sorted_tags().into_iter().find(|t| t.eq_ignore_ascii_case(&clean)) {
            return Ok(existing);
        }
        if self.sorted_tags().len() >= MAX_CUSTOM_TAGS {
            return Err("Tag limit reached (64).");
        }
        self.custom_tags.push(clean.clone());
        self.custom_tags.sort_by_key(|s| s.to_ascii_lowercase());
        Ok(clean)
    }

    /// Toggles `tag` on `preset`. Returns true if now assigned.
    pub fn toggle_tag(&mut self, preset: &str, tag: &str) -> bool {
        let preset_trimmed = preset.trim();
        let tag_trimmed = tag.trim();
        if preset_trimmed.is_empty() || tag_trimmed.is_empty() {
            return false;
        }
        let existing_key = self.preset_tags.keys().find(|k| k.eq_ignore_ascii_case(preset_trimmed)).cloned();
        let key = existing_key.unwrap_or_else(|| preset_trimmed.to_owned());
        let entry = self.preset_tags.entry(key.clone()).or_default();
        if let Some(pos) = entry.iter().position(|t| t.eq_ignore_ascii_case(tag_trimmed)) {
            entry.remove(pos);
            if entry.is_empty() {
                self.preset_tags.remove(&key);
            }
            return false;
        }
        if entry.len() >= MAX_TAGS_PER_PRESET {
            if entry.is_empty() {
                self.preset_tags.remove(&key);
            }
            return false;
        }
        entry.push(tag_trimmed.to_owned());
        entry.sort_by_key(|s| s.to_ascii_lowercase());
        if !self.custom_tags.iter().any(|t| t.eq_ignore_ascii_case(tag_trimmed)) && self.custom_tags.len() < MAX_CUSTOM_TAGS {
            self.custom_tags.push(tag_trimmed.to_owned());
            self.custom_tags.sort_by_key(|s| s.to_ascii_lowercase());
        }
        true
    }

    /// Deletes a custom tag everywhere and resets the active filter if it targeted `tag`.
    pub fn delete_custom_tag(&mut self, tag: &str) {
        self.custom_tags.retain(|t| !t.eq_ignore_ascii_case(tag));
        self.preset_tags.retain(|_, list| {
            list.retain(|t| !t.eq_ignore_ascii_case(tag));
            !list.is_empty()
        });
        if matches!(&self.filter, PresetFilter::Tag(active) if active.eq_ignore_ascii_case(tag)) {
            self.filter = PresetFilter::All;
        }
    }

    /// Looks up a saved override for `preset` (case-insensitive).
    pub fn override_for(&self, preset: &str) -> Option<&PresetOverride> {
        self.overrides.iter().find(|(k, _)| k.eq_ignore_ascii_case(preset)).map(|(_, v)| v)
    }

    /// Returns true if `preset` currently has a non-empty saved override.
    pub fn has_override(&self, preset: &str) -> bool {
        self.override_for(preset).is_some_and(|o| !o.is_empty())
    }

    /// Returns the non-empty override for `preset` after stripping any field that already matches
    /// `preset`'s stock defaults.
    pub fn active_override(&self, preset: &BrushPreset) -> Option<PresetOverride> {
        self.override_for(&preset.name).map(|o| o.relative_to(&preset.brush)).filter(|o| !o.is_empty())
    }

    /// Returns true if `preset` currently has at least one active override differing from stock.
    pub fn is_modified(&self, preset: &BrushPreset) -> bool {
        self.active_override(preset).is_some()
    }

    /// Counts visible presets in `presets` that currently carry active overrides.
    pub fn modified_count(&self, presets: &[BrushPreset], hide_blenders: bool) -> usize {
        presets.iter().filter(|p| (!hide_blenders || !is_blender_preset(p)) && self.is_modified(p)).count()
    }

    /// Effective display size for a preset (saved override if present, else stock size).
    pub fn effective_size(&self, preset: &BrushPreset) -> f32 {
        self.active_override(preset).and_then(|o| o.size).unwrap_or(preset.brush.size)
    }

    /// Stores or removes an override for `preset`, keeping map size bounded at `MAX_PRESET_OVERRIDES`.
    pub fn set_override(&mut self, preset: &str, ov: PresetOverride, live_presets: &[BrushPreset]) {
        let existing_key = self.overrides.keys().find(|k| k.eq_ignore_ascii_case(preset)).cloned();
        let clean = ov.sanitized();
        if clean.is_empty() {
            if let Some(k) = existing_key {
                self.overrides.remove(&k);
            }
            return;
        }
        let key = existing_key.unwrap_or_else(|| preset.to_owned());
        if let Some(slot) = self.overrides.get_mut(&key) {
            *slot = clean;
            return;
        }
        if self.overrides.len() >= MAX_PRESET_OVERRIDES {
            // Prefer evicting an orphaned override whose preset no longer exists.
            let stale = self.overrides.keys().find(|k| !live_presets.iter().any(|p| p.name.eq_ignore_ascii_case(k))).cloned();
            let victim = stale.or_else(|| self.overrides.keys().next_back().cloned());
            if let Some(v) = victim {
                self.overrides.remove(&v);
            }
        }
        self.overrides.insert(key, clean);
    }

    /// Removes any saved override for `preset`. Returns true if one existed.
    pub fn remove_override(&mut self, preset: &str) -> bool {
        if let Some(k) = self.overrides.keys().find(|k| k.eq_ignore_ascii_case(preset)).cloned() {
            self.overrides.remove(&k);
            true
        } else {
            false
        }
    }

    /// Filters `presets` indices according to `hide_blenders`, `self.filter`, and `self.search`.
    pub fn filtered_indices(&self, presets: &[BrushPreset], hide_blenders: bool) -> Vec<usize> {
        let needle = self.search.trim().to_ascii_lowercase();
        let mut out = Vec::new();
        for (idx, preset) in presets.iter().enumerate() {
            if hide_blenders && is_blender_preset(preset) {
                continue;
            }
            let matches_filter = match &self.filter {
                PresetFilter::All => true,
                PresetFilter::Favorites => self.is_favorite(&preset.name),
                PresetFilter::Group(g) => preset.group.eq_ignore_ascii_case(g),
                PresetFilter::Tag(t) => self.has_tag(&preset.name, t),
            };
            if !matches_filter {
                continue;
            }
            if !needle.is_empty() {
                let in_name = preset.name.to_ascii_lowercase().contains(&needle);
                let in_group = preset.group.to_ascii_lowercase().contains(&needle);
                let in_tags = self.tags_for(&preset.name).iter().any(|t| t.to_ascii_lowercase().contains(&needle));
                if !(in_name || in_group || in_tags) {
                    continue;
                }
            }
            out.push(idx);
        }
        out
    }

    /// Computes a fast fingerprint of persisted dock/view state to skip idle JSON rebuilds.
    pub(crate) fn persistence_sig(
        &self,
        sidebar_collapsed: bool,
        show_peer_labels: bool,
        fill_opts: (u8, u8, bool, bool),
        recent: &[[f32; 3]],
        world_folders: &crate::komaphone_world::WorldFoldersStore,
    ) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sidebar_collapsed.hash(&mut h);
        show_peer_labels.hash(&mut h);
        fill_opts.hash(&mut h);
        self.splits.color.to_bits().hash(&mut h);
        self.splits.layers.to_bits().hash(&mut h);
        recent.len().hash(&mut h);
        for rgb in recent {
            rgb[0].to_bits().hash(&mut h);
            rgb[1].to_bits().hash(&mut h);
            rgb[2].to_bits().hash(&mut h);
        }
        self.favorites.hash(&mut h);
        self.custom_tags.hash(&mut h);
        self.preset_tags.hash(&mut h);
        self.overrides.len().hash(&mut h);
        for (k, v) in &self.overrides {
            k.hash(&mut h);
            v.hash_into(&mut h);
        }
        world_folders.hash_into(&mut h);
        h.finish()
    }
}

/// Builds the ordered filter dropdown choices (`All`, `Favorites`, groups, then custom tags).
pub fn filter_options(presets: &[BrushPreset], dock: &KomaphoneDockState, hide_blenders: bool) -> Vec<(PresetFilter, String)> {
    let mut out = vec![(PresetFilter::All, "All".to_owned()), (PresetFilter::Favorites, "Favorites".to_owned())];
    let mut seen_groups: BTreeSet<String> = BTreeSet::new();
    for &group in &photocraft_paint::presets::GROUPS {
        if hide_blenders && group.eq_ignore_ascii_case("Blenders") {
            continue;
        }
        seen_groups.insert(group.to_ascii_lowercase());
        out.push((PresetFilter::Group(group.to_owned()), group.to_owned()));
    }
    let mut extra_groups: Vec<String> = Vec::new();
    for preset in presets {
        if hide_blenders && is_blender_preset(preset) {
            continue;
        }
        let g = preset.group.trim();
        if !g.is_empty() && seen_groups.insert(g.to_ascii_lowercase()) {
            extra_groups.push(g.to_owned());
        }
    }
    extra_groups.sort_by_key(|s| s.to_ascii_lowercase());
    for g in extra_groups {
        out.push((PresetFilter::Group(g.clone()), g));
    }
    for tag in dock.sorted_tags() {
        out.push((PresetFilter::Tag(tag.clone()), format!("#{tag}")));
    }
    out
}

/// Synchronizes the tracked brush revision/preset after a tool swap or restore without
/// recording the incoming tool's brush as an edit to the preset.
pub(crate) fn acknowledge_brush_state(app: &mut PhotocraftApp) {
    app.ui.komaphone.dock.tracked_preset = app.session.tools.current_preset.clone();
    app.ui.komaphone.dock.tracked_brush_rev = app.session.tools.brush_rev;
}

/// Captures any uncommitted edit to the outgoing active preset before `sync_tool_brush` swaps tools.
pub(crate) fn capture_before_tool_swap(app: &mut PhotocraftApp) {
    if hides_blender_ui(app) {
        if app.ui.brush_tool == Tool::Eraser {
            acknowledge_brush_state(app);
            return;
        }
        capture_active_override_if_changed(app);
    }
}

fn is_eraser_editing_session_brush(app: &PhotocraftApp) -> bool {
    app.ui.brush_tool == Tool::Eraser || app.ui.tool == Tool::Eraser || (app.ui.world.open && app.ui.world.tool == crate::komaphone_world::WorldTool::Eraser)
}

/// Records edits to the active preset whenever `session.tools.brush_rev` advances while the
/// same preset remains selected inside Komaphone (Solo, Party, or Shared Canvas).
pub fn sync_from_session(app: &mut PhotocraftApp) {
    if !hides_blender_ui(app) || is_eraser_editing_session_brush(app) {
        acknowledge_brush_state(app);
        return;
    }
    capture_active_override_if_changed(app);
}

fn capture_active_override_if_changed(app: &mut PhotocraftApp) {
    if app.ui.brush_tool == Tool::Eraser {
        acknowledge_brush_state(app);
        return;
    }
    let cur_rev = app.session.tools.brush_rev;
    let cur_preset = app.session.tools.current_preset.clone();
    if app.ui.komaphone.dock.tracked_brush_rev == cur_rev && app.ui.komaphone.dock.tracked_preset == cur_preset {
        return;
    }
    let same_preset = match (&app.ui.komaphone.dock.tracked_preset, &cur_preset) {
        (Some(prev), Some(now)) => prev.eq_ignore_ascii_case(now),
        _ => false,
    };
    if same_preset
        && let Some(name) = cur_preset.as_deref()
        && let Some(stock) = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name) && !is_blender_preset(p))
    {
        let diff = PresetOverride::diff(&stock.brush, &app.session.tools.brush);
        let canonical = stock.name.clone();
        app.ui.komaphone.dock.set_override(&canonical, diff, &app.session.tools.presets);
    }
    app.ui.komaphone.dock.tracked_preset = cur_preset;
    app.ui.komaphone.dock.tracked_brush_rev = cur_rev;
}

/// Switches to `name` while capturing any outgoing preset's edits and re-applying `name`'s
/// saved override (if any) in one atomic `tools.setBrush` call.
///
/// When `ensure_paint_tool` is true (e.g. clicking a tile in the Brush Presets dock), moves
/// non-painting tools (`Move`, `Hand`, `Fill`, `Eyedropper`, `Select`, etc.) to `Brush` first.
pub fn select_preset(app: &mut PhotocraftApp, name: &str, ensure_paint_tool: bool) -> bool {
    if !hides_blender_ui(app) {
        return app.run("tools.setBrush", json!({ "preset": name })).is_ok();
    }
    let Some(stock) = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name)).cloned() else {
        app.ui.status = format!("No brush preset named `{name}`.");
        app.ui.status_error = true;
        return false;
    };
    if is_blender_preset(&stock) {
        return false;
    }
    if is_eraser_editing_session_brush(app) {
        acknowledge_brush_state(app);
    } else {
        capture_active_override_if_changed(app);
    }

    if ensure_paint_tool {
        if app.ui.world.open {
            if !matches!(
                app.ui.world.tool,
                crate::komaphone_world::WorldTool::Brush | crate::komaphone_world::WorldTool::Pencil | crate::komaphone_world::WorldTool::Eraser
            ) {
                crate::komaphone_world::select_world_tool_kind(app, crate::komaphone_world::WorldTool::Brush);
            }
        } else if !matches!(app.ui.tool, Tool::Brush | Tool::Pencil | Tool::Eraser | Tool::Line) {
            crate::tool_memory::select(app, Tool::Brush);
            crate::paint_mouse::sync_tool_brush(app);
        }
    }

    let mut params = json!({ "preset": stock.name });
    let smoothing_locked = app.session.tools.brush.locks.smoothing;
    let ov = app.ui.komaphone.dock.active_override(&stock).unwrap_or_default();
    let patch = ov.to_brush_patch_over_stock(&stock.brush, smoothing_locked);
    if patch.as_object().is_some_and(|m| !m.is_empty()) {
        params["brush"] = patch;
    }
    match app.run("tools.setBrush", params) {
        Ok(_) => {
            acknowledge_brush_state(app);
            if app.ui.world.open {
                crate::komaphone_world::on_world_preset_picked(app);
            }
            true
        }
        Err(err) => {
            app.ui.status = err;
            app.ui.status_error = true;
            false
        }
    }
}

fn reset_saved_brush_for_preset(app: &mut PhotocraftApp, stock: &BrushPreset) {
    let matching_tools: Vec<Tool> = app
        .ui
        .tool_presets
        .iter()
        .filter(|(tool, preset)| *tool != Tool::Eraser && preset.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(&stock.name)))
        .map(|(tool, _)| *tool)
        .collect();
    if matching_tools.is_empty() {
        return;
    }
    let mut stock_brush = stock.brush.clone();
    let _ = app.session.load_brush_tips(&mut stock_brush);
    for (tool, saved) in &mut app.ui.tool_brushes {
        if matching_tools.contains(tool) {
            let mut restored = stock_brush.clone();
            restored.color = saved.color;
            restored.background = saved.background;
            restored.locks = saved.locks.clone();
            *saved = restored;
        }
    }
}

/// Clears any saved override for `name`, refreshes any non-Eraser tool's saved brush bound to
/// `name`, and immediately restores all 11 stock defaults if `name` is active (leaving live
/// Eraser settings untouched when Eraser currently owns the session brush).
pub fn reset_preset(app: &mut PhotocraftApp, name: &str) -> bool {
    let removed = app.ui.komaphone.dock.remove_override(name);
    let Some(stock) = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name) && !is_blender_preset(p)).cloned() else {
        return removed;
    };
    reset_saved_brush_for_preset(app, &stock);
    if is_eraser_editing_session_brush(app) {
        return removed;
    }
    let is_active = app.session.tools.current_preset.as_deref().is_some_and(|cur| cur.eq_ignore_ascii_case(&stock.name));
    if !is_active {
        return removed;
    }
    let reset_patch = PresetOverride::stock_reset_patch(&stock.brush);
    match app.run("tools.setBrush", json!({ "preset": stock.name, "brush": reset_patch })) {
        Ok(_) => {
            acknowledge_brush_state(app);
            if app.ui.world.open {
                crate::komaphone_world::refresh_locked_width_from_brush(app);
                app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(MAX_BRUSH_SIZE));
            }
            true
        }
        Err(err) => {
            app.ui.status = err;
            app.ui.status_error = true;
            false
        }
    }
}

/// Clears every saved per-preset override, refreshes any non-Eraser saved tool brushes bound to
/// those presets, and immediately restores stock defaults for the active preset if it was
/// modified. Returns how many overrides were cleared.
pub fn reset_all_overrides(app: &mut PhotocraftApp) -> usize {
    let cleared = app.ui.komaphone.dock.overrides.len();
    let names: Vec<String> = app.ui.komaphone.dock.overrides.keys().cloned().collect();
    app.ui.komaphone.dock.overrides.clear();
    for name in &names {
        if let Some(stock) = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name) && !is_blender_preset(p)).cloned() {
            reset_saved_brush_for_preset(app, &stock);
        }
    }
    if is_eraser_editing_session_brush(app) {
        return cleared;
    }
    if let Some(active) = app.session.tools.current_preset.clone()
        && let Some(stock) = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(&active) && !is_blender_preset(p)).cloned()
    {
        let active_was_modified =
            names.iter().any(|n| n.eq_ignore_ascii_case(&stock.name)) || !PresetOverride::diff(&stock.brush, &app.session.tools.brush).is_empty();
        if active_was_modified {
            let _ = reset_preset(app, &stock.name);
        }
    }
    cleared
}

/// Writes non-default dock/preset/recent-color fields into a `Preferences::komaphone_view` object.
pub(crate) fn write_to_view_prefs(dock: &KomaphoneDockState, quick_wheel: &QuickWheelState, map: &mut Map<String, Value>) {
    let splits = dock.splits.sanitized();
    if !splits.is_default()
        && let Ok(val) = serde_json::to_value(splits)
    {
        map.insert("dockSplits".into(), val);
    }
    let recent: Vec<[f32; 3]> = quick_wheel
        .recent_colors
        .iter()
        .filter(|rgb| rgb.iter().all(|c| c.is_finite()))
        .take(RECENT_COLOR_LIMIT)
        .map(|rgb| rgb.map(|c| c.clamp(0.0, 1.0)))
        .collect();
    if !recent.is_empty()
        && let Ok(val) = serde_json::to_value(&recent)
    {
        map.insert("recentColors".into(), val);
    }
    if !dock.favorites.is_empty()
        && let Ok(val) = serde_json::to_value(&dock.favorites)
    {
        map.insert("favoritePresets".into(), val);
    }
    if !dock.custom_tags.is_empty()
        && let Ok(val) = serde_json::to_value(&dock.custom_tags)
    {
        map.insert("customTags".into(), val);
    }
    if !dock.preset_tags.is_empty()
        && let Ok(val) = serde_json::to_value(&dock.preset_tags)
    {
        map.insert("presetTags".into(), val);
    }
    if !dock.overrides.is_empty()
        && let Ok(val) = serde_json::to_value(&dock.overrides)
    {
        map.insert("presetOverrides".into(), val);
    }
}

/// Restores dock/preset/recent-color fields from `Preferences::komaphone_view`, safely ignoring
/// corrupt or out-of-range entries.
pub(crate) fn restore_from_view_prefs(saved: &Value, dock: &mut KomaphoneDockState, quick_wheel: &mut QuickWheelState) {
    if let Some(v) = saved.get("dockSplits")
        && let Ok(splits) = serde_json::from_value::<DockSplits>(v.clone())
    {
        dock.splits = splits.sanitized();
    }
    if let Some(arr) = saved.get("recentColors").and_then(Value::as_array) {
        let mut restored = Vec::new();
        for item in arr.iter().take(RECENT_COLOR_LIMIT) {
            if let Ok(rgb) = serde_json::from_value::<[f32; 3]>(item.clone())
                && rgb.iter().all(|c| c.is_finite())
            {
                restored.push(rgb.map(|c| c.clamp(0.0, 1.0)));
            }
        }
        quick_wheel.recent_colors = restored;
    }
    if let Some(arr) = saved.get("favoritePresets").and_then(Value::as_array) {
        let mut favs = Vec::new();
        let mut seen = BTreeSet::new();
        for item in arr.iter().take(MAX_FAVORITES) {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty())
                && seen.insert(s.to_ascii_lowercase())
            {
                favs.push(s.to_owned());
            }
        }
        favs.sort_by_key(|s| s.to_ascii_lowercase());
        dock.favorites = favs;
    }
    if let Some(arr) = saved.get("customTags").and_then(Value::as_array) {
        let mut tags = Vec::new();
        let mut seen = BTreeSet::new();
        for item in arr.iter().take(MAX_CUSTOM_TAGS) {
            if let Some(raw) = item.as_str()
                && let Ok(clean) = normalize_tag(raw)
                && seen.insert(clean.to_ascii_lowercase())
            {
                tags.push(clean);
            }
        }
        tags.sort_by_key(|s| s.to_ascii_lowercase());
        dock.custom_tags = tags;
    }
    if let Some(obj) = saved.get("presetTags").and_then(Value::as_object) {
        let mut map = BTreeMap::new();
        for (preset, val) in obj.iter().take(MAX_PRESET_OVERRIDES) {
            let p = preset.trim();
            let Some(arr) = val.as_array() else { continue };
            if p.is_empty() {
                continue;
            }
            let mut tags = Vec::new();
            let mut seen = BTreeSet::new();
            for item in arr.iter().take(MAX_TAGS_PER_PRESET) {
                if let Some(raw) = item.as_str()
                    && let Ok(clean) = normalize_tag(raw)
                    && seen.insert(clean.to_ascii_lowercase())
                {
                    tags.push(clean);
                }
            }
            if !tags.is_empty() {
                tags.sort_by_key(|s| s.to_ascii_lowercase());
                map.insert(p.to_owned(), tags);
            }
        }
        dock.preset_tags = map;
    }
    if let Some(obj) = saved.get("presetOverrides").and_then(Value::as_object) {
        let mut map = BTreeMap::new();
        for (preset, val) in obj.iter().take(MAX_PRESET_OVERRIDES) {
            let p = preset.trim();
            if p.is_empty() {
                continue;
            }
            if let Ok(ov) = serde_json::from_value::<PresetOverride>(val.clone()) {
                let clean = ov.sanitized();
                if !clean.is_empty() {
                    map.insert(p.to_owned(), clean);
                }
            }
        }
        dock.overrides = map;
    }
    dock.last_saved_sig = None;
}

#[cfg(test)]
mod tests {
    use photocraft_color::BlendMode;
    use photocraft_engine::Session;
    use serde_json::{Map, Value, json};

    use super::{
        DockSplits, KomaphoneDockState, MAX_TAG_CHARS, PresetFilter, PresetOverride, filter_options, normalize_tag, reset_all_overrides, reset_preset,
        restore_from_view_prefs, select_preset, sync_from_session, write_to_view_prefs,
    };
    use crate::komaphone_quick_wheel::QuickWheelState;
    use crate::{PhotocraftApp, Services};

    #[test]
    fn dock_splits_clamp_sanitize_and_scale_on_tiny_heights() {
        let bad = DockSplits { color: f32::NAN, layers: f32::INFINITY }.sanitized();
        assert!(bad.color.is_finite() && bad.layers.is_finite());
        assert!(bad.color + bad.layers <= 0.96);

        let extreme = DockSplits { color: 0.99, layers: 0.99 }.sanitized();
        assert!((extreme.color - 0.90).abs() < 1e-4);
        assert!(extreme.layers >= 0.05 && extreme.color + extreme.layers <= 0.9501);

        let h = DockSplits::default().resolve_heights(560.0, [128.0, 152.0, 116.0]);
        assert!((h[0] + h[1] + h[2] - 560.0).abs() < 0.01);
        assert!(h[0] >= 128.0 && h[1] >= 152.0 && h[2] >= 116.0);

        let tiny = DockSplits::default().resolve_heights(180.0, [128.0, 152.0, 116.0]);
        assert!((tiny[0] + tiny[1] + tiny[2] - 180.0).abs() < 0.01);
        assert!(tiny.iter().all(|&v| v > 40.0));
    }

    #[test]
    fn tags_favorites_and_filtering_exclude_blenders() {
        let presets = photocraft_paint::presets::builtin();
        let mut dock = KomaphoneDockState::default();
        assert!(normalize_tag("   ").is_err());
        assert!(normalize_tag(&"a".repeat(MAX_TAG_CHARS + 1)).is_err());
        assert!(normalize_tag("Favorites").is_err());
        assert!(normalize_tag("Blenders").is_err());

        let tag = dock.add_custom_tag("  Inking ").expect("valid tag");
        assert_eq!(tag, "Inking");
        assert!(dock.toggle_favorite("Ink Pen"));
        assert!(dock.toggle_tag("Ink Pen", "Inking"));
        assert!(dock.toggle_tag("Hard Round", "Inking"));

        let opts = filter_options(&presets, &dock, true);
        assert!(!opts.iter().any(|(f, _)| matches!(f, PresetFilter::Group(g) if g == "Blenders")));
        assert!(opts.iter().any(|(f, l)| *f == PresetFilter::Tag("Inking".into()) && l == "#Inking"));

        let all = dock.filtered_indices(&presets, true);
        assert!(!all.iter().any(|&i| presets[i].group == "Blenders"));

        dock.filter = PresetFilter::Favorites;
        assert_eq!(dock.filtered_indices(&presets, true).len(), 1);

        dock.filter = PresetFilter::Tag("Inking".into());
        assert_eq!(dock.filtered_indices(&presets, true).len(), 2);

        dock.search = "pen".into();
        let matched = dock.filtered_indices(&presets, true);
        assert_eq!(matched.len(), 1);
        assert_eq!(presets[matched[0]].name, "Ink Pen");

        dock.delete_custom_tag("Inking");
        assert_eq!(dock.filter, PresetFilter::All);
        assert!(dock.sorted_tags().is_empty());
    }

    #[test]
    fn per_preset_overrides_round_trip_and_reset() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        let stock_hard = app.session.tools.presets.iter().find(|p| p.name == "Hard Round").unwrap().brush.size;
        let stock_soft = app.session.tools.presets.iter().find(|p| p.name == "Soft Round").unwrap().brush.size;

        assert!(select_preset(&mut app, "Hard Round", true));
        app.run("tools.setBrush", json!({ "brush": { "size": 77.0, "opacity": 0.42, "mode": "Multiply" } })).unwrap();
        sync_from_session(&mut app);
        assert!(app.ui.komaphone.dock.has_override("Hard Round"));

        // Switch away to Soft Round (stays at stock defaults) and back to Hard Round (restores override).
        assert!(select_preset(&mut app, "Soft Round", true));
        assert!((app.session.tools.brush.size - stock_soft).abs() < 1e-2);
        assert_eq!(app.session.tools.brush.mode, BlendMode::Normal);

        assert!(select_preset(&mut app, "Hard Round", true));
        assert!((app.session.tools.brush.size - 77.0).abs() < 1e-2);
        assert!((app.session.tools.brush.opacity - 0.42).abs() < 1e-3);
        assert_eq!(app.session.tools.brush.mode, BlendMode::Multiply);

        // Reset restores stock defaults immediately.
        assert!(reset_preset(&mut app, "Hard Round"));
        assert!(!app.ui.komaphone.dock.has_override("Hard Round"));
        assert!((app.session.tools.brush.size - stock_hard).abs() < 1e-2);
        assert_eq!(app.session.tools.brush.mode, BlendMode::Normal);

        // Rejects Blender preset in Komaphone.
        assert!(!select_preset(&mut app, "Blender Basic", true));
    }

    #[test]
    fn view_prefs_persistence_omits_defaults_and_sanitizes_corrupt_entries() {
        let dock = KomaphoneDockState::default();
        let qw = QuickWheelState::default();
        let mut map = Map::new();
        write_to_view_prefs(&dock, &qw, &mut map);
        assert!(map.is_empty(), "defaults must omit all keys");

        let mut custom = KomaphoneDockState { splits: DockSplits { color: 0.42, layers: 0.28 }, ..Default::default() };
        custom.toggle_favorite("Hard Round");
        custom.toggle_tag("Hard Round", "Sketch");
        custom.overrides.insert("Hard Round".into(), PresetOverride { size: Some(92.0), mode: Some(BlendMode::Screen), ..Default::default() });
        let mut qw2 = QuickWheelState::default();
        qw2.recent_colors = vec![[1.0, 0.25, 0.0], [0.1, 0.5, 0.9]];
        write_to_view_prefs(&custom, &qw2, &mut map);

        let mut restored = KomaphoneDockState::default();
        let mut restored_qw = QuickWheelState::default();
        restore_from_view_prefs(&Value::Object(map), &mut restored, &mut restored_qw);
        assert_eq!(restored.splits, custom.splits);
        assert_eq!(restored.favorites, vec!["Hard Round".to_owned()]);
        assert_eq!(restored.tags_for("Hard Round"), &["Sketch".to_owned()]);
        assert_eq!(restored.override_for("Hard Round").and_then(|o| o.size), Some(92.0));
        assert_eq!(restored_qw.recent_colors.len(), 2);

        // Corrupt JSON does not panic and strips invalid fields.
        let mut safe = KomaphoneDockState::default();
        let mut safe_qw = QuickWheelState::default();
        restore_from_view_prefs(
            &json!({
                "dockSplits": "nope",
                "recentColors": [[1.0, 2.0, -0.5], "bad", [null, 0.0, 0.0]],
                "favoritePresets": ["  ", "Soft Round", 42],
                "customTags": ["Blenders", "Valid"],
                "presetOverrides": { "Hard Round": { "size": 999999.0 }, "Bad": "oops" }
            }),
            &mut safe,
            &mut safe_qw,
        );
        assert_eq!(safe.splits, DockSplits::default());
        assert_eq!(safe_qw.recent_colors, vec![[1.0, 1.0, 0.0]]);
        assert_eq!(safe.favorites, vec!["Soft Round".to_owned()]);
        assert_eq!(safe.sorted_tags(), vec!["Valid".to_owned()]);
        assert_eq!(safe.override_for("Hard Round").and_then(|o| o.size), Some(photocraft_paint::MAX_BRUSH_SIZE));
        assert!(!safe.has_override("Bad"));
    }

    #[test]
    fn tbf03_eraser_edits_leave_brush_preset_overrides_untouched_and_override_summary_lists_fields() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.tool = crate::state::Tool::Brush;
        app.ui.brush_tool = crate::state::Tool::Brush;

        // Establish a known Brush override on Hard Round (mutating only size/opacity/mode).
        assert!(select_preset(&mut app, "Hard Round", true));
        let mut edited = app.session.tools.brush.clone();
        edited.size = 43.0;
        edited.opacity = 0.50;
        edited.mode = photocraft_color::BlendMode::ColorBurn;
        app.run("tools.setBrush", json!({ "brush": edited })).unwrap();
        sync_from_session(&mut app);
        let brush_ov = app.ui.komaphone.dock.override_for("Hard Round").cloned().expect("brush override recorded");
        assert!(brush_ov.summary().starts_with("Color Burn · 50% · 43 px"), "override summary must enumerate mode/opacity/size, got {:?}", brush_ov.summary());
        let exact_ov = PresetOverride { size: Some(43.0), opacity: Some(0.50), mode: Some(photocraft_color::BlendMode::ColorBurn), ..Default::default() };
        assert_eq!(exact_ov.summary(), "Color Burn · 50% · 43 px");

        // Switch to Eraser, select Hard Round, and tweak size/blend/opacity: Brush's dock.overrides must remain untouched!
        app.ui.tool = crate::state::Tool::Eraser;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert_eq!(app.ui.brush_tool, crate::state::Tool::Eraser);
        assert!(select_preset(&mut app, "Hard Round", false));
        app.run("tools.setBrush", json!({ "brush": { "size": 120.0, "opacity": 0.90, "mode": "Multiply" } })).unwrap();
        sync_from_session(&mut app);
        assert_eq!(
            app.ui.komaphone.dock.override_for("Hard Round"),
            Some(&brush_ov),
            "Eraser size/opacity/blend edits must NEVER overwrite Brush's PresetOverride"
        );

        // Switching back from Eraser to Brush must also preserve Brush's override cleanly.
        app.ui.tool = crate::state::Tool::Brush;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert_eq!(app.ui.komaphone.dock.override_for("Hard Round"), Some(&brush_ov));
    }

    #[test]
    fn tbf03_option_b_all_11_fields_persist_clear_on_manual_return_and_reset() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        let hard_preset = app.session.tools.presets.iter().find(|p| p.name == "Hard Round").cloned().unwrap();
        let soft_preset = app.session.tools.presets.iter().find(|p| p.name == "Soft Round").cloned().unwrap();
        let stock_hard = hard_preset.brush.clone();
        let stock_soft = soft_preset.brush.clone();

        let flipped_smoothing = !stock_hard.smoothing.enabled;
        assert!(select_preset(&mut app, "Hard Round", true));
        app.run(
            "tools.setBrush",
            json!({
                "brush": {
                    "size": 64.0,
                    "opacity": 0.45,
                    "flow": 0.65,
                    "hardness": 0.35,
                    "smoothing": { "enabled": flipped_smoothing, "amount": 0.55 },
                    "roundness": 0.50,
                    "angle": 35.0,
                    "spacing": 0.25,
                    "mode": "Multiply",
                    "behind": true,
                }
            }),
        )
        .unwrap();
        sync_from_session(&mut app);

        let ov = app.ui.komaphone.dock.active_override(&hard_preset).expect("all 11 overrides tracked");
        assert_eq!(ov.size, Some(64.0));
        assert!((ov.opacity.unwrap() - 0.45).abs() < 1e-4);
        assert!((ov.flow.unwrap() - 0.65).abs() < 1e-4);
        assert!((ov.hardness.unwrap() - 0.35).abs() < 1e-4);
        assert_eq!(ov.smoothing_enabled, Some(flipped_smoothing));
        assert!((ov.smoothing_amount.unwrap() - 0.55).abs() < 1e-4);
        assert!((ov.roundness.unwrap() - 0.50).abs() < 1e-4);
        assert!((ov.angle.unwrap() - 35.0).abs() < 1e-3);
        assert!((ov.spacing.unwrap() - 0.25).abs() < 1e-4);
        assert_eq!(ov.mode, Some(BlendMode::Multiply));
        assert_eq!(ov.behind, Some(true));
        assert_eq!(app.ui.komaphone.dock.modified_count(&app.session.tools.presets, true), 1);

        // Switching to Soft Round applies Soft Round's stock defaults without leaking Hard Round's overrides (including smoothing!).
        assert!(select_preset(&mut app, "Soft Round", true));
        let b_soft = &app.session.tools.brush;
        assert!((b_soft.size - stock_soft.size).abs() < 1e-2);
        assert_eq!(b_soft.mode, stock_soft.mode);
        assert_eq!(b_soft.behind, stock_soft.behind);
        assert_eq!(b_soft.smoothing.enabled, stock_soft.smoothing.enabled);
        assert!((b_soft.smoothing.amount - stock_soft.smoothing.amount).abs() < 1e-4);
        assert!(!app.ui.komaphone.dock.is_modified(&soft_preset));

        // Switching back to Hard Round restores all 11 overridden fields.
        assert!(select_preset(&mut app, "Hard Round", true));
        let b_hard = &app.session.tools.brush;
        assert!((b_hard.size - 64.0).abs() < 1e-2);
        assert!((b_hard.opacity - 0.45).abs() < 1e-4);
        assert!((b_hard.flow - 0.65).abs() < 1e-4);
        assert!((b_hard.hardness - 0.35).abs() < 1e-4);
        assert_eq!(b_hard.smoothing.enabled, flipped_smoothing);
        assert!((b_hard.smoothing.amount - 0.55).abs() < 1e-4);
        assert!((b_hard.roundness - 0.50).abs() < 1e-4);
        assert!((b_hard.angle - 35.0).abs() < 1e-3);
        assert!((b_hard.spacing - 0.25).abs() < 1e-4);
        assert_eq!(b_hard.mode, BlendMode::Multiply);
        assert!(b_hard.behind);

        // Manually returning all 11 fields to stock clears the override & badge cleanly.
        app.run("tools.setBrush", json!({ "brush": PresetOverride::stock_reset_patch(&stock_hard) })).unwrap();
        sync_from_session(&mut app);
        assert!(!app.ui.komaphone.dock.is_modified(&hard_preset));
        assert!(!app.ui.komaphone.dock.has_override("Hard Round"));
        assert_eq!(app.ui.komaphone.dock.modified_count(&app.session.tools.presets, true), 0);

        // Re-modify both Hard Round (including smoothing) and Soft Round, then verify reset_preset & reset_all_overrides.
        app.run("tools.setBrush", json!({ "brush": { "size": 88.0, "smoothing": { "enabled": true, "amount": 0.7 }, "behind": true } })).unwrap();
        sync_from_session(&mut app);
        assert!(select_preset(&mut app, "Soft Round", true));
        app.run("tools.setBrush", json!({ "brush": { "opacity": 0.35, "mode": "Screen" } })).unwrap();
        sync_from_session(&mut app);
        assert_eq!(app.ui.komaphone.dock.modified_count(&app.session.tools.presets, true), 2);

        // Switch back to Hard Round and reset only Hard Round -> all 11 fields (including smoothing & behind) reset!
        assert!(select_preset(&mut app, "Hard Round", true));
        assert!(reset_preset(&mut app, "Hard Round"));
        assert!(!app.ui.komaphone.dock.is_modified(&hard_preset));
        assert!(app.ui.komaphone.dock.is_modified(&soft_preset));
        let b_after = &app.session.tools.brush;
        assert!((b_after.size - stock_hard.size).abs() < 1e-2);
        assert_eq!(b_after.smoothing.enabled, stock_hard.smoothing.enabled);
        assert!((b_after.smoothing.amount - stock_hard.smoothing.amount).abs() < 1e-4);
        assert_eq!(b_after.behind, stock_hard.behind);

        // Reset all modified clears remaining Soft Round override and resets active preset if modified.
        assert!(select_preset(&mut app, "Soft Round", true));
        assert_eq!(reset_all_overrides(&mut app), 1);
        assert_eq!(app.ui.komaphone.dock.modified_count(&app.session.tools.presets, true), 0);
        assert_eq!(app.session.tools.brush.mode, stock_soft.mode);
        assert!((app.session.tools.brush.opacity - stock_soft.opacity).abs() < 1e-4);
    }

    #[test]
    fn active_override_ignores_no_op_entry_matching_stock() {
        let presets = photocraft_paint::presets::builtin();
        let hard = presets.iter().find(|p| p.name == "Hard Round").unwrap();
        let mut dock = KomaphoneDockState::default();
        dock.overrides.insert("Hard Round".into(), PresetOverride { size: Some(hard.brush.size), mode: Some(hard.brush.mode), ..Default::default() });
        assert!(dock.active_override(hard).is_none());
        assert!(!dock.is_modified(hard));
        assert_eq!(dock.modified_count(&presets, true), 0);
    }

    #[test]
    fn tbf03_reset_across_tool_switch_never_resurrects_stale_override() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.tool = crate::state::Tool::Brush;
        app.ui.brush_tool = crate::state::Tool::Brush;
        let stock_hard = app.session.tools.presets.iter().find(|p| p.name == "Hard Round").unwrap().brush.clone();
        let stock_soft = app.session.tools.presets.iter().find(|p| p.name == "Soft Round").unwrap().brush.clone();

        // On Brush: modify Hard Round, then switch to Pencil so Brush's modified state is parked in tool_brushes.
        assert!(select_preset(&mut app, "Hard Round", false));
        app.run("tools.setBrush", json!({ "brush": { "size": 64.0, "mode": "Multiply", "behind": true } })).unwrap();
        sync_from_session(&mut app);
        assert!(app.ui.komaphone.dock.has_override("Hard Round"));

        app.ui.tool = crate::state::Tool::Pencil;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert!(select_preset(&mut app, "Soft Round", false));
        app.run("tools.setBrush", json!({ "brush": { "size": 90.0, "opacity": 0.40 } })).unwrap();
        sync_from_session(&mut app);
        assert!(app.ui.komaphone.dock.has_override("Soft Round"));

        // Reset Hard Round while on Pencil -> switching back to Brush must NOT resurrect Multiply/Behind/64px!
        assert!(reset_preset(&mut app, "Hard Round"));
        assert!(!app.ui.komaphone.dock.has_override("Hard Round"));

        app.ui.tool = crate::state::Tool::Brush;
        crate::paint_mouse::sync_tool_brush(&mut app);
        let b = &app.session.tools.brush;
        assert!((b.size - stock_hard.size).abs() < 1e-2, "stale Brush size resurrected: {}", b.size);
        assert_eq!(b.mode, stock_hard.mode, "stale Brush mode resurrected");
        assert_eq!(b.behind, stock_hard.behind, "stale Brush behind resurrected");
        assert!(!app.ui.komaphone.dock.has_override("Hard Round"));

        // Now reset_all_overrides while on Brush (Pencil's Soft Round override is parked in tool_brushes),
        // also keep an Eraser brush customized so Eraser stays untouched.
        app.ui.tool = crate::state::Tool::Eraser;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert!(select_preset(&mut app, "Soft Round", false));
        app.run("tools.setBrush", json!({ "brush": { "size": 120.0 } })).unwrap();
        app.ui.tool = crate::state::Tool::Brush;
        crate::paint_mouse::sync_tool_brush(&mut app);

        assert_eq!(reset_all_overrides(&mut app), 1);

        // Switching back to Pencil must receive stock Soft Round, NOT stale 90px / 40%.
        app.ui.tool = crate::state::Tool::Pencil;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert!((app.session.tools.brush.size - stock_soft.size).abs() < 1e-2, "stale Pencil size resurrected");
        assert!((app.session.tools.brush.opacity - stock_soft.opacity).abs() < 1e-3, "stale Pencil opacity resurrected");

        // Eraser keeps its independent 120px size untouched.
        app.ui.tool = crate::state::Tool::Eraser;
        crate::paint_mouse::sync_tool_brush(&mut app);
        assert!((app.session.tools.brush.size - 120.0).abs() < 1e-2, "Eraser brush must stay untouched");
    }

    #[test]
    fn smooth01_preset_override_tracks_pulled_string_and_smoothing_options_across_switches_prefs_and_reset() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        let hard_preset = app.session.tools.presets.iter().find(|p| p.name == "Hard Round").cloned().unwrap();
        let soft_preset = app.session.tools.presets.iter().find(|p| p.name == "Soft Round").cloned().unwrap();
        let stock_hard = hard_preset.brush.clone();
        let stock_soft = soft_preset.brush.clone();

        assert!(select_preset(&mut app, "Hard Round", true));
        app.run(
            "tools.setBrush",
            json!({
                "brush": {
                    "smoothing": {
                        "enabled": true,
                        "amount": 0.65,
                        "pulledString": true,
                        "catchUp": false,
                        "catchUpOnEnd": false,
                        "adjustForZoom": false,
                    }
                }
            }),
        )
        .unwrap();
        sync_from_session(&mut app);

        let ov = app.ui.komaphone.dock.active_override(&hard_preset).expect("smoothing options recorded in PresetOverride");
        assert!((ov.smoothing_amount.unwrap() - 0.65).abs() < 1e-4);
        assert_eq!(ov.smoothing_pulled_string, Some(true));
        assert_eq!(ov.smoothing_catch_up, Some(false));
        assert_eq!(ov.smoothing_catch_up_on_end, Some(false));
        assert_eq!(ov.smoothing_adjust_for_zoom, Some(false));
        let summary = ov.summary();
        assert!(summary.contains("Smooth 65%") && summary.contains("Pulled String"), "unexpected summary: {summary}");

        // View prefs round-trip preserves all smoothing option overrides.
        let mut map = Map::new();
        write_to_view_prefs(&app.ui.komaphone.dock, &app.ui.komaphone.quick_wheel, &mut map);
        let mut restored_dock = KomaphoneDockState::default();
        let mut restored_qw = QuickWheelState::default();
        restore_from_view_prefs(&Value::Object(map), &mut restored_dock, &mut restored_qw);
        assert_eq!(restored_dock.override_for("Hard Round"), Some(&ov));

        // Switching to Soft Round restores Soft Round's stock smoothing options (zero leak!).
        assert!(select_preset(&mut app, "Soft Round", true));
        let sm_soft = &app.session.tools.brush.smoothing;
        assert_eq!(sm_soft.pulled_string, stock_soft.smoothing.pulled_string);
        assert_eq!(sm_soft.catch_up, stock_soft.smoothing.catch_up);
        assert_eq!(sm_soft.catch_up_on_end, stock_soft.smoothing.catch_up_on_end);
        assert_eq!(sm_soft.adjust_for_zoom, stock_soft.smoothing.adjust_for_zoom);
        assert!(!app.ui.komaphone.dock.is_modified(&soft_preset));

        // Switching back to Hard Round restores all 4 smoothing options + amount.
        assert!(select_preset(&mut app, "Hard Round", true));
        let sm_hard = &app.session.tools.brush.smoothing;
        assert!(sm_hard.enabled);
        assert!((sm_hard.amount - 0.65).abs() < 1e-4);
        assert!(sm_hard.pulled_string);
        assert!(!sm_hard.catch_up);
        assert!(!sm_hard.catch_up_on_end);
        assert!(!sm_hard.adjust_for_zoom);

        // Reset restores stock pulled-string and catch-up options cleanly and clears Mod badge.
        assert!(reset_preset(&mut app, "Hard Round"));
        assert!(!app.ui.komaphone.dock.is_modified(&hard_preset));
        let sm_reset = &app.session.tools.brush.smoothing;
        assert_eq!(sm_reset.enabled, stock_hard.smoothing.enabled);
        assert!((sm_reset.amount - stock_hard.smoothing.amount).abs() < 1e-4);
        assert_eq!(sm_reset.pulled_string, stock_hard.smoothing.pulled_string);
        assert_eq!(sm_reset.catch_up, stock_hard.smoothing.catch_up);
        assert_eq!(sm_reset.catch_up_on_end, stock_hard.smoothing.catch_up_on_end);
        assert_eq!(sm_reset.adjust_for_zoom, stock_hard.smoothing.adjust_for_zoom);

        // Toggling ONLY Pulled String Mode (with default amount) still marks preset modified and resets cleanly.
        app.run("tools.setBrush", json!({ "brush": { "smoothing": { "pulledString": true } } })).unwrap();
        sync_from_session(&mut app);
        assert!(app.ui.komaphone.dock.is_modified(&hard_preset));
        assert!(reset_preset(&mut app, "Hard Round"));
        assert!(!app.ui.komaphone.dock.is_modified(&hard_preset));
        assert!(!app.session.tools.brush.smoothing.pulled_string);
    }
}

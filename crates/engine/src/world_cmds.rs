//! Stable shared-world commands. Identity comes exclusively from the active
//! authenticated worker; invitations and artwork never enter the editor journal.
use photocraft_scene::shared::{DeviceId, Edit, MediaId, OpId, PatchId, WorldState};
use photocraft_scene::world_protocol as wire;
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::cmd::komaphone_params::{bounded_parse, empty as shared_empty};
use crate::commands::{CommandSpec, always};
use crate::{EngineError, Result, Session};

mod assets;
mod layers;
mod lifecycle;
mod navigation;
mod playback;
mod stroke_copy;
pub use assets::{parse_export, parse_restore};

fn error(value: impl std::fmt::Display) -> EngineError {
    EngineError::Other(value.to_string())
}
fn available(s: &Session) -> std::result::Result<(), String> {
    if s.worlds.is_local() {
        if !s.worlds.local_available() {
            return Err("Local canvases require native storage".into());
        }
        if s.worlds.local_account.is_none() {
            return Err("Local canvas identity is unavailable".into());
        }
        return Ok(());
    }
    if !s.worlds.available() {
        return Err("Shared canvases require native storage".into());
    }
    if !s.worlds.connected() {
        return Err("Connect your profile to the private service first".into());
    }
    Ok(())
}
fn shared_available(s: &Session) -> std::result::Result<(), String> {
    if s.worlds.is_local() {
        return Err("This action is only available for Shared Canvases".into());
    }
    available(s)
}
fn shared_opened(s: &Session) -> std::result::Result<(), String> {
    shared_available(s)?;
    if s.worlds.active.is_none() {
        return Err("Open a shared canvas first".into());
    }
    Ok(())
}
fn local_available_cmd(s: &Session) -> std::result::Result<(), String> {
    if !s.worlds.is_local() {
        return Err("This action is only available for Local Canvases".into());
    }
    available(s)
}
fn require_shared(s: &Session) -> Result<()> {
    if s.worlds.is_local() {
        return Err(error("This action is only available for Shared Canvases"));
    }
    Ok(())
}
fn opened(s: &Session) -> std::result::Result<(), String> {
    available(s)?;
    if s.worlds.active.is_none() {
        return Err(if s.worlds.is_local() { "Open a local canvas first" } else { "Open a shared canvas first" }.into());
    }
    Ok(())
}
fn eval_history_target(world: &WorldState, target: Option<Target>, redo: bool) -> std::result::Result<(), String> {
    let Some(target) = target else {
        return Err(if redo { "Nothing on this device is ready to redo" } else { "Nothing on this device is ready to undo" }.into());
    };
    if world.layers.get(usize::from(target.layer())).is_some_and(|layer| layer.locked) {
        return Err("Layer is locked — unlock it to undo or redo edits on this layer".into());
    }
    Ok(())
}
fn locked_layers_mask(world: &WorldState) -> u8 {
    let mut mask = 0u8;
    for (idx, layer) in world.layers.iter().enumerate() {
        if layer.locked && idx < 8 {
            mask |= 1u8 << idx;
        }
    }
    mask
}
fn can_history(s: &Session, redo: bool) -> std::result::Result<(), String> {
    opened(s)?;
    let active = s.worlds.active.as_ref().ok_or_else(|| "Open a canvas first".to_owned())?;
    if active.viewer.review.as_ref().is_some_and(|r| r.interval.is_some()) {
        return Err("Exit catch-up playback before editing the current canvas".into());
    }
    let account = s.worlds.active_account().ok_or_else(|| "Connect your profile first".to_owned())?;
    let key = crate::worlds::HistoryAvailabilityKey {
        canvas: active.info.canvas,
        epoch: active.info.epoch,
        revision: active.display.revision,
        layers_revision: active.display.layers_revision,
        base_revision: active.display.base_revision(),
        pending: active.pending,
        strokes_len: active.display.strokes.len(),
        media_len: active.display.media.len(),
        patches_len: active.display.patches.len(),
        last_op_id: active.display.event_at(active.display.revision).map(|ev| ev.op.id),
        locked_layers_mask: locked_layers_mask(&active.display),
        profile: account.profile,
        device: account.device,
    };
    let (undo_res, redo_res) = s.worlds.cached_history_availability(key, || {
        let (undo_target, redo_target) = history_both_targets(&active.display, account.profile, account.device);
        (eval_history_target(&active.display, undo_target, false), eval_history_target(&active.display, redo_target, true))
    });
    if redo { redo_res } else { undo_res }
}
fn can_undo(s: &Session) -> std::result::Result<(), String> {
    can_history(s, false)
}
fn can_redo(s: &Session) -> std::result::Result<(), String> {
    can_history(s, true)
}
fn active(s: &Session) -> Result<&crate::worlds::Canvas> {
    s.worlds.active.as_ref().ok_or_else(|| error(if s.worlds.is_local() { "Open a local canvas first" } else { "Open a shared canvas first" }))
}
fn identity(s: &Session) -> Result<(OwnerId, DeviceId)> {
    s.worlds.active_account().map(|a| (a.profile, a.device)).ok_or_else(|| error("Connect your profile first"))
}
fn owner(s: &Session) -> Result<()> {
    if active(s)?.info.owner != identity(s)?.0 {
        return Err(error("Only this canvas's owner can change its name or members"));
    }
    Ok(())
}
fn same(s: &Session, canvas: CanvasId) -> Result<()> {
    if active(s)?.info.canvas != canvas {
        return Err(error("This request belongs to another canvas"));
    }
    Ok(())
}
pub(super) fn check_layer_writable(s: &Session, layer: u8) -> Result<()> {
    let active = active(s)?;
    let Some(meta) = active.display.layers.get(usize::from(layer)) else {
        return Err(error("Layer index must be between 0 and 7"));
    };
    if meta.locked {
        return Err(error("Layer is locked"));
    }
    if (active.viewer.hidden_layers & (1u8 << layer)) != 0 {
        return Err(error("This layer is hidden in your view"));
    }
    Ok(())
}
fn empty(p: &Value) -> Result<()> {
    shared_empty(p, "world")
}
fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    bounded_parse(value, "world", wire::MAX_REQUEST_BYTES)
}
fn fresh() -> Result<String> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(error)?;
        if bytes.iter().all(|b| *b == 0) {
            return Err(error("Could not allocate a nonzero world identity"));
        }
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(error("Shared worlds require the native app"))
    }
}
fn utc_ms() -> Result<u64> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        u64::try_from(chrono::Utc::now().timestamp_millis()).map_err(error)
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(error("Shared invitations require the native app"))
    }
}
fn pending(s: &mut Session, action: wire::Action) -> Result<Value> {
    let sequence = s.world_request(action)?;
    Ok(json!({"pending":true,"accepted":false,"request":sequence}))
}
fn edit(s: &mut Session, action: Edit) -> Result<Value> {
    s.world_edit(active(s)?.info.canvas, action)?;
    Ok(json!({"pending":true,"saved":false}))
}
type Run = fn(&mut Session, &Value) -> Result<Value>;
type Enabled = fn(&Session) -> std::result::Result<(), String>;
fn spec(id: &'static str, label: &'static str, params: &'static str, enabled: Enabled, run: Run) -> CommandSpec {
    CommandSpec { id, label, params, enabled, run, menu: &[], shortcut: None, journal: false }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    name: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    canvas: CanvasId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    canvas: CanvasId,
    name: String,
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invite {
    recipient: OwnerId,
    expires_in_ms: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptFull {
    canvas: CanvasId,
    id: OpId,
    secret: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteCode {
    code_or_token: String,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Accept {
    Full(AcceptFull),
    Code(InviteCode),
}
fn validate_code_or_token(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || raw.len() > wire::MAX_INVITE_CODE_OR_TOKEN_BYTES || raw.chars().any(char::is_control) {
        return Err(error("Invalid invitation code or token"));
    }
    Ok(trimmed.to_owned())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    member: OwnerId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draw {
    canvas: CanvasId,
    id: Option<StrokeId>,
    anchor: RegionKey,
    points: Vec<[f64; 2]>,
    width: f64,
    color: Srgba,
    #[serde(default)]
    erase: bool,
    #[serde(default)]
    brush: Option<Box<photocraft_scene::brush::StrokeBrush>>,
    #[serde(default)]
    samples: Option<Vec<photocraft_scene::brush::StrokeSample>>,
    #[serde(default)]
    layer: Option<u8>,
    #[serde(default)]
    preserve_alpha: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Presence {
    camera: photocraft_scene::Camera,
    preview: Vec<[f64; 2]>,
    cursor: Option<photocraft_scene::Point>,
    stroke: Option<wire::PreviewStyle>,
    #[serde(default)]
    active_layer: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Stroke(StrokeId, u8),
    Media(MediaId, u8),
    Patch(PatchId, u8),
}
impl Target {
    fn layer(self) -> u8 {
        match self {
            Self::Stroke(_, layer) | Self::Media(_, layer) | Self::Patch(_, layer) => layer,
        }
    }
}
/// Single zero-allocation pass computing both the device-local undo target and redo target.
/// Tie-breaking uses `>=` in exact `(strokes, media, patches)` order to match `Iterator::max_by_key`.
fn history_both_targets(world: &WorldState, profile: OwnerId, device: DeviceId) -> (Option<Target>, Option<Target>) {
    let mut latest_created = 0u64;
    let mut best_undo: Option<(u64, Target)> = None;
    let mut best_redo: Option<(u64, Target)> = None;

    let mut consider = |target: Target, visible: bool, created: u64, changed: u64| {
        if created > latest_created {
            latest_created = created;
        }
        if visible {
            if best_undo.is_none_or(|(best_rev, _)| changed >= best_rev) {
                best_undo = Some((changed, target));
            }
        } else if best_redo.is_none_or(|(best_rev, _)| changed >= best_rev) {
            best_redo = Some((changed, target));
        }
    };

    for s in world.strokes.values() {
        if s.device == device && s.stroke.owner == profile {
            consider(Target::Stroke(s.stroke.id, s.stroke.layer), s.visible, s.created_revision, s.changed_revision);
        }
    }
    for m in world.media.values() {
        if m.device == device && m.media.owner == profile {
            consider(Target::Media(m.media.id, m.media.layer), m.visible, m.created_revision, m.changed_revision);
        }
    }
    for p in world.patches.values() {
        if p.device == device && p.patch.owner == profile {
            consider(Target::Patch(p.patch.id, p.patch.layer), p.visible, p.created_revision, p.changed_revision);
        }
    }

    let undo = best_undo.map(|(_, t)| t);
    let redo = best_redo.and_then(|(changed, t)| (changed > latest_created).then_some(t));
    (undo, redo)
}
fn history_target(world: &WorldState, profile: OwnerId, device: DeviceId, redo: bool) -> Option<Target> {
    let (undo_target, redo_target) = history_both_targets(world, profile, device);
    if redo { redo_target } else { undo_target }
}
fn undo_redo(s: &mut Session, p: &Value, redo: bool) -> Result<Value> {
    empty(p)?;
    let (profile, device) = identity(s)?;
    let target = history_target(&active(s)?.display, profile, device, redo)
        .ok_or_else(|| error(if redo { "Nothing on this device is ready to redo" } else { "Nothing on this device is ready to undo" }))?;
    if active(s)?.display.layers.get(usize::from(target.layer())).is_some_and(|layer| layer.locked) {
        return Err(error("Layer is locked — unlock it to undo or redo edits on this layer"));
    }
    edit(
        s,
        match target {
            Target::Stroke(stroke, _) => Edit::SetStrokeVisible { stroke, visible: redo },
            Target::Media(media, _) => Edit::SetMediaVisible { media, visible: redo },
            Target::Patch(patch, _) => Edit::SetPatchVisible { patch, visible: redo },
        },
    )
}

pub fn specs() -> Vec<CommandSpec> {
    let mut specs = vec![
        spec("komaphone.world.status", "Shared canvas status", "{}", always, |s, p| {
            empty(p)?;
            s.poll_worlds();
            let canvas = s.worlds.active.as_ref().map(|a| {
                json!({"info":a.info,"pending":a.pending,"canonical_revision":a.canonical.revision,
                "display_revision":a.display.revision,"stroke_count":a.display.strokes.len(),"media_count":a.display.media.len(),
                "patch_count":a.display.patches.len(),"layers":a.display.layers,"layer_order":a.display.layer_order,"layers_revision":a.display.layers_revision,
                "tours":a.display.tours.values().map(|tour|json!({"id":tour.id,"name":tour.name,"revision":tour.revision,"stops":tour.stops.len()})).collect::<Vec<_>>(),"viewer":a.viewer,"notice":a.notice})
            });
            Ok(
                json!({"mode":s.worlds.mode,"available":s.worlds.available(),"local_available":s.worlds.local_available(),"connected":s.worlds.connected(),"ready":s.worlds.ready(),"busy":s.worlds.busy(),"account":s.worlds.account,"local_account":s.worlds.local_account,"active_account":s.worlds.active_account(),"copy_to_local":s.worlds.copy_to_local,
                "requests_pending":s.worlds.requests_pending(),"presence_requests_pending":s.worlds.presence_requests_pending(),"flight":s.worlds.flight.as_ref().map(|flight|json!({"from":flight.from,"to":flight.to,"elapsed":flight.elapsed,"duration":flight.duration,"paused":flight.paused})),"invitation_id":s.worlds.invitation.as_ref().and_then(|value|value.get("id")),"invitation_short_code":s.worlds.invitation.as_ref().and_then(|value|value.get("short_code")),"invite_preview":s.worlds.invite_preview,
                "active":canvas,"items":s.worlds.items,"trash":s.worlds.trash,"people":s.worlds.people,"members":s.worlds.members,"peers":s.worlds.peers,"dropped_previews":s.worlds.dropped_previews,
                "error":s.worlds.error,"notice":s.worlds.notice,"state":s.worlds.status(),"export":s.worlds.assets.export,"media_error":s.worlds.assets.error,
                "recovery":s.worlds.recovery.iter().map(|item|json!({"id":item.operation.id,"canvas":item.operation.canvas,"reason":item.reason})).collect::<Vec<_>>(),"recovery_next":s.worlds.recovery_next,
                "prepared_media":s.worlds.assets.prepared().map(|media|json!({"frames":media.frames.len(),"looping":media.looping,"provenance":media.provenance,"dimensions":media.frames.first().map(|frame|[frame.width,frame.height])}))}),
            )
        }),
        spec("komaphone.world.list", "Refresh canvases", "{}", available, |s, p| {
            empty(p)?;
            pending(s, wire::Action::List { after: None, limit: wire::MAX_PAGE })
        }),
        spec("komaphone.world.people", "Find service members", "{}", shared_available, |s, p| {
            require_shared(s)?;
            empty(p)?;
            pending(s, wire::Action::People { after: None, limit: wire::MAX_PAGE })
        }),
        spec("komaphone.world.create", "Create canvas", r#"{"name":string}"#, available, |s, p| {
            let p: Name = parse(p)?;
            photocraft_scene::validate_name(&p.name).map_err(error)?;
            let canvas = CanvasId::new(&fresh()?).map_err(error)?;
            s.world_create(canvas, p.name)?;
            Ok(json!({"pending":true,"accepted":false,"canvas":canvas}))
        }),
        spec("komaphone.world.open", "Open canvas", r#"{"canvas":id}"#, available, |s, p| {
            let p: Open = parse(p)?;
            s.world_open(p.canvas)?;
            Ok(json!({"pending":true}))
        }),
        spec("komaphone.world.rename", "Rename canvas", r#"{"canvas":id,"name":string,"expected_revision":integer?}"#, opened, |s, p| {
            let p: Rename = parse(p)?;
            same(s, p.canvas)?;
            owner(s)?;
            photocraft_scene::validate_name(&p.name).map_err(error)?;
            let expected_revision = p.expected_revision.unwrap_or(active(s)?.display.metadata_revision);
            edit(s, Edit::Rename { name: p.name, expected_revision })
        }),
        spec("komaphone.world.members", "Canvas members", "{}", shared_opened, |s, p| {
            require_shared(s)?;
            empty(p)?;
            pending(s, wire::Action::Members { canvas: active(s)?.info.canvas, after: None, limit: wire::MAX_PAGE })
        }),
        spec(
            "komaphone.world.invite",
            "Invite to shared canvas",
            r#"{"recipient":profile_id,"expires_in_ms":integer=86400000(max604800000)}"#,
            shared_opened,
            |s, p| {
                require_shared(s)?;
                let p: Invite = parse(p)?;
                owner(s)?;
                if p.recipient == identity(s)?.0 {
                    return Err(error("The owner already belongs to this canvas"));
                }
                let duration = p.expires_in_ms.unwrap_or(86400000);
                if !(1..=604800000).contains(&duration) {
                    return Err(error("Invitation duration must be within seven days"));
                }
                let now = utc_ms()?;
                let expires_at_ms = now.checked_add(duration).ok_or_else(|| error("Invitation expiry overflow"))?;
                let canvas = active(s)?.info.canvas;
                let id = OpId::new(&fresh()?).map_err(error)?;
                let secret = format!("{}{}", fresh()?, fresh()?);
                let sequence = s.world_request(wire::Action::Invite { canvas, id, recipient: p.recipient, secret: secret.clone(), expires_at_ms })?;
                Ok(json!({"pending":true,"accepted":false,"request":sequence}))
            },
        ),
        spec("komaphone.world.previewInvite", "Preview canvas invitation", r#"{"code_or_token":string}"#, shared_available, |s, p| {
            require_shared(s)?;
            let p: InviteCode = parse(p)?;
            let code_or_token = validate_code_or_token(&p.code_or_token)?;
            pending(s, wire::Action::PreviewInvite { code_or_token })
        }),
        spec("komaphone.world.previewInvite.cancel", "Clear canvas invitation preview", "{}", always, |s, p| {
            empty(p)?;
            s.worlds.clear_invite_preview();
            Ok(json!({"cleared": true}))
        }),
        spec(
            "komaphone.world.accept",
            "Accept canvas invitation",
            r#"{"canvas":id,"id":invitation_id,"secret":capability}|{"code_or_token":string}"#,
            shared_available,
            |s, p| {
                require_shared(s)?;
                match parse::<Accept>(p)? {
                    Accept::Full(p) => {
                        photocraft_party::protocol::validate_secret(&p.secret).map_err(error)?;
                        pending(s, wire::Action::Accept { canvas: p.canvas, id: p.id, secret: p.secret })
                    }
                    Accept::Code(p) => {
                        let code_or_token = validate_code_or_token(&p.code_or_token)?;
                        pending(s, wire::Action::AcceptCode { code_or_token })
                    }
                }
            },
        ),
        spec("komaphone.world.remove", "Remove canvas member", r#"{"member":profile_id}"#, shared_opened, |s, p| {
            require_shared(s)?;
            let p: Member = parse(p)?;
            owner(s)?;
            if p.member == identity(s)?.0 {
                return Err(error("The owner cannot be removed"));
            }
            pending(s, wire::Action::Remove { canvas: active(s)?.info.canvas, member: p.member })
        }),
        spec("komaphone.world.leave", "Leave shared canvas", "{}", shared_opened, |s, p| {
            require_shared(s)?;
            empty(p)?;
            if identity(s)?.0 == active(s)?.info.owner {
                return Err(error("The canvas owner cannot leave"));
            }
            pending(s, wire::Action::Leave { canvas: active(s)?.info.canvas })
        }),
        spec(
            "komaphone.world.stroke",
            "Draw on shared canvas",
            r#"{"canvas":id,"id":stroke_id?,"anchor":region,"points":[[x,y]],"width":diameter,"color":{"rgba":[r,g,b,a]},"erase":false,"brush":stroke_brush?,"samples":[stroke_sample]?,"layer":integer?,"preserve_alpha":bool?}"#,
            opened,
            |s, p| {
                if p.get("points").and_then(Value::as_array).is_none_or(|p| p.is_empty() || p.len() > photocraft_scene::MAX_POINTS) {
                    return Err(error("A world stroke needs 1–8192 samples"));
                }
                let p: Draw = parse(p)?;
                same(s, p.canvas)?;
                let layer = p.layer.unwrap_or(active(s)?.viewer.active_layer);
                check_layer_writable(s, layer)?;
                let lock_alpha = active(s)?.display.layers.get(usize::from(layer)).is_some_and(|meta| meta.lock_alpha);
                let preserve_alpha = if lock_alpha {
                    if p.erase {
                        return Err(error("Transparent pixels are locked on this layer — unlock Alpha Lock to erase"));
                    }
                    if p.preserve_alpha == Some(false) {
                        return Err(error("Transparent pixels are locked on this layer"));
                    }
                    true
                } else {
                    p.preserve_alpha.unwrap_or(false)
                };
                let stroke = Stroke {
                    id: match p.id {
                        Some(id) => id,
                        None => StrokeId::new(&fresh()?).map_err(error)?,
                    },
                    canvas: p.canvas,
                    owner: identity(s)?.0,
                    revision: 0,
                    anchor: p.anchor,
                    points: p.points,
                    width: p.width,
                    color: p.color,
                    erase: p.erase,
                    brush: p.brush,
                    samples: p.samples,
                    layer,
                    preserve_alpha,
                };
                stroke.validate().map_err(error)?;
                if let Some(brush) = stroke.brush.as_deref() {
                    crate::world_brush::validate_stroke_brush_assets(brush)?;
                }
                photocraft_scene::render::spatial_cells(&stroke, photocraft_scene::MAX_SPATIAL_CELLS).map_err(error)?;
                s.worlds.tour_playback = None;
                edit(s, Edit::AddStroke { stroke })
            },
        ),
        spec("komaphone.world.undo", "Undo my device's last edit", "{}", can_undo, |s, p| undo_redo(s, p, false)),
        spec("komaphone.world.redo", "Redo my device's last edit", "{}", can_redo, |s, p| undo_redo(s, p, true)),
        spec("komaphone.world.peers", "Shared canvas presence", "{}", shared_opened, |s, p| {
            require_shared(s)?;
            empty(p)?;
            pending(s, wire::Action::Peers { canvas: active(s)?.info.canvas })
        }),
        spec(
            "komaphone.world.presence",
            "Publish my transient canvas presence",
            r#"{"camera":camera,"preview":[[x,y]],"cursor":point?,"stroke":preview_style?,"active_layer":integer(0..7)?}"#,
            shared_opened,
            |s, p| {
                require_shared(s)?;
                if p.get("preview").and_then(Value::as_array).is_none_or(|a| a.len() > wire::MAX_PREVIEW_POINTS) {
                    return Err(error("Presence preview exceeds 128 samples"));
                }
                let p: Presence = parse(p)?;
                same(s, p.camera.canvas)?;
                let active_layer = p.active_layer.unwrap_or(active(s)?.viewer.active_layer);
                if usize::from(active_layer) >= photocraft_scene::LAYER_COUNT {
                    return Err(error("Presence active layer must be between 0 and 7"));
                }
                photocraft_scene::coordinates::validate_camera(&p.camera).map_err(error)?;
                if p.preview.iter().flatten().any(|n| !n.is_finite() || n.abs() > 8192.) {
                    return Err(error("Invalid presence sample"));
                }
                if let Some(cursor) = p.cursor {
                    photocraft_scene::coordinates::validate_point(cursor).map_err(error)?;
                }
                if let Some(style) = &p.stroke {
                    let points = if p.preview.is_empty() { vec![[0., 0.]] } else { p.preview.clone() };
                    let samples = if p.preview.is_empty() {
                        style.samples.as_ref().map(|_| vec![photocraft_scene::brush::StrokeSample::default()])
                    } else {
                        style.samples.clone()
                    };
                    let stroke = Stroke {
                        id: style.id,
                        canvas: p.camera.canvas,
                        owner: identity(s)?.0,
                        revision: 0,
                        anchor: style.anchor,
                        points,
                        width: style.width,
                        color: style.color,
                        erase: style.erase,
                        brush: style.brush.clone(),
                        samples,
                        layer: style.layer,
                        preserve_alpha: style.preserve_alpha,
                    };
                    stroke.validate_preview().map_err(error)?;
                    if let Some(brush) = style.brush.as_deref() {
                        crate::world_brush::validate_stroke_brush_assets(brush)?;
                    }
                }
                pending(
                    s,
                    wire::Action::Presence {
                        canvas: p.camera.canvas,
                        epoch: active(s)?.info.epoch,
                        camera: p.camera,
                        preview: p.preview,
                        cursor: p.cursor,
                        stroke: p.stroke,
                        active_layer,
                    },
                )
            },
        ),
    ];
    specs.extend(navigation::specs());
    specs.extend(playback::specs());
    specs.extend(assets::specs());
    specs.extend(lifecycle::specs());
    specs.extend(stroke_copy::specs());
    specs.extend(layers::specs());
    specs
}

#[cfg(test)]
mod tests;

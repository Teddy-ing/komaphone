use super::*;

/// The open canvas context menu's rows for `ui.state`: the spelling suggestions first (type edit
/// menu over a misspelled word), then the menu's own rows.
fn context_entries(app: &PhotocraftApp, menu: &crate::canvas_tool_menu::CanvasToolMenu) -> Vec<Value> {
    use crate::canvas_tool_menu::{crop_rows, entry_enabled, rows, spelling_rows};
    let spelling = spelling_rows(menu);
    let mut entries: Vec<Value> = spelling.iter().map(|(label, id)| json!({"label": label, "id": id, "enabled": entry_enabled(app, menu, id)})).collect();
    if !spelling.is_empty() {
        entries.push(json!({"separator": true}));
    }
    entries.extend(crop_rows(menu).iter().map(|row| match row {
        Some((label, id)) => json!({"label": label, "id": id, "enabled": entry_enabled(app, menu, id)}),
        None => json!({"separator": true}),
    }));
    entries.extend(rows(menu).iter().map(|row| match row {
        Some((label, id)) => json!({"label": label, "id": id, "enabled": entry_enabled(app, menu, id)}),
        None => json!({"separator": true}),
    }));
    entries
}

/// Snapshot of everything on screen, addressable by id.
pub fn inspect(app: &PhotocraftApp, ctx: &egui::Context) -> Value {
    with_world_hash(app, ctx, true)
}

/// Frame probes may omit the full retained-history digest. This never changes
/// the scene or the default inspection response's exact canonical hash.
fn insert_party_dynamic_controls(app: &PhotocraftApp, ctx: &egui::Context, room_controls: &mut serde_json::Map<String, Value>) {
    for i in 0..photocraft_engine::party::MAX_PLAYERS {
        for id in [format!("komaphone.animation.chain.{i}"), format!("corpse.chain.{i}"), format!("gallery.chain.{i}")] {
            if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
                room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
            }
        }
    }
    if let Some(room) = app.session.rooms.status.room.as_ref() {
        for member in room.members.iter().chain(room.waiting.iter()) {
            let id = format!("komaphone.room.kick.{}", member.participant.id.as_str());
            if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
                room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
            }
        }
    }
}

fn insert_control_rect(ctx: &egui::Context, room_controls: &mut serde_json::Map<String, Value>, id: String) {
    if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
        room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
    }
}

fn insert_world_dynamic_controls(app: &PhotocraftApp, ctx: &egui::Context, room_controls: &mut serde_json::Map<String, Value>) {
    let local_profile = (!app.session.worlds.is_local()).then(|| app.session.worlds.local_account.as_ref().map(|a| a.profile)).flatten();
    for item in &app.session.worlds.items {
        let cid = item.canvas.as_str();
        for id in [
            format!("world.open.{cid}"),
            format!("world.thumbnail.{cid}"),
            format!("world.card.folder.{cid}"),
            format!("world.card.copyToLocal.{cid}.unfiled"),
            format!("world.card.copyToLocal.{cid}.newFolder"),
            format!("gallery.world.pick.{cid}"),
            format!("gallery.worldStill.pick.{cid}"),
        ] {
            insert_control_rect(ctx, room_controls, id);
        }
        if let Some(lp) = local_profile {
            for folder in app.ui.world.folders.folders_for(lp) {
                insert_control_rect(ctx, room_controls, format!("world.card.copyToLocal.{cid}.folder.{}", folder.id));
            }
        }
    }
    if let Some(profile) = app.session.worlds.active_account().map(|a| a.profile) {
        for folder in app.ui.world.folders.folders_for(profile) {
            for id in [format!("world.folder.card.{}", folder.id), format!("world.folder.tab.{}", folder.id), format!("world.folder.menu.{}", folder.id)] {
                insert_control_rect(ctx, room_controls, id);
            }
        }
    }
    for layer_id in 0..photocraft_engine::scene::shared::LAYER_COUNT {
        for suffix in ["eye", "lock", "up", "down", "select"] {
            insert_control_rect(ctx, room_controls, format!("world.layer.{layer_id}.{suffix}"));
        }
    }
    for item in &app.session.worlds.trash {
        insert_control_rect(ctx, room_controls, format!("world.undelete.{}", item.canvas.as_str()));
        insert_control_rect(ctx, room_controls, format!("world.purge.{}", item.canvas.as_str()));
    }
    if let Some(active) = &app.session.worlds.active {
        for stroke in active.canonical.strokes.keys() {
            insert_control_rect(ctx, room_controls, format!("world.stroke.copy.{}", stroke.as_str()));
        }
    }
}

pub(super) fn with_world_hash(app: &PhotocraftApp, ctx: &egui::Context, world_hash: bool) -> Value {
    let screen = ctx.content_rect();
    let mut dialogs: Vec<Value> =
        app.ui.dialogs.iter().map(|d| json!({"id": d.id, "kind": d.kind, "title": crate::dialogs::title(d), "fields": d.fields})).collect();
    if let Some((kind, fields)) = &app.ui.shell.dialog {
        dialogs.push(json!({"id": SHELL_DIALOG, "kind": kind, "title": crate::workspace_ui::title(kind), "fields": fields}));
    }
    dialogs.extend(crate::discard_ui::inspect(app));
    let mut room_controls = [
        "account.pill",
        "komaphone.account.pill",
        "account.popover.signIn",
        "account.popover.localSignIn",
        "account.modal.close",
        "account.mode.google",
        "account.mode.localSignIn",
        "account.mode.localRegister",
        "account.mode.localReset",
        "account.local.username",
        "account.local.password",
        "account.local.confirmPassword",
        "account.local.resetToken",
        "account.local.admission",
        "studio.brush.mode",
        "studio.brush.size",
        "studio.brush.opacity",
        "studio.brush.hardness",
        "studio.brush.smoothing",
        "studio.color.fg",
        "studio.color.bg",
        "studio.color.swap",
        "studio.sidebar.color",
        "studio.sidebar.swatches",
        "studio.sidebar.colorMode",
        "dock.split.0",
        "dock.split.1",
        "dock.recent.clear",
        "dock.recent.0",
        "dock.recent.1",
        "dock.recent.2",
        "dock.recent.3",
        "dock.recent.4",
        "dock.recent.5",
        "dock.recent.6",
        "dock.recent.7",
        "dock.recent.8",
        "dock.recent.9",
        "dock.recent.10",
        "dock.recent.11",
        "dock.recent.12",
        "dock.recent.13",
        "dock.recent.14",
        "dock.recent.15",
        "dock.recent.16",
        "dock.recent.17",
        "dock.recent.18",
        "dock.recent.19",
        "dock.presets.filter",
        "dock.presets.search",
        "dock.presets.search.clear",
        "dock.presets.favorite",
        "dock.presets.tagMenu",
        "dock.presets.reset",
        "dock.presets.resetAll",
        "brushPicker.reset",
        "quickWheel.panel",
        "quickWheel.slot.0",
        "quickWheel.slot.1",
        "quickWheel.slot.2",
        "quickWheel.slot.3",
        "quickWheel.slot.4",
        "quickWheel.slot.5",
        "quickWheel.slot.6",
        "quickWheel.slot.7",
        "quickWheel.recent.0",
        "quickWheel.recent.1",
        "quickWheel.recent.2",
        "quickWheel.recent.3",
        "quickWheel.recent.4",
        "quickWheel.recent.5",
        "quickWheel.size",
        "quickWheel.opacity",
        "quickWheel.allBrushes",
        "workspace.home",
        "workspace.advanced",
        "workspace.drawing",
        "home.room",
        "home.party.start",
        "home.party.open",
        "home.party.leave",
        "home.banner.signIn",
        "home.quickJoin.input",
        "home.quickJoin.submit",
        "home.localWorlds",
        "home.new",
        "home.resume",
        "home.recent.openGallery",
        "home.recent.0",
        "home.recent.1",
        "home.recent.2",
        "home.recent.3",
        "workspace.workroom",
        "workspace.saveToGallery",
        "workspace.room",
        "workspace.gallery",
        "workspace.zoom",
        "workspace.dimensions",
        "home.gallery",
        "home.worlds",
        "home.updates",
        "workspace.worlds",
        "world.home",
        "world.canvasMenu",
        "world.activeName",
        "world.localStatus",
        "world.syncPill",
        "world.sync.retry",
        "world.sync.copyRetained",
        "world.unseenBadge",
        "world.revision",
        "world.peers",
        "world.share",
        "world.return",
        "world.canvasGallery.close",
        "world.gallery.mode.local",
        "world.gallery.mode.shared",
        "world.copyToLocal.cancel",
        "world.copyToLocal.openLocal",
        "world.copyToLocal.dismiss",
        "world.folders.new",
        "world.folders.createInput",
        "world.folders.createConfirm",
        "world.folders.createCancel",
        "world.folder.tab.browse",
        "world.folder.tab.all",
        "world.folder.back",
        "world.folder.addCanvases",
        "world.folder.emptyAdd",
        "world.folder.rename",
        "world.folder.renameInput",
        "world.folder.renameSave",
        "world.folder.renameCancel",
        "world.folder.delete",
        "world.folder.deleteConfirm",
        "world.folder.deleteCancel",
        "world.canvas.folder",
        "world.canvas.copyLocalFolder",
        "world.canvas.newLocalFolderInput",
        "world.canvas.newLocalFolderConfirm",
        "komaphone.world.copyToLocal",
        "world.shareModal.close",
        "world.empty.gallery",
        "world.disconnected.signIn",
        "world.sidebar.toggle",
        "world.dock.tab.draw",
        "world.dock.tab.world",
        "world.dock.openGallery",
        "world.dock.openShare",
        "world.sidebar.signIn",
        "world.peerLabels",
        "world.hud.layer",
        "world.hud.bookmarks",
        "world.transport.pill",
        "world.transport.playPause",
        "world.transport.scrub",
        "world.transport.speed",
        "world.transport.speed.slider",
        "world.transport.markSeen",
        "world.transport.exit",
        "world.toast",
        "world.toast.dismiss",
        "world.zoom",
        "world.dimensions",
        "world.name",
        "world.rename",
        "world.source.clear",
        "world.invitation",
        "world.invitation.reveal",
        "world.invitation.preview",
        "world.invitation.copy",
        "world.invitation.copyCode",
        "world.invitation.copyLink",
        "world.invitation.accept",
        "world.invitePreview.join",
        "world.invitePreview.cancel",
        "world.section.accept",
        "world.section.people",
        "world.people.refresh",
        "world.section.review",
        "world.section.tours",
        "world.section.media",
        "world.section.export",
        "world.section.canvas",
        "world.section.restore",
        "world.restore.path",
        "komaphone.world.restore",
        "world.section.bookmarks",
        "world.section.recovery",
        "world.section.trash",
        "komaphone.world.trash",
        "komaphone.world.delete",
        "world.trashConfirm.confirm",
        "world.trashConfirm.cancel",
        "world.purgeConfirm.confirm",
        "world.purgeConfirm.cancel",
        "world.notice.dismiss",
        "komaphone.world.stroke.paste",
        "world.export.path",
        "world.export.png",
        "world.export.gif",
        "world.export.sequence",
        "world.export.archive",
        "gallery.world",
        "gallery.worldStill",
        "gallery.world.signIn",
        "gallery.world.openEmpty",
        "gallery.worldStill.openEmpty",
        "world.tool.brush",
        "world.tool.pencil",
        "world.tool.eraser",
        "world.tool.fill",
        "world.tool.line",
        "world.tool.rectangle",
        "world.tool.triangle",
        "world.tool.ellipse",
        "world.tool.eyedropper",
        "world.tool.pan",
        "world.activeLayerBadge",
        "world.hiddenLayersBadge",
        "world.section.layers",
        "world.layer.blendMode",
        "world.layer.lockAlpha",
        "world.layer.opacity",
        "world.layer.rename",
        "world.layer.rename.input",
        "world.fill.tolerance",
        "world.fill.expand",
        "world.fill.antiAlias",
        "world.fill.allLayers",
        "world.line.style",
        "world.line.style.solid",
        "world.line.style.dashed",
        "world.line.style.dotted",
        "world.line.cap.round",
        "world.line.cap.flat",
        "world.line.cap.square",
        "world.line.arrows",
        "world.line.arrowStart",
        "world.line.arrowEnd",
        "world.line.arrowWidth",
        "world.line.arrowLength",
        "world.line.arrowConcavity",
        "world.shape.mode.outline",
        "world.shape.mode.fill",
        "world.shape.style",
        "world.shape.style.solid",
        "world.shape.style.dashed",
        "world.shape.style.dotted",
        "world.shape.join.miter",
        "world.shape.join.round",
        "world.shape.join.bevel",
        "world.shape.radius",
        "world.width",
        "world.opacity",
        "world.flow",
        "world.hardness",
        "world.smoothing",
        "world.brush.preset",
        "world.brush.presets",
        "world.brush.mode",
        "world.brush.settings",
        "world.brush.lockWidth",
        "world.color",
        "world.color.bg",
        "world.color.swap",
        "world.colors.panel",
        "world.lockWidth",
        "world.drawing",
        "world.review.scrub",
        "world.review.speed",
        "world.review.loadHistory",
        "world.tour.scrub",
        "komaphone.world.create",
        "komaphone.world.list",
        "komaphone.world.rename",
        "komaphone.world.invite",
        "komaphone.world.remove",
        "komaphone.world.leave",
        "komaphone.world.home",
        "komaphone.world.undo",
        "komaphone.world.redo",
        "komaphone.world.bookmark",
        "komaphone.world.go",
        "komaphone.world.bookmark.remove",
        "komaphone.world.review.begin",
        "komaphone.world.review.beginFull",
        "komaphone.world.review.control",
        "komaphone.world.review.markSeen",
        "komaphone.world.tour.put",
        "komaphone.world.tour.play",
        "komaphone.world.tour.remove",
        "komaphone.world.tour.control",
        "komaphone.world.export",
        "komaphone.world.export.cancel",
        "komaphone.world.remix.prepare",
        "komaphone.world.remix.place",
        "komaphone.world.remix.copy",
        "komaphone.world.remix.paste",
        "komaphone.world.recovery",
        "komaphone.world.recovery.resume",
        "canvas.home",
        "canvas.return",
        "canvas.shared",
        "canvas.zoom",
        "canvas.dimensions",
        "canvas.name",
        "canvas.rename",
        "canvas.bookmarkName",
        "canvas.tool.brush",
        "canvas.tool.eraser",
        "canvas.tool.pan",
        "canvas.width",
        "canvas.lockWidth",
        "canvas.drawing",
        "canvas.retryStroke",
        "canvas.close.keep",
        "canvas.close.discard",
        "canvas.close.retry",
        "canvas.recoverStroke",
        "canvas.color",
        "canvas.flight.pause",
        "canvas.flight.resume",
        "canvas.flight.cancel",
        "komaphone.canvas.create",
        "komaphone.canvas.rename",
        "komaphone.canvas.bookmark",
        "komaphone.canvas.home",
        "komaphone.canvas.undo",
        "komaphone.canvas.redo",
        "komaphone.canvas.retry",
        "gallery.finishedMode",
        "gallery.storage",
        "gallery.storage.close",
        "gallery.storagePath",
        "gallery.restoreDestination",
        "gallery.section.saved",
        "gallery.section.completed",
        "gallery.section.temp",
        "gallery.section.trash",
        "gallery.completed.all",
        "gallery.completed.animation",
        "gallery.completed.creature",
        "gallery.rename",
        "gallery.trash",
        "gallery.saveToGallery",
        "gallery.editInWorkroom",
        "gallery.delete",
        "gallery.delete.cancel",
        "gallery.emptyTrash",
        "gallery.emptyTrash.cancel",
        "gallery.remixStill",
        "gallery.filter",
        "gallery.source",
        "gallery.continue",
        "gallery.notes",
        "gallery.gifPreview",
        "gallery.replaySpeed",
        "komaphone.gallery.import",
        "komaphone.gallery.list",
        "komaphone.gallery.update",
        "komaphone.gallery.save",
        "komaphone.gallery.openEditable",
        "komaphone.gallery.delete",
        "komaphone.gallery.emptyTrash",
        "komaphone.gallery.clearTemp",
        "komaphone.gallery.history",
        "komaphone.gallery.cancelDownload",
        "komaphone.gallery.backup",
        "komaphone.gallery.restore",
        "komaphone.gallery.download",
        "gallery.replayMode",
        "gallery.preview",
        "gallery.enlarge",
        "gallery.viewer.back",
        "gallery.viewer.preview",
        "gallery.corpse.part.full",
        "gallery.corpse.part.0",
        "gallery.corpse.part.1",
        "gallery.corpse.part.2",
        "gallery.animationPlay",
        "gallery.replayPlay",
        "gallery.replayStep",
        "gallery.frame",
        "gallery.fps",
        "gallery.loop",
        "gallery.path",
        "gallery.exportName",
        "gallery.name",
        "gallery.export.gif",
        "gallery.export.png",
        "gallery.export.sequence",
        "gallery.export.archive",
        "gallery.export.cancel",
        "gallery.export.reveal",
        "komaphone.gallery.remix",
        "komaphone.room.connect",
        "komaphone.room.create",
        "komaphone.room.invite",
        "komaphone.room.claim",
        "komaphone.room.leave",
        "komaphone.room.retry",
        "komaphone.room.retainRejected",
        "komaphone.room.dismissError",
        "komaphone.account.signIn",
        "komaphone.account.localSignIn",
        "komaphone.account.localRegister",
        "komaphone.account.localResetPassword",
        "komaphone.account.signOut",
        "komaphone.account.cancel",
        "komaphone.account.relocate",
        "komaphone.account.select",
        "komaphone.room.ready",
        "komaphone.room.start",
        "komaphone.room.openDraft",
        "komaphone.room.submit",
        "workspace.return",
        "home.removed.dismiss",
        "rooms.home",
        "rooms.workroom",
        "rooms.returnToGame",
        "rooms.join.link",
        "rooms.join.linkSubmit",
        "rooms.invite.copyLink",
        "rooms.mode.animation",
        "rooms.mode.corpse",
        "rooms.kick.confirm",
        "rooms.kick.cancel",
        "rooms.removed.dismiss",
        "party.backToRoom",
        "party.banner.onion",
        "party.banner.guide",
        "party.guide.exit",
        "party.drawer.guide.toggle",
        "party.drawer.guide.visible",
        "party.refDrawer.toggle",
        "party.refDrawer.close",
        "party.waiting.room",
        "corpse.preset.256",
        "corpse.preset.512",
        "corpse.preset.1024",
        "corpse.prevHeight.match",
        "corpse.prevHeight.dismiss",
        "reveal.home",
        "reveal.export",
        "reveal.remix",
        "reveal.openGallery",
        "reveal.mode.animation",
        "reveal.mode.timelapse",
        "reveal.mode.creature",
        "reveal.mode.partReplay",
        "reveal.partReplay.0",
        "reveal.partReplay.1",
        "reveal.partReplay.2",
        "reveal.replay.play",
        "reveal.replay.frame",
        "reveal.replay.step",
        "reveal.room",
        "reveal.returnHome",
        "komaphone.room.archive",
        "komaphone.room.next",
        "komaphone.room.resume",
        "komaphone.room.skip",
        "komaphone.room.end",
        "komaphone.room.note",
        "komaphone.animation.reference",
        "komaphone.animation.onion",
        "komaphone.animation.onionOpacity",
        "komaphone.animation.copyPrevious",
        "komaphone.animation.guideOverlay",
        "komaphone.animation.guideOpacity",
        "komaphone.animation.clearGuide",
        "studio.guide.row",
        "studio.guide.visible",
        "komaphone.animation.play",
        "komaphone.animation.loop",
        "komaphone.animation.speed",
        "komaphone.animation.frame",
        "komaphone.animation.notes",
        "corpse.reveal.head",
        "corpse.reveal.torso",
        "corpse.reveal.full",
        "corpse.reveal.stage",
        "corpse.inspect.full",
        "corpse.inspect.0",
        "corpse.inspect.1",
        "corpse.inspect.2",
        "corpse.reveal.fit",
        "corpse.reveal.zoomIn",
        "corpse.reveal.zoomOut",
        "corpse.height.handle",
        "corpse.height.input",
        "corpse.height.apply",
        "corpse.height.reset",
        "corpse.height.confirmCrop",
        "corpse.height.fitArtwork",
        "corpse.height.cancelCrop",
    ]
    .into_iter()
    .filter_map(|id| crate::komaphone_workspace::control_rect(ctx, id).map(|rect| (id.to_owned(), json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]))))
    .collect::<serde_json::Map<String, Value>>();
    insert_party_dynamic_controls(app, ctx, &mut room_controls);
    for kind in crate::theme::ThemeKind::ALL {
        let id = format!("account.theme.{}", kind.id());
        if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
            room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
        }
    }
    for preset in &app.session.tools.presets {
        let id = format!("dock.preset.{}", preset.name);
        if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
            room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
        }
    }
    for item in &app.session.gallery.items {
        for id in [format!("gallery.item.{}", item.id.as_str()), format!("gallery.item.{}.{}", item.id.as_str(), if item.draft { "draft" } else { "original" })]
        {
            if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
                room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
            }
        }
    }
    for game in &app.session.gallery.remote {
        let id = format!("gallery.remote.{}", game.game.as_str());
        if let Some(rect) = crate::komaphone_workspace::control_rect(ctx, &id) {
            room_controls.insert(id, json!([rect.min.x, rect.min.y, rect.max.x, rect.max.y]));
        }
    }
    let canvas_ids = app.session.canvases.items.iter().map(|item| format!("canvas.open.{}", item.id.as_str())).chain(
        app.session
            .canvases
            .active
            .iter()
            .flat_map(|a| a.bookmarks.iter().enumerate().flat_map(|(i, _)| [format!("canvas.bookmark.{i}.go"), format!("canvas.bookmark.{i}.play")])),
    );
    for id in canvas_ids {
        insert_control_rect(ctx, &mut room_controls, id);
    }
    insert_world_dynamic_controls(app, ctx, &mut room_controls);
    // Explicit inspection only, never the paint loop. Keep sampled metadata bounded;
    // invitation capabilities and local credential material are deliberately absent.
    let world_scene = app.session.worlds.active.as_ref().map(|active| {
        json!({
            "canvas":active.info.canvas,"revision":active.canonical.revision,
            "canonicalHash":world_hash.then(|| active.canonical.canonical_hash().ok()).flatten(),
            "hashIncluded":world_hash,"strokeCount":active.display.strokes.len(),
            "layers":active.display.layers.iter().map(|layer| json!({
                "id": layer.id,
                "name": layer.name,
                "opacity": layer.opacity,
                "locked": layer.locked,
                "blendMode": layer.blend_mode,
                "lockAlpha": layer.lock_alpha,
            })).collect::<Vec<_>>(),
            "sampleLimit":128,"strokes":active.display.strokes.values().take(128).map(|stroke|json!({
                "id":stroke.stroke.id,"owner":stroke.stroke.owner,"device":stroke.device,"samples":stroke.stroke.points.len(),
                "visible":stroke.visible,"createdRevision":stroke.created_revision,"changedRevision":stroke.changed_revision,
                "erase":stroke.stroke.erase,"provenance":stroke.provenance
            })).collect::<Vec<_>>()
        })
    });
    let mut world_ui = json!(app.ui.world);
    world_ui["mode"] = json!(app.session.worlds.mode);
    world_ui["copyToLocal"] = json!(app.session.worlds.copy_to_local);
    world_ui["frameSamples"] = json!(app.ui.world.tools.frame_samples);
    world_ui["canvasGalleryOpen"] = json!(app.ui.world.canvas_gallery_open);
    world_ui["shareModalOpen"] = json!(app.ui.world.share_modal_open);
    world_ui["rightDockVisible"] = json!(crate::komaphone_world::is_right_dock_visible(app));
    world_ui["folderCount"] = json!(app.session.worlds.active_account().map_or(0, |a| app.ui.world.folders.folders_for(a.profile).len()));
    world_ui["folderView"] = json!(match &app.ui.world.folder_ui.view {
        crate::komaphone_world::FolderView::Browse => "browse".to_owned(),
        crate::komaphone_world::FolderView::All => "all".to_owned(),
        crate::komaphone_world::FolderView::Folder(id) => format!("folder:{id}"),
    });
    #[cfg(not(target_arch = "wasm32"))]
    let world_render = json!({"render_ms":app.world_render.render_ms,"preparing":app.world_render.preparing,"rendered_revision":app.world_render.rendered_revision,"stats":app.world_render.stats});
    #[cfg(target_arch = "wasm32")]
    let world_render = Value::Null;
    json!({
        "window": {"width": screen.width(), "height": screen.height(), "pixelsPerPoint": ctx.pixels_per_point()},
        "scratch": photocraft_raster::spill::stats(),
        "memory": photocraft_raster::memory::stats(),
        "tool": app.ui.tool,
        "komaphone": app.ui.komaphone,
        "gallery": app.ui.gallery,
        "canvases": app.ui.canvas,
        "world": world_ui,
        "worldRender": world_render,
        "worldScene": world_scene,
        "canvasFrameSamples": app.ui.canvas.frame_samples,
        "rooms": app.ui.rooms,
        "roomStatus": app.session.rooms.status,
        "roomImageCache": crate::komaphone_game_view::cached_hashes(ctx),
        "roomControls": room_controls,
        "toolOptions": app.ui.tool_options,
        "perspectiveCrop": app.ui.perspective_crop,
        "strokeEditor": app.ui.stroke_editor,
        "magnetic": app.ui.magnetic,
        "textEdit": app.ui.text_edit,
        // The paragraph box's overflow flag (set by the overlay each frame): agents
        // learn the overflow without a screen; never persisted (serde skip). Gated on the
        // session: the flag is a per-frame snapshot, and an `ui.inspect` running between the
        // frame that ended the edit and the one that resets the flag would otherwise report
        // overflow beside `"textEdit": null`.
        "typeBoxOverflow": app.ui.text_edit.is_some() && app.ui.type_box_overflow,
        "typeTransform": app.ui.type_transform,
        "camTransform": app.ui.cam_transform,
        "layerMenu": app.ui.layer_menu,
        "layerPicker": app.ui.layer_picker,
        "brushModeMenu": app.ui.brush_mode_menu.map(|pos| {
            use crate::brush_mode_menu as m;
            let tool = app.ui.tool;
            let current = m::current(app, tool);
            json!({
                "pos": pos,
                "tool": tool,
                "mode": current.and_then(m::Item::label),
                "choices": m::labels(tool),
                "items": m::items(tool).into_iter().map(|i| match i.label() {
                    Some(label) => json!({"label": label, "enabled": m::enabled(app, i), "checked": Some(i) == current}),
                    None => json!({"separator": true}),
                }).collect::<Vec<_>>(),
            })
        }),
        "brushPicker": app.ui.brush_picker.map(|pos| json!({
            "pos": pos,
            // The picker's content size once its corner grip was dragged (null: the default).
            "size": app.ui.brush_picker_size,
            "list": {
                "collapsed": app.ui.brush_picker_list.collapsed,
                "filter": app.ui.brush_picker_list.filter,
                "renaming": app.ui.brush_picker_list.renaming,
                // The card's parts (`view` is the Brushes panel's listing and doesn't apply).
                "showName": app.ui.brush_picker_list.show_name,
                "showStroke": app.ui.brush_picker_list.show_stroke,
                "showTip": app.ui.brush_picker_list.show_tip,
                // The footer slider: the cards' width scale.
                "scale": app.ui.brush_picker_list.scale,
            },
        })),
        "canvasToolMenu": app.ui.canvas_tool_menu.as_ref().map(|menu| {
            json!({
                "pos": menu.pos,
                "tool": menu.tool,
                "pasteboard": menu.pasteboard,
                "guide": menu.guide,
                "crop": menu.crop.is_some(),
                "entries": context_entries(app, menu)
            })
        }),
        "panels": app.ui.panels,
        "dockTabs": app.ui.dock_tabs,
        "dock": app.ui.dock,
        "docking": app.ui.docking,
        "dockingReturns": app.ui.docking_returns,
        "dockingCollapsed": app.ui.docking_collapsed,
        "view": app.ui.view,
        "views": app.ui.views,
        "dialogs": dialogs,
        "windows": app.ui.windows,
        "theme": app.ui.theme,
        "status": app.ui.status,
        "statusError": app.ui.status_error,
        "notices": app.ui.notices,
        "updatesOpen": app.ui.updates_open,
        "updates": {"supported": app.session.updates.check.is_some(), "currentVersion": photocraft_engine::build_info::VERSION, "result": app.session.updates.status},
        "gpuFallbackNotice": app.ui.gpu_fallback_notice,
        "kysOffer": app.ui.kys_offer,
        "frame": app.frame,
        "session": photocraft_engine::inspect::session(&app.session),
        "document": app.session.active().map(photocraft_engine::inspect::document),
        "perf": {
            "fps": app.fps,
            "timings": app.perf,
            "strokeTrace": app.stroke_trace.last,
            "renderPath": crate::render_path::inspect(app),
            "slowFrames": app.slow_frames,
        },
        "brush": {"size": app.session.tools.brush.size, "hardness": app.session.tools.brush.hardness, "opacity": app.session.tools.brush.opacity},
        "distort": app.distort.describe(),
        "jobs": crate::jobs_ui::inspect(app),
        "histogram": crate::histogram_panel::inspect(app),
        "cameraRaw": app.camera_raw.as_ref().map(|d| d.describe(&app.ui.camera_raw_scope, &app.ui.camera_raw_preview)),
    })
}

pub fn save_screenshot(app: &mut PhotocraftApp, image: &egui::ColorImage, path: Option<&str>) -> Value {
    let [w, h] = image.size;
    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    save_screenshot_rgba(app, w, h, &rgba, path)
}

/// Encode already-flattened RGBA pixels. The capture lifecycle uses this after dropping the
/// retained [`egui::ColorImage`], so the encoder's input copy and the retained image do not
/// overlap in memory (see `PhotocraftApp::finish_captures`).
pub fn save_screenshot_rgba(app: &mut PhotocraftApp, w: usize, h: usize, rgba: &[u8], path: Option<&str>) -> Value {
    let png = match app.services.encode_png.as_ref() {
        Some(enc) => enc(w as u32, h as u32, rgba),
        None => Err("no PNG encoder configured".into()),
    };
    let Some(path) = path else {
        return match png {
            Ok(bytes) => json!({
                "ok": true,
                "result": {
                    "base64": base64::engine::general_purpose::STANDARD.encode(bytes),
                    "mime": "image/png",
                    "width": w,
                    "height": h,
                }
            }),
            Err(error) => json!({"ok": false, "error": error}),
        };
    };
    let result = png.and_then(|bytes| match app.services.automation_write.as_mut() {
        Some(write) => write(path, &bytes),
        None => Err("automation write authority is not configured".into()),
    });
    match result {
        Ok(()) => json!({"ok": true, "result": {"path": path, "width": w, "height": h}}),
        Err(e) => json!({"ok": false, "error": e}),
    }
}

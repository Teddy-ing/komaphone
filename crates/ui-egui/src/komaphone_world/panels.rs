use super::{PhotocraftApp, Tokens, TourStop, Value, button, json, remember, reviewing, run, scene};

/// Only materialize controls for visible rows; collection limits are not paint budgets.
pub(super) fn list_rows(ui: &mut egui::Ui, id: &'static str, lines: usize, count: usize, mut row: impl FnMut(&mut egui::Ui, usize)) {
    if count == 0 {
        return;
    }
    let line = (ui.text_style_height(&egui::TextStyle::Body) + 5.0).max(18.0);
    let height = line * lines as f32 + ui.spacing().item_spacing.y * lines.saturating_sub(1) as f32;
    egui::ScrollArea::vertical().id_salt(id).max_height(240.0).auto_shrink([false, true]).show_rows(ui, height, count, |ui, range| {
        let row_width = (ui.available_width() - 8.0).max(1.0);
        for index in range {
            ui.push_id(index, |ui| {
                ui.allocate_ui(egui::vec2(row_width, height), |ui| {
                    ui.set_min_height(height);
                    row(ui, index);
                });
            });
        }
    });
}

pub(super) fn sidebar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    if app.ui.world.sidebar_collapsed {
        egui::Panel::left("world-sidebar-collapsed")
            .exact_size(32.0)
            .frame(egui::Frame::NONE.fill(tokens.card).inner_margin(egui::Margin::symmetric(4, 8)))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    let resp = crate::icons::button_with_icon_size(ui, "chevron-right", 24.0, 14.0, false, "Expand sidebar");
                    remember(ui, "world.sidebar.toggle", &resp);
                    if resp.clicked() {
                        app.ui.world.sidebar_collapsed = false;
                    }
                });
            });
        return;
    }
    egui::Panel::left("world-sidebar").exact_size(260.0).frame(egui::Frame::NONE.fill(tokens.card).inner_margin(8)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let resp = crate::icons::button_with_icon_size(ui, "chevron-left", 24.0, 14.0, false, "Collapse sidebar");
                remember(ui, "world.sidebar.toggle", &resp);
                if resp.clicked() {
                    app.ui.world.sidebar_collapsed = true;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new("Your shared canvases").heading()).truncate().selectable(false));
                });
            });
        });
        ui.add_space(2.0);
        egui::ScrollArea::vertical().id_salt("world-sidebar-scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            let idle = !app.ui.world.has_stranded_draft();
            if !app.session.worlds.connected() {
                let width = ui.available_width().max(120.0);
                let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
                ui.add_space(4.0);
                ui.add(egui::Label::new(egui::RichText::new("Sign in to see your shared canvases.").color(tokens.text_dim)).wrap().selectable(false));
                ui.add_space(6.0);
                let sign_in_resp = ui.add(
                    egui::Button::new(egui::RichText::new("Sign in with Google").color(tokens.primary_text).strong())
                        .fill(tokens.primary_bg)
                        .stroke(egui::Stroke::new(1.0, primary_stroke))
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(width, 30.0)),
                );
                remember(ui, "world.sidebar.signIn", &sign_in_resp);
                if sign_in_resp.clicked() {
                    crate::komaphone_account::open_sign_in_gate(app, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases), None);
                }
                ui.add_space(4.0);
                let local_resp = ui.add_enabled(
                    idle,
                    egui::Button::new(egui::RichText::new("Local Infinite Canvases").color(tokens.text))
                        .fill(tokens.field)
                        .stroke(egui::Stroke::new(1.0, tokens.field_border))
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(width, 28.0)),
                );
                remember(ui, "world.sidebar.localCanvases", &local_resp);
                if local_resp.clicked() && !app.ui.world.unfinished() {
                    app.ui.world.open = false;
                    crate::komaphone_canvas::open(app);
                }
                return;
            }
            if app.session.worlds.active.is_some() {
                super::layers_panel::show(app, ui, idle);
                ui.separator();
            }
            ui.horizontal(|ui| {
                let label = ui.add(egui::Label::new(egui::RichText::new("New").size(12.0)).selectable(false));
                let response = ui
                    .add(egui::TextEdit::singleline(&mut app.ui.world.name).desired_width(ui.available_width().max(120.0)).hint_text("New canvas name"))
                    .labelled_by(label.id);
                remember(ui, "world.name", &response);
            });
            ui.horizontal(|ui| {
                let create = ui.add_enabled(idle, egui::Button::new("Create canvas"));
                remember(ui, "komaphone.world.create", &create);
                if create.clicked() {
                    app.ui.world.message = None;
                    match app.run("komaphone.world.create", json!({"name":app.ui.world.name})) {
                        Ok(out) => {
                            app.ui.world.pending_create_canvas = out.get("canvas").and_then(|v| v.as_str()).and_then(|s| scene::CanvasId::new(s).ok());
                        }
                        Err(e) => app.ui.world.message = Some(e.to_string()),
                    }
                }
                button(app, ui, "Refresh", "komaphone.world.list", json!({}), idle);
            });
            let section = ui.collapsing("Restore an archive", |ui| restore_archive(app, ui, idle));
            remember(ui, "world.section.restore", &section.header_response);
            list_rows(ui, "world-canvas-list", 2, app.session.worlds.items.len(), |ui, index| {
                let Some(item) = app.session.worlds.items.get(index) else { return };
                let (canvas, name, owner, revision) = (item.canvas, item.name.clone(), item.owner, item.revision);
                ui.horizontal(|ui| {
                    super::thumbnails::show(app, ui, canvas);
                    ui.vertical(|ui| {
                        let response =
                            ui.add_enabled(idle, egui::Button::new(&name).selected(app.ui.world.selected == Some(canvas)).truncate()).on_hover_text(&name);
                        remember(ui, &format!("world.open.{}", canvas.as_str()), &response);
                        if response.clicked() && !app.ui.world.unfinished() {
                            run(app, "komaphone.world.open", json!({"canvas":canvas}));
                        }
                        let owner =
                            if app.session.worlds.account.as_ref().is_some_and(|account| account.profile == owner) { "You" } else { display_name(app, owner) };
                        let active_match = app.session.worlds.active.as_ref().filter(|active| active.info.canvas == canvas);
                        let pending = active_match.map_or(0, |active| active.pending);
                        let sub_status = if pending > 0 {
                            format!("{owner} · {pending} waiting to sync")
                        } else if let Some(active) = active_match
                            && revision > active.info.revision
                        {
                            format!("{owner} · syncing updates ({} → {revision})…", active.info.revision)
                        } else {
                            format!("{owner} · saved revision {revision}")
                        };
                        ui.small(sub_status);
                    });
                });
            });
            let section = ui.collapsing("Trash", |ui| {
                button(app, ui, "Refresh Trash", "komaphone.world.trash", json!({}), idle);
                ui.small("Only owners can restore deleted canvases. Restoration brings back their artwork and previous members.");
                list_rows(ui, "world-trash-list", 3, app.session.worlds.trash.len(), |ui, index| {
                    let Some(item) = app.session.worlds.trash.get(index) else { return };
                    let (canvas, epoch, deleted_at_ms) = (item.canvas, item.owner_epoch, item.deleted_at_ms);
                    ui.label(&item.name);
                    let deleted = crate::komaphone_time::format_unix_ms(deleted_at_ms);
                    let time_resp = ui.small(format!("Deleted {}", deleted.display));
                    if let Some(tooltip) = &deleted.tooltip {
                        time_resp.on_hover_text(tooltip);
                    }
                    let response = ui.add_enabled(idle, egui::Button::new("Restore canvas and members"));
                    remember(ui, &format!("world.undelete.{}", canvas.as_str()), &response);
                    if response.clicked() && !app.ui.world.unfinished() {
                        run(app, "komaphone.world.undelete", json!({"canvas":canvas,"expected_epoch":epoch}));
                    }
                });
            });
            remember(ui, "world.section.trash", &section.header_response);
            let section = ui.collapsing("Accept an invitation", |ui| {
                ui.add(egui::Label::new("Paste an invite code (ABCD-EFGH), komaphone:// link, or full JSON.").selectable(false));
                let response = ui.add(
                    egui::TextEdit::multiline(&mut app.ui.world.accept_code).desired_rows(2).char_limit(3072).hint_text("ABCD-EFGH or komaphone://join/…"),
                );
                remember(ui, "world.invitation", &response);
                ui.horizontal(|ui| {
                    let preview_btn = ui.add_enabled(idle, egui::Button::new("Preview"));
                    remember(ui, "world.invitation.preview", &preview_btn);
                    if preview_btn.clicked() && !app.ui.world.unfinished() {
                        app.ui.world.message = None;
                        let trimmed = app.ui.world.accept_code.trim();
                        if trimmed.is_empty() {
                            app.ui.world.message = Some("Enter an invite code or komaphone:// link.".into());
                        } else if crate::file_open::is_komaphone_uri(trimmed) {
                            match crate::file_open::parse_komaphone_join_uri(trimmed) {
                                Ok(join) => {
                                    app.ui.world.pending_invite_endpoint = join.endpoint;
                                    run(app, "komaphone.world.previewInvite", json!({"code_or_token": join.code_or_token}));
                                }
                                Err(err) => app.ui.world.message = Some(err),
                            }
                        } else if trimmed.len() <= 3072 {
                            run(app, "komaphone.world.previewInvite", json!({"code_or_token": trimmed}));
                        } else {
                            app.ui.world.message = Some("Invitation is too long".into());
                        }
                    }
                    let response = ui.add_enabled(idle, egui::Button::new("Accept"));
                    remember(ui, "world.invitation.accept", &response);
                    if response.clicked() && !app.ui.world.unfinished() {
                        app.ui.world.message = None;
                        let trimmed = app.ui.world.accept_code.trim();
                        if trimmed.len() > 3072 {
                            app.ui.world.message = Some("Invitation is too long".into());
                        } else if trimmed.starts_with('{') {
                            match serde_json::from_str::<Value>(trimmed) {
                                Ok(value) => {
                                    run(app, "komaphone.world.accept", value);
                                }
                                Err(_) => app.ui.world.message = Some("Paste the complete invitation code.".into()),
                            }
                        } else if crate::file_open::is_komaphone_uri(trimmed) {
                            match crate::file_open::parse_komaphone_join_uri(trimmed) {
                                Ok(join) => {
                                    app.ui.world.pending_invite_endpoint = join.endpoint;
                                    run(app, "komaphone.world.previewInvite", json!({"code_or_token": join.code_or_token}));
                                }
                                Err(err) => app.ui.world.message = Some(err),
                            }
                        } else if !trimmed.is_empty() {
                            run(app, "komaphone.world.previewInvite", json!({"code_or_token": trimmed}));
                        } else {
                            app.ui.world.message = Some("Paste the complete invitation code.".into());
                        }
                    }
                });
            });
            remember(ui, "world.section.accept", &section.header_response);
            let section = ui.collapsing("Saved edits needing review", |ui| {
                button(app, ui, "Load saved edits", "komaphone.world.recovery", json!({}), idle);
                ui.small("Conflicting or revoked edits remain saved on this account. Continuing new edits keeps these originals unchanged.");
                for item in &app.session.worlds.recovery {
                    ui.label(format!("{} · canvas {}", item.reason, item.operation.canvas.as_str().get(..8).unwrap_or_default()));
                    if ui.button("Copy this retained edit").clicked()
                        && let Ok(value) = serde_json::to_string(item)
                    {
                        ui.ctx().copy_text(value);
                    }
                }
                if let Some(after) = app.session.worlds.recovery_next {
                    button(app, ui, "Next saved edits", "komaphone.world.recovery", json!({"after":after}), idle);
                }
                if let Some(canvas) = app.session.worlds.active.as_ref().map(|a| a.info.canvas)
                    && app.session.worlds.recovery.iter().any(|r| r.operation.canvas == canvas && r.reason == "Conflict")
                {
                    button(app, ui, "Keep originals and continue new edits", "komaphone.world.recovery.resume", json!({"canvas":canvas}), idle);
                }
            });
            remember(ui, "world.section.recovery", &section.header_response);
            let Some(active) = app.session.worlds.active.as_ref() else { return };
            let canvas = active.info.canvas;
            let owner = app.session.worlds.account.as_ref().is_some_and(|a| a.profile == active.info.owner);
            let epoch = active.info.epoch;
            let bookmarks = active.viewer.bookmarks.clone();
            ui.separator();
            ui.heading("Canvas");
            if app.session.worlds.active.as_ref().is_some_and(|active| active.canonical.import_origin.is_some()) {
                ui.small("Restored from an archive. Historical credits are recorded from that file.");
            }
            let label = ui.label("Canvas name");
            ui.text_edit_singleline(&mut app.ui.world.rename).labelled_by(label.id);
            button(app, ui, "Rename", "komaphone.world.rename", json!({"canvas":canvas,"name":app.ui.world.rename}), idle && owner);
            if owner {
                // `komaphone.world.delete` refuses while requests/edits are pending;
                // keeping the button visually enabled avoids blinking on every stroke ACK.
                button(app, ui, "Move canvas to Trash", "komaphone.world.delete", json!({"canvas":canvas,"expected_epoch":epoch}), idle);
            }
            let section = ui.collapsing("People and invitations", |ui| members(app, ui, idle, owner));
            remember(ui, "world.section.people", &section.header_response);
            let section = ui.collapsing("Bookmarks", |ui| {
                let label = ui.add(egui::Label::new("Bookmark name").selectable(false));
                ui.text_edit_singleline(&mut app.ui.world.bookmark).labelled_by(label.id);
                button(app, ui, "Save this view", "komaphone.world.bookmark", json!({"name":app.ui.world.bookmark}), idle);
                list_rows(ui, "world-bookmarks-list", 2, bookmarks.len(), |ui, index| {
                    let Some(bookmark) = bookmarks.get(index) else { return };
                    ui.horizontal(|ui| {
                        button(app, ui, &bookmark.name, "komaphone.world.go", json!({"name":bookmark.name}), idle);
                    });
                    ui.horizontal(|ui| {
                        button(app, ui, "Auto zoom", "komaphone.world.go", json!({"name":bookmark.name,"animate":true}), idle);
                        button(app, ui, "Remove", "komaphone.world.bookmark.remove", json!({"name":bookmark.name}), idle);
                    });
                });
                if let Some(flight) = app.session.worlds.flight.clone() {
                    ui.horizontal(|ui| {
                        button(
                            app,
                            ui,
                            if flight.paused { "Resume" } else { "Pause" },
                            "komaphone.world.flight",
                            json!({"state":if flight.paused{"resume"}else{"pause"}}),
                            idle,
                        );
                        button(app, ui, "Cancel", "komaphone.world.flight", json!({"state":"cancel"}), idle);
                    });
                }
            });
            remember(ui, "world.section.bookmarks", &section.header_response);
            let section = ui.collapsing("Since your last review", |ui| review(app, ui, idle));
            remember(ui, "world.section.review", &section.header_response);
            let section = ui.collapsing("Tours", |ui| tours(app, ui, idle));
            remember(ui, "world.section.tours", &section.header_response);
            let section = ui.collapsing("Export and remix", |ui| media(app, ui, idle));
            remember(ui, "world.section.media", &section.header_response);
        });
    });
}
fn person_index(people: &[scene::world_protocol::Person], profile: scene::OwnerId) -> Option<usize> {
    // The engine validates strictly ordered profile pages before adding them.
    people.binary_search_by_key(&profile, |person| person.profile).ok()
}
pub(super) fn display_name(app: &PhotocraftApp, profile: scene::OwnerId) -> &str {
    person_index(&app.session.worlds.people, profile)
        .and_then(|index| app.session.worlds.people.get(index))
        .map_or("Member", |person| person.display_name.as_str())
}
pub(super) fn credit_name(app: &PhotocraftApp, profile: scene::OwnerId) -> String {
    if let Some(origin) = app.session.worlds.active.as_ref().and_then(|active| active.canonical.import_origin.as_ref())
        && let Some(original) = origin.original_author(profile)
    {
        if origin.actors.iter().filter(|actor| actor.original == original).count() > 1 {
            return format!("Archive author {} · {}", original.as_str().get(..8).unwrap_or_default(), profile.as_str().get(..8).unwrap_or_default());
        }
        return format!("Archive author {}", original.as_str().get(..8).unwrap_or_default());
    }
    display_name(app, profile).to_owned()
}
fn directory_index(row: usize, excluded: Option<usize>) -> usize {
    row.saturating_add(usize::from(excluded.is_some_and(|index| row >= index)))
}
pub(crate) fn member_locate_camera(app: &PhotocraftApp, profile: scene::OwnerId) -> Option<scene::Camera> {
    let local_device = app.session.worlds.account.as_ref().map(|account| account.device);
    app.session.worlds.peers.iter().find(|p| p.profile == profile && local_device != Some(p.device)).map(|p| p.camera.clone())
}

#[cfg(test)]
pub(super) fn members_for_test(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, owner: bool) {
    members(app, ui, idle, owner);
}

fn members(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, owner: bool) {
    let refresh = ui.button("Refresh people and members");
    remember(ui, "world.people.refresh", &refresh);
    if refresh.clicked() {
        run(app, "komaphone.world.people", json!({}));
        run(app, "komaphone.world.members", json!({}));
    }
    list_rows(ui, "world-member-list", 1, app.session.worlds.members.len(), |ui, index| {
        let Some(member) = app.session.worlds.members.get(index) else { return };
        let (profile, is_owner) = (member.profile, member.owner);
        let peer_cam = member_locate_camera(app, profile);
        let name = display_name(app, profile).to_owned();
        let full_label = if is_owner { format!("{name} · owner") } else { name.clone() };
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if owner && !is_owner {
                button(app, ui, "Remove", "komaphone.world.remove", json!({"member":profile}), idle);
            }
            if let Some(camera) = peer_cam {
                let loc = ui.small_button("Locate").on_hover_text("Fly to collaborator view");
                let id_str = json!(profile);
                remember(ui, &format!("world.member.locate.{}", id_str.as_str().unwrap_or("member")), &loc);
                if loc.clicked() {
                    super::fly_to_peer_camera(app, &camera);
                }
            }
            if is_owner {
                ui.add(egui::Label::new("· owner").selectable(false));
            }
            let remaining = ui.available_width().max(1.0);
            let row_h = ui.spacing().interact_size.y;
            ui.allocate_ui_with_layout(egui::vec2(remaining, row_h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let label_resp = ui.add(egui::Label::new(name).truncate().selectable(false)).on_hover_text(&full_label);
                remember(ui, &format!("world.member.name.{}", profile.as_str()), &label_resp);
            });
        });
    });
    if owner {
        let selected = app.ui.world.invite_to.map_or("Choose a person", |id| display_name(app, id)).to_owned();
        craft_ui::ComboBox::from_id_salt("world-invite-person").selected_text(selected).show_ui(ui, |ui| {
            let excluded = app.session.worlds.account.as_ref().and_then(|account| person_index(&app.session.worlds.people, account.profile));
            let count = app.session.worlds.people.len().saturating_sub(usize::from(excluded.is_some()));
            list_rows(ui, "world-invite-people", 1, count, |ui, row| {
                if let Some(person) = app.session.worlds.people.get(directory_index(row, excluded)) {
                    ui.selectable_value(&mut app.ui.world.invite_to, Some(person.profile), &person.display_name);
                }
            });
        });
        if let Some(recipient) = app.ui.world.invite_to {
            button(app, ui, "Create invitation", "komaphone.world.invite", json!({"recipient":recipient}), idle);
        }
        if let Some(invitation) = &app.session.worlds.invitation {
            ui.add(egui::Label::new("This invitation is for the selected person. Share the code or link with them.").selectable(false));
            let short_code = invitation.get("short_code").and_then(|v| v.as_str()).map(format_short_invite_code);
            if let Some(code) = &short_code {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(egui::RichText::new(code).monospace().strong()).selectable(true));
                    let copy_code = ui.button("Copy code");
                    remember(ui, "world.invitation.copyCode", &copy_code);
                    if copy_code.clicked() {
                        ui.ctx().copy_text(code.clone());
                    }
                    let join_link = build_komaphone_join_link(code, app.session.worlds.account.as_ref().map(|a| a.endpoint.as_str()));
                    let copy_link = ui.button("Copy link");
                    remember(ui, "world.invitation.copyLink", &copy_link);
                    if copy_link.clicked() {
                        ui.ctx().copy_text(join_link);
                    }
                });
            }
            let response = ui.button("Copy invitation");
            remember(ui, "world.invitation.copy", &response);
            if response.clicked() {
                ui.ctx().copy_text(invitation.to_string());
            }
        }
    } else {
        button(app, ui, "Leave canvas", "komaphone.world.leave", json!({}), idle);
    }
}
fn review(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let Some(review) = active.viewer.review.clone() else { return };
    let available = active.canonical.revision;
    ui.label(format!("First-visit baseline: revision {}", review.baseline_revision));
    ui.label(format!("{} changes since your last review", available.saturating_sub(review.reviewed_revision)));
    if let Some(interval) = review.interval {
        let mut speed = interval.speed;
        let response = ui.add(egui::Slider::new(&mut speed, 0.25..=8.0).logarithmic(true).text("Playback speed"));
        remember(ui, "world.review.speed", &response);
        if response.changed() {
            run(app, "komaphone.world.review.control", json!({"state":if interval.playing{"play"}else{"pause"},"speed":speed}));
        }
        let mut position = interval.position;
        let response = ui.add(egui::Slider::new(&mut position, interval.start_exclusive..=interval.end_inclusive).text("Revision"));
        remember(ui, "world.review.scrub", &response);
        if response.changed() {
            run(app, "komaphone.world.review.scrub", json!({"revision":position}));
        }
        ui.horizontal(|ui| {
            button(
                app,
                ui,
                if interval.playing { "Pause" } else { "Play" },
                "komaphone.world.review.control",
                json!({"state":if interval.playing{"pause"}else{"play"}}),
                idle,
            );
            button(app, ui, "Exit review", "komaphone.world.review.control", json!({"state":"cancel"}), idle);
        });
        button(app, ui, "Mark these changes seen", "komaphone.world.review.markSeen", json!({}), idle);
        ui.small("New changes arriving during playback stay unseen. Drawing resumes after you exit review.");
        super::review::show(app, ui, &interval);
    } else {
        button(app, ui, "Review changes", "komaphone.world.review.begin", json!({}), idle);
    }
}
fn tours(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let camera = active.viewer.camera.clone();
    let world = active.display.clone();
    let tours = world.tours.values().collect::<Vec<_>>();
    let label = ui.label("Tour name");
    ui.text_edit_singleline(&mut app.ui.world.tour_name).labelled_by(label.id);
    if ui.add_enabled(idle && app.ui.world.tour_stops.len() < 128, egui::Button::new("Add this view as a stop")).clicked() && !app.ui.world.unfinished() {
        let travel_ms = if app.ui.world.tour_stops.is_empty() { 0 } else { 1500 };
        app.ui.world.tour_stops.push(TourStop { camera, travel_ms, pause_ms: 1000, target: None });
    }
    ui.label(format!("{} draft stops", app.ui.world.tour_stops.len()));
    let mut remove = None;
    let mut reorder = None;
    for (index, stop) in app.ui.world.tour_stops.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.label(format!("Stop {}", index + 1));
            ui.horizontal(|ui| {
                ui.label("Travel ms");
                ui.add_enabled(index > 0, egui::DragValue::new(&mut stop.travel_ms).range(0..=120_000));
                ui.label("Pause ms");
                ui.add(egui::DragValue::new(&mut stop.pause_ms).range(0..=120_000));
                if ui.small_button("Remove").clicked() {
                    remove = Some(index);
                }
                if index > 0 && ui.small_button("Move up").clicked() {
                    reorder = Some((index, index - 1));
                }
            });
        });
    }
    if let Some((from, to)) = reorder
        && from < app.ui.world.tour_stops.len()
        && to < app.ui.world.tour_stops.len()
    {
        app.ui.world.tour_stops.swap(from, to);
        if let Some(first) = app.ui.world.tour_stops.first_mut() {
            first.travel_ms = 0;
        }
    }
    if let Some(index) = remove {
        app.ui.world.tour_stops.remove(index);
        if let Some(first) = app.ui.world.tour_stops.first_mut() {
            first.travel_ms = 0;
        }
    }
    let response =
        ui.add_enabled(idle && !app.ui.world.tour_stops.is_empty() && app.session.is_enabled("komaphone.world.tour.put"), egui::Button::new("Save tour"));
    remember(ui, "komaphone.world.tour.put", &response);
    if response.clicked() && !app.ui.world.unfinished() {
        let mut params = json!({"name":app.ui.world.tour_name,"stops":app.ui.world.tour_stops});
        if let Some((id, revision)) = app.ui.world.tour_edit {
            params["id"] = json!(id);
            params["expected_revision"] = json!(revision);
        }
        run(app, "komaphone.world.tour.put", params);
    }
    if ui.button("Start a new tour").clicked() {
        app.ui.world.tour_edit = None;
        app.ui.world.tour_stops.clear();
    }
    list_rows(ui, "world-tour-list", 3, tours.len(), |ui, index| {
        let Some(tour) = tours.get(index) else { return };
        ui.push_id(tour.id.as_str(), |ui| {
            ui.add(egui::Label::new(&tour.name).truncate()).on_hover_text(&tour.name);
            ui.horizontal(|ui| {
                button(app, ui, "Play", "komaphone.world.tour.play", json!({"id":tour.id}), idle);
                if ui.button("Edit stops").clicked() {
                    app.ui.world.tour_name = tour.name.clone();
                    app.ui.world.tour_stops = tour.stops.clone();
                    app.ui.world.tour_edit = Some((tour.id, tour.revision));
                }
                button(app, ui, "Remove", "komaphone.world.tour.remove", json!({"id":tour.id}), idle);
            });
            if tour.missing_stops(&world).is_ok_and(|missing| !missing.is_empty()) {
                ui.horizontal(|ui| {
                    ui.small("Missing stop").on_hover_text("A tour destination is missing. Keep the route, or explicitly remove missing stops.");
                    button(app, ui, "Skip missing stops", "komaphone.world.tour.skipMissing", json!({"id":tour.id,"expected_revision":tour.revision}), idle);
                });
            }
        });
    });
    if let Some(playback) = app.session.worlds.tour_playback.clone() {
        if let Some(duration) = world.tours.get(&playback.tour).and_then(|tour| tour.duration_ms().ok()) {
            let mut elapsed = playback.elapsed_ms;
            let response = ui.add(egui::Slider::new(&mut elapsed, 0..=duration).text("Tour ms"));
            remember(ui, "world.tour.scrub", &response);
            if response.changed() {
                run(app, "komaphone.world.tour.control", json!({"state":"pause","elapsed_ms":elapsed}));
            }
        }
        ui.horizontal(|ui| {
            button(
                app,
                ui,
                if playback.playing { "Pause" } else { "Resume" },
                "komaphone.world.tour.control",
                json!({"state":if playback.playing{"pause"}else{"resume"}}),
                idle,
            );
            button(app, ui, "Cancel", "komaphone.world.tour.control", json!({"state":"cancel"}), idle);
        });
    }
}
fn restore_archive(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    ui.label("Create a private canvas from a saved archive folder.");
    let label = ui.label("Archive folder");
    let response = ui.text_edit_singleline(&mut app.ui.world.export_path).labelled_by(label.id);
    remember(ui, "world.restore.path", &response);
    let busy = app.session.worlds.assets.export.as_ref().is_some_and(|status| status.busy);
    let ready = idle && !busy && !app.ui.world.export_path.trim().is_empty();
    button(app, ui, "Restore as a new private canvas", "komaphone.world.restore", json!({"path":app.ui.world.export_path}), ready);
    ui.small("The original stays unchanged. Historical credits come from the archive; invitations and account access are not transferred.");
    if let Some(status) = &app.session.worlds.assets.export {
        ui.label(&status.message);
        if status.total > 0 {
            ui.add(egui::ProgressBar::new(status.completed as f32 / status.total as f32));
        }
    }
    if busy {
        button(app, ui, "Cancel", "komaphone.world.export.cancel", json!({}), true);
    }
    if let Some(error) = &app.session.worlds.assets.error {
        ui.colored_label(Tokens::get(ui.ctx()).danger, error);
    }
}
fn media(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    ui.label("PNG captures this view. Tours and archives use the latest synced revision.");
    let label = ui.label("Output path");
    let response = ui.text_edit_singleline(&mut app.ui.world.export_path).labelled_by(label.id);
    remember(ui, "world.export.path", &response);
    ui.horizontal(|ui| {
        ui.label("Size");
        ui.add(egui::DragValue::new(&mut app.ui.world.export_width).range(1..=2048));
        ui.add(egui::DragValue::new(&mut app.ui.world.export_height).range(1..=2048));
    });
    ui.horizontal(|ui| {
        ui.label("Frames / sec");
        ui.add(egui::DragValue::new(&mut app.ui.world.export_fps).range(1..=24));
    });
    let world = app.session.worlds.active.as_ref().map(|active| active.canonical.clone());
    let routes = world.as_ref().map(|world| world.tours.values().collect::<Vec<_>>()).unwrap_or_default();
    let selected = routes.iter().find(|t| Some(t.id) == app.ui.world.export_tour).map_or("Choose a saved tour", |t| t.name.as_str());
    craft_ui::ComboBox::from_id_salt("world-export-tour").selected_text(selected).show_ui(ui, |ui| {
        list_rows(ui, "world-export-tour-list", 1, routes.len(), |ui, index| {
            if let Some(route) = routes.get(index) {
                ui.selectable_value(&mut app.ui.world.export_tour, Some(route.id), &route.name);
            }
        });
    });
    let busy = app.session.worlds.assets.export.as_ref().is_some_and(|status| status.busy);
    let ready = idle && !busy && !app.ui.world.export_path.trim().is_empty();
    ui.horizontal_wrapped(|ui| {
        for (label, format) in [("PNG view", "png"), ("Tour GIF", "gif"), ("Tour PNG frames", "sequence"), ("Editable archive", "archive")] {
            let mut params = json!({"format":format,"path":app.ui.world.export_path});
            if format != "archive" {
                params["width"] = json!(app.ui.world.export_width);
                params["height"] = json!(app.ui.world.export_height);
            }
            if format == "png" {
                params["elapsed_ms"] = json!(ui.input(|input| (input.time.max(0.0) * 1000.0) as u64));
            }
            if matches!(format, "gif" | "sequence") {
                params["tour"] = json!(app.ui.world.export_tour);
                params["fps"] = json!(app.ui.world.export_fps);
            }
            let response = ui.add_enabled(ready && (!matches!(format, "gif" | "sequence") || app.ui.world.export_tour.is_some()), egui::Button::new(label));
            remember(ui, &format!("world.export.{format}"), &response);
            if response.clicked() && !app.ui.world.unfinished() {
                run(app, "komaphone.world.export", params);
            }
        }
    });
    if let Some(status) = &app.session.worlds.assets.export {
        ui.label(&status.message);
        if status.total > 0 {
            ui.add(egui::ProgressBar::new(status.completed as f32 / status.total as f32));
        }
    }
    if busy {
        button(app, ui, "Cancel export", "komaphone.world.export.cancel", json!({}), true);
    }
    if let Some(error) = &app.session.worlds.assets.error {
        ui.colored_label(Tokens::get(ui.ctx()).danger, error);
    }
    ui.separator();
    ui.label("Place game artwork without changing its original or credits.");
    if let Some(source) = app.ui.world.source.clone() {
        let kind = if source.frame.is_some() { "Selected still" } else { "Complete game result" };
        ui.label(kind);
        button(
            app,
            ui,
            "Prepare this source",
            "komaphone.world.remix.prepare",
            json!({"room":source.room,"game":source.game,"chain":source.chain,"frame":source.frame,"fps":source.fps,"looping":source.looping}),
            idle,
        );
    } else {
        ui.small("Open a result in Gallery and choose Place in a canvas.");
    }
    let prepared = app.session.worlds.assets.prepared().is_some();
    if prepared {
        place_button(app, ui, "Place prepared result", "komaphone.world.remix.place", idle && !reviewing(app));
    }
    if app.session.worlds.copy_source.is_some() {
        place_button(app, ui, "Paste copied media here", "komaphone.world.remix.paste", idle && !reviewing(app));
    }
    let media = world.as_ref().map(|world| world.media.values().filter(|media| media.visible).collect::<Vec<_>>()).unwrap_or_default();
    list_rows(ui, "world-media-list", 2, media.len(), |ui, index| {
        let Some(item) = media.get(index) else { return };
        ui.push_id(item.media.id.as_str(), |ui| {
            let label = format!(
                "{} · {}",
                if item.media.frames.len() > 1 { "Animation" } else { "Drawing" },
                item.media.provenance.authors.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
            );
            ui.add(egui::Label::new(&label).truncate()).on_hover_text(&label);
            button(app, ui, "Copy to another canvas", "komaphone.world.remix.copy", json!({"media":item.media.id}), idle);
        });
    });
    let strokes = world.as_ref().map(|world| world.strokes.values().filter(|stroke| stroke.visible).collect::<Vec<_>>()).unwrap_or_default();
    ui.label("Copy a stroke into your own editable layer");
    list_rows(ui, "world-stroke-copy-list", 2, strokes.len(), |ui, index| {
        let Some(source) = strokes.get(index) else { return };
        let id = source.stroke.id;
        ui.label(format!("{} · stroke {}", credit_name(app, source.stroke.owner), id.as_str().get(..8).unwrap_or_default()));
        let response = ui.add_enabled(idle, egui::Button::new("Copy stroke"));
        remember(ui, &format!("world.stroke.copy.{}", id.as_str()), &response);
        if response.clicked() && !app.ui.world.unfinished() {
            run(app, "komaphone.world.stroke.copy", json!({"stroke":id}));
        }
    });
    if app.session.worlds.stroke_copy_source.is_some() {
        paste_stroke(app, ui, idle && !reviewing(app));
    }
}
fn paste_stroke(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some((source_world, source_id, credit)) = app.session.worlds.stroke_copy_source.as_ref() else { return };
    let Some(source) = source_world.strokes.get(source_id) else { return };
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    ui.small(format!("Copied artwork by {}. Open the destination canvas and paste here.", credit.label));
    let Some(first) = source.stroke.points.first().copied() else { return };
    let (mut low, mut high) = (first, first);
    for point in &source.stroke.points {
        low[0] = low[0].min(point[0]);
        low[1] = low[1].min(point[1]);
        high[0] = high[0].max(point[0]);
        high[1] = high[1].max(point[1]);
    }
    let camera = &active.viewer.camera;
    let span = (high[0] - low[0]).max(high[1] - low[1]).max(source.stroke.width);
    let scale = (300.0 / (span * camera.zoom)).min(1_000_000.0);
    let Ok(center) = scene::coordinates::center(camera).and_then(|point| scene::coordinates::local_at(&camera.region, point)) else { return };
    let offset = [center[0] - (low[0] + high[0]) * 0.5 * scale, center[1] - (low[1] + high[1]) * 0.5 * scale];
    button(app, ui, "Paste copied stroke here", "komaphone.world.stroke.paste", json!({"anchor":camera.region,"offset":offset,"scale":scale}), idle);
}
fn place_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, command: &str, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let camera = &active.viewer.camera;
    let size = 300.0 / camera.zoom;
    let frame = if command.ends_with(".paste") {
        app.session.worlds.copy_source.as_ref().and_then(|(_, m)| m.media.frames.first())
    } else {
        app.session.worlds.assets.prepared().and_then(|m| m.frames.first())
    };
    let ratio = frame.map_or(1.0, |frame| f64::from(frame.height) / f64::from(frame.width.max(1)));
    let height = size * ratio;
    let center = scene::coordinates::center(camera).and_then(|point| scene::coordinates::local_at(&camera.region, point));
    let params = match center {
        Ok([x, y]) => json!({"anchor":camera.region,"offset":[x-size/2.0,y-height/2.0],"width":size,"height":height}),
        Err(_) => return,
    };
    button(app, ui, label, command, params, idle);
}

fn format_short_invite_code(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
    if cleaned.len() == 8 { format!("{}-{}", &cleaned[..4], &cleaned[4..]) } else { raw.trim().to_owned() }
}

fn build_komaphone_join_link(code: &str, endpoint: Option<&str>) -> String {
    let base = format!("komaphone://join/{code}");
    match endpoint.map(str::trim).filter(|e| !e.is_empty()) {
        Some(ep) => format!("{base}?endpoint={}", crate::file_open::encode_uri_component_simple(ep)),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Rect;

    #[test]
    fn archive_restore_is_visible_without_an_existing_canvas() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(photocraft_engine::worlds::Account {
            endpoint: "http://127.0.0.1:41234".into(),
            profile: scene::OwnerId::new(&"1".repeat(32)).unwrap(),
            device: scene::shared::DeviceId::new(&"2".repeat(32)).unwrap(),
        });
        let ctx = egui::Context::default();
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))), ..Default::default() }, |ui| {
                sidebar(&mut app, ui);
            })
            .textures_delta
            .clear();
        }
        assert!(app.session.worlds.active.is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.section.restore").is_some());
    }

    #[test]
    fn archive_credits_do_not_impersonate_live_directory_names() {
        use photocraft_engine::worlds::{Canvas, Viewer};
        use std::sync::Arc;
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let source = scene::shared::WorldState::new(scene::CanvasId::new(&"2".repeat(32)).unwrap(), owner, "Source".into()).unwrap();
        let canvas = scene::CanvasId::new(&"3".repeat(32)).unwrap();
        let world = Arc::new(source.import_to(canvas, owner).unwrap());
        let alias = world.import_origin.as_ref().unwrap().actors[0].imported;
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.people = vec![
            scene::world_protocol::Person { profile: owner, display_name: "Live importer".into() },
            scene::world_protocol::Person { profile: alias, display_name: "A live account with the same ID".into() },
        ];
        app.session.worlds.people.sort_by_key(|person| person.profile);
        app.session.worlds.active = Some(Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: world.import_origin.clone(),
            },
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            notice: None,
        });
        assert_eq!(credit_name(&app, alias), "Archive author 11111111");
        assert_eq!(credit_name(&app, owner), "Live importer");
    }

    #[test]
    fn large_world_directory_only_builds_visible_controls() {
        let ctx = egui::Context::default();
        let mut visited = Vec::new();
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 600.0))), ..Default::default() }, |ui| {
            visited.clear();
            list_rows(ui, "world-large-directory-test", 1, 65_536, |ui, index| {
                visited.push(index);
                ui.label(format!("Canvas {index}"));
            });
        })
        .textures_delta
        .clear();
        assert!(!visited.is_empty());
        assert!(visited.len() < 32, "Only a bounded viewport should construct controls: {}", visited.len());
        assert_eq!(visited.first(), Some(&0));
        assert!(visited.windows(2).all(|pair| pair[1] == pair[0] + 1));
    }

    #[test]
    fn ordered_people_lookup_and_invitation_rows_keep_every_other_person() {
        let mut people = (1..=1000)
            .map(|number| scene::world_protocol::Person {
                profile: scene::OwnerId::new(&format!("{number:032x}")).unwrap(),
                display_name: format!("Person {number}"),
            })
            .collect::<Vec<_>>();
        for excluded in [0, 500, 999] {
            let profile = people[excluded].profile;
            assert_eq!(person_index(&people, profile), Some(excluded));
            let rows = (0..people.len() - 1).map(|row| directory_index(row, Some(excluded))).collect::<Vec<_>>();
            assert_eq!(rows, (0..people.len()).filter(|index| *index != excluded).collect::<Vec<_>>());
        }
        let profile = people[500].profile;
        people[500].display_name = "Updated name".into();
        assert_eq!(people[person_index(&people, profile).unwrap()].display_name, "Updated name");
        assert_eq!(person_index(&people, scene::OwnerId::new(&format!("{:032x}", 1001)).unwrap()), None);
        assert_eq!(directory_index(999, None), 999);
    }
}

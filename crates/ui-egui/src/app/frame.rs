use super::{
    PhotocraftApp, analysis_ui, brush_panel, brush_picker, camera_raw_ui, canvas, dds_options_ui, dialogs, discard_ui, distort_ui, field_wheel, file_open,
    gpu_canvas, gpu_status, gradient_ui, i18n, jobs_ui, jpeg_options_ui, kys_import, last_brush, layers_panel_ui, monitor_status, native_menu, notices,
    paint_mouse, palette, panels, prefs_ui, preset_panels, rasterize_prompt, screen_picker, shape_stroke_ui, shortcuts, smart_svg_ui, targa_options_ui,
    text_field_menu, theme, tiff_options_ui, timeline_ui, titlebar, tool_cursor, tool_memory, transform_tool, type_panels_ui, type_tool, updates_ui, vector_ui,
    view_cmds, wide_angle_ui, work_area, workspace_ui,
};

impl PhotocraftApp {
    /// Wait out the rest of [`Self::min_frame_ms`] since the last frame started.
    fn cap_frame_rate(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(min) = self.min_frame_ms.filter(|m| m.is_finite() && *m > 0.0) {
            let wait = min.min(100.0) - (gpu_canvas::now_ms() - self.last_frame_start_ms);
            if wait > 0.0 {
                std::thread::sleep(std::time::Duration::from_secs_f64(wait / 1000.0));
            }
        }
        self.last_frame_start_ms = gpu_canvas::now_ms();
    }
}

impl PhotocraftApp {
    /// Schedule ONLY genuine finite Komaphone deadline/animation timers.
    /// Background workers wake the UI immediately through their installed wakeup callbacks,
    /// so settled idle Home and Shared Canvas views schedule zero unconditional timers (`0 Hz`).
    pub(crate) fn schedule_komaphone_idle_deadlines(&self, ctx: &egui::Context) {
        if self.session.local_replay_needs_dispatch() {
            ctx.request_repaint();
        }
        if self.session.canvases.flight.as_ref().is_some_and(|flight| !flight.paused) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        if let Some(remaining) = self.session.canvases.camera_save_remaining() {
            ctx.request_repaint_after(remaining);
        }
        if let Some(remaining) = self.session.worlds.thumbnails.next_debounce_remaining() {
            ctx.request_repaint_after(remaining);
        }
        if let Some(remaining) = self.session.worlds.next_peer_ttl_remaining() {
            ctx.request_repaint_after(remaining);
        }
    }

    /// Shared logic body. A wrapping host owns the final reset tail after its own work.
    pub fn logic_frame(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.ensure_session_wakeup(ctx);
        self.session.poll_local_projects();
        self.session.poll_rooms();
        if let Some(url) = self.session.rooms.take_browser_url() {
            crate::account_browser::open(self, &url);
        }
        self.session.poll_gallery();
        self.session.poll_canvases();
        self.session.poll_worlds();
        #[cfg(not(target_arch = "wasm32"))]
        crate::world_probe::drain(self, ctx);
        #[cfg(not(target_arch = "wasm32"))]
        crate::komaphone_world::prune(self, ctx);
        #[cfg(target_arch = "wasm32")]
        crate::komaphone_world::sync_account_transition(self);
        crate::komaphone_gallery::prune_textures(self, ctx);
        crate::komaphone_game_view::sync(self, ctx);
        self.schedule_komaphone_idle_deadlines(ctx);
        self.cap_frame_rate();
        i18n::set_current(i18n::Lang::from_pref(&self.session.prefs().interface.language));
        // Caps Lock state read from the OS once per frame (see `Services::caps_lock`): the canvas
        // cursor block needs it before the frame renders. `None` (Wayland/web) keeps `false`.
        self.caps_lock = self.services.caps_lock.as_mut().is_some_and(|f| f());
        tool_cursor::set_wayland(ctx, self.services.is_wayland);
        if !self.styled {
            Self::setup_context(ctx, self.ui.theme);
            self.styled = true;
        } else {
            self.fonts_ready = true;
        }
        self.frame += 1;
        let now = ctx.input(|i| i.time);
        let dt = (now - self.last_frame_time) as f32;
        self.session.tick_canvas_flight(f64::from(dt));
        if dt > 0.0 {
            self.fps = self.fps * 0.9 + (1.0 / dt).min(240.0) * 0.1;
        }
        self.last_frame_time = now;
        self.sync_views();
        crate::type_font_preview::follow_hover(self, ctx);
        self.check_gpu(ctx);
        #[cfg(all(debug_assertions, not(target_arch = "wasm32")))]
        if self.live_tokens.poll(ctx, self.ui.theme) {
            self.checker = None;
        }
        // Finish or expire outstanding captures first, so a new request admitted in this pass
        // sees their released budget.
        self.drain_captures(ctx);
        self.drain_control(ctx);
        self.cancel_stale_canvas_pass(ctx);
        native_menu::run(self, ctx);
        view_cmds::leave_full_screen_without_document(self, ctx);
        // Switching tools commits, also between the Type and Type Mask tools.
        if self.ui.text_edit.as_ref().is_some_and(|ed| !self.ui.tool.is_type() || ed.mask != self.ui.tool.is_type_mask()) {
            type_tool::commit(self);
        }
        // So does selecting another layer or document by any route (#6483).
        type_tool::end_if_left(self);
        vector_ui::finish_pen_if_left(self);
        transform_tool::end_if_left(self);
        shape_stroke_ui::sync_editor(self, ctx);
        prefs_ui::tick(self, ctx);
        updates_ui::tick(self, ctx);
        monitor_status::poll_frame(self, ctx, frame);
        // Control requests and persisted preferences can change the language in this frame.
        i18n::sync_context(ctx, &self.session.prefs().interface.language);
        type_tool::sync_font_names(ctx, self.session.prefs().type_.show_font_names_in_english);
        // A window bigger than its display (1440 × 900 on 1366 × 768) runs under the taskbar:
        // maximize it into the work area once (#315).
        work_area::fit_window(ctx);
        discard_ui::guard_window_close(self, ctx);
        // A zoom field being typed in: plays its alert, and notes a click on the pasteboard.
        crate::zoom_field::tick(self, ctx);
        // A colour swatch's Color Picker OK hands its colour back to the swatch widget.
        crate::color_picker_ui::widget_tick(self, ctx);
        // Background jobs: apply finished ones, keep frames coming, Esc cancels (before the
        // shortcuts see Esc).
        if !screen_picker::tick(self, ctx) {
            jobs_ui::tick(self, ctx);
            #[cfg(not(target_arch = "wasm32"))]
            crate::dialogs::filter_preview_worker::discard_closed(self);
            if type_tool::in_ui_pass(ctx) {
                if self.fonts_ready {
                    if self.ui.world.open {
                        crate::komaphone_world::shortcuts(self, ctx);
                    } else if self.ui.canvas.open {
                        crate::komaphone_canvas::shortcuts(self, ctx);
                    } else if self.ui.gallery.open && self.ui.komaphone.enabled && !crate::komaphone_rooms::is_lobby_active(self) {
                        // Gallery owns Escape (exiting enlarged view or closing Import & Backups);
                        // keep underlying canvas shortcuts from stealing keys while browsing.
                    } else {
                        shortcuts::handle(self, ctx);
                    }
                } else {
                    type_tool::controls_only(self, ctx);
                }
            }
        }
        let arrived: Vec<(String, Vec<u8>)> =
            self.services.inbox.as_ref().map(|q| std::mem::take(&mut *q.lock().unwrap_or_else(|e| e.into_inner()))).unwrap_or_default();
        for (name, bytes) in arrived {
            if let Err(e) = self.open_bytes(&name, &bytes) {
                self.open_failed(&name, &e);
            }
        }
        // Web drops onto the canvas, read since the last frame: placed below, one at a time.
        let to_place: Vec<(String, Vec<u8>)> =
            self.services.place_inbox.as_ref().map(|q| std::mem::take(&mut *q.lock().unwrap_or_else(|e| e.into_inner()))).unwrap_or_default();
        self.drop_places.extend(to_place.into_iter().map(|(name, bytes)| file_open::DropPlace::Bytes(name, bytes)));
        // Finder double-click / Open With / Dock drops (macOS open-documents events).
        self.drain_os_events(ctx);
        // While files are dragged over the window it gets no pointer events: keep frames coming so
        // the tab strip can follow the pointer.
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            ctx.request_repaint();
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let at = self.services.cursor_pos.as_mut().and_then(|f| f(ctx));
            self.open_dropped(ctx, dropped, at);
            // Files dragged in from another app's window: PhotoCraft comes to the front and takes
            // the keyboard, as Photoshop does, instead of staying behind the source (#5687).
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.place_next_dropped(ctx);
        // The control transport wakes the UI on arrival (ctx.request_repaint); only poll while a
        // screenshot is pending. (Polling every 50 ms here made idle apps render at 20 fps.)
        if self.captures.any_pending() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        // A hidden host runs no UI pass: a queued (or re-queued) capture asks for one. An issued
        // capture's own `Screenshot` command forces its paint; asking again would spin a hidden
        // window while a slow readback is in flight. Synthetic input queued during hidden ticks
        // needs the same wake: its events sit in eframe's preserved input until a UI pass.
        if self.captures.any_unissued() || self.synthetic_batch.is_some() || !self.synthetic.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaintWhileHidden);
        }
        self.poll_file_dialog(ctx, Some(frame));
    }

    /// Shared UI body. A wrapping host must call `finish_type_reset_pass` after return,
    /// including when this body returns early without drawing an editor.
    pub fn ui_frame(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(not(target_arch = "wasm32"))]
        self.world_probe.begin_pass();
        if self.cancel_stale_canvas_pass(&ctx) {
            self.canvas_input_cancelled = false;
            self.finish_frame(0.0);
            return;
        }
        // One control owner even when this callback cannot draw the custom editor.
        if !self.fonts_ready
            || !self.ui.dialogs.is_empty()
            || screen_picker::busy(&ctx)
            || self.ui.text_edit.is_none()
            || ctx.text_edit_focused()
            || ctx.egui_wants_keyboard_input()
        {
            type_tool::controls_only(self, &ctx);
        }
        // 0.36 saved panel sizes under `Id::unique(name)`; 0.37 reads parent-scoped keys. Data-only,
        // so it runs even before fonts are ready; the old keys stay for a 0.36 rollback.
        panels::migrate_panel_state(&ctx);
        // A real UI pass, not a hidden `run_logic` tick: record the capture geometry (the
        // document identity included) and count one settling pass. `run_logic` leaves these
        // input values stale; only this real UI phase counts toward settling.
        let geometry = crate::screenshot::CaptureGeometry::current(&ctx, self.document_identity());
        self.captures.note_geometry(geometry);
        self.captures.note_pass();
        // A real UI pass consumes the one in-flight synthetic batch (see `inject_synthetic`).
        self.begin_synthetic_pass(&ctx);
        self.hover_layer = None;
        i18n::set_current(i18n::Lang::from_pref(&self.session.prefs().interface.language));
        // Fonts registered via set_fonts only take effect next frame; named families would panic now.
        if !self.fonts_ready {
            // egui consumed this pass's input without PhotoCraft handling it: keep the synthetic
            // batch for the next pass instead of losing the step.
            self.defer_synthetic_pass();
            ctx.request_repaint();
            self.automation_input = false;
            // No editor was drawn this pass: end its IME context rather than keep a stale owner.
            type_tool::sync_ime(self, &ctx);
            // The frame's stage record was started with its input: close it here too.
            self.finish_frame(0.0);
            return;
        }
        let t0 = gpu_canvas::now_ms();
        self.perf.stage.ui_start(t0, frame.info().cpu_usage);
        if self.ui.canvas.open
            && let Some(seconds) = frame.info().cpu_usage
        {
            self.ui.canvas.record_frame(self.frame, f64::from(seconds) * 1000.0, ctx.input(|i| i.time));
        }
        if self.ui.world.open
            && let Some(seconds) = frame.info().cpu_usage
        {
            self.ui.world.tools.record_frame(self.frame, f64::from(seconds) * 1000.0, ctx.input(|input| input.time));
        }
        // A software adapter or CPU mode chosen at startup is every document's reason.
        crate::render_path::frame(self);
        // Every frame that started its stage record closes it, whichever way `ui_body` returns.
        let drawn = self.ui_body(ui);
        let ui_ms = gpu_canvas::now_ms() - t0;
        // A GPU measurement lands a frame or two after the refresh it belongs to. Refreshes
        // carry them out, but the last refresh before the app settles has none following it, so
        // drain the timer here too or its number is never reported. Drain it either way: a
        // measurement left sitting would surface later against an unrelated refresh. Report it
        // only while the canvas is still on the GPU, since a CPU refresh clears `gpu_ms`
        // precisely so a GPU number is never shown as that refresh's.
        if let Some(gpu) = &self.gpu
            && let Some(t) = gpu.take_gpu_timing()
            && self.perf.last_refresh.starts_with("gpu")
        {
            self.perf.record_gpu(t);
        }
        self.perf.frame(ui_ms);
        self.finish_frame(ui_ms);
        if !drawn {
            return;
        }
        // This pass handled its input: the in-flight synthetic batch is delivered once and the
        // next step may be injected on the next frame.
        self.finish_synthetic_pass();
        // Synthetic input is injected one press/release step per frame: keep frames coming until
        // the queue is empty, then release control replies waiting on it.
        // Only a pass that reached the end of the UI and delivered the in-flight batch counts as
        // settled input; an early-returning pass keeps the batch (and the waiting replies).
        if !self.synthetic.is_empty() || self.synthetic_batch.is_some() {
            ctx.request_repaint();
        } else if !self.input_waiters.is_empty() {
            for w in self.input_waiters.drain(..) {
                let _ = w.send(serde_json::json!({"ok": true, "result": null}));
            }
        }
        // A menu or dialog can start a filter after `jobs_ui::tick` ran in this frame. Keep
        // polling it even when the platform would otherwise put the event loop to sleep.
        jobs_ui::keep_polling(self, &ctx);
        // Edits or camera changes made during `ui_frame` may arm a finite Komaphone deadline.
        self.schedule_komaphone_idle_deadlines(&ctx);
        // Menus and buttons in this frame may have asked for a file dialog.
        self.poll_file_dialog(&ctx, Some(frame));
        // The Type tool's IME descriptor is the last writer of this pass: every panel and the
        // canvas have finished mutating the model, and an absent/focus-moved editor ends here.
        type_tool::sync_ime(self, &ctx);
        // Issue any due `ui.screenshot` now that this pass's state is settled: a queued request
        // that has waited its passes and animation delay captures exactly this frame.
        self.issue_captures(&ctx);
        #[cfg(not(target_arch = "wasm32"))]
        crate::world_probe::issue(self, &ctx);
        // Last, after everything drawn this frame: a lost window device can't draw it (#3438).
        gpu_status::check_window(self, &ctx);
    }

    /// The frame's UI, between `ui_start` and `finish_frame`. False when the screen picker's
    /// wait modal took the frame (its input, IME and window check already handled).
    fn ui_body(&mut self, ui: &mut egui::Ui) -> bool {
        let ctx = ui.ctx().clone();
        // A text field's right-click menu, before any field is drawn (text_field_menu.rs).
        text_field_menu::show(&ctx);
        // The wheel goes to a focused value field before the canvas or a panel sees it (#5473).
        field_wheel::begin_frame(&ctx);
        // Each painting tool keeps its own brush (#218), so switch the active tool's brush in
        // before anything this frame reads it (the cursor, the options bar, a stroke).
        // Preferences ▸ Type ▸ Recent Fonts: a smaller cap (or 0) trims the existing list at
        // once, not only after the next pick.
        self.sync_recent_fonts();
        paint_mouse::sync_tool_brush(self);
        // A unit typed into a value field (`1in` in a px field) converts at the active document's
        // resolution, as in Photoshop.
        let ppi = self.session.prefs().units_and_rulers.point_size.per_inch();
        let dpi = self.session.active().map_or(72.0, |d| f64::from(d.doc.resolution_dpi.max(1.0)));
        crate::widgets::set_field_resolution(&ctx, dpi, ppi);
        // View › Screen Mode › Full Screen Mode: only the image, on black (F or Esc returns).
        screen_picker::show(&ctx);
        if screen_picker::busy(&ctx) && screen_picker::showing(&ctx) {
            egui::Modal::new(egui::Id::unique("screen-color-wait")).show(&ctx, |ui| {
                ui.spinner();
                ui.label(tl!("Pick a screen pixel or press Esc to cancel"));
                if ui.button(tl!("Cancel")).clicked() {
                    screen_picker::cancel(&ctx);
                }
            });
            // This pass handled its input (the modal above ran): deliver the synthetic batch.
            self.finish_synthetic_pass();
            self.automation_input = false;
            type_tool::sync_ime(self, &ctx);
            gpu_status::check_window(self, &ctx);
            return false;
        }
        if screen_picker::busy(&ctx) {
            ui.disable();
            ui.set_opacity(1.0);
        }
        // The OS title bar (and the taskbar / Alt-Tab entry) follows the active file; with the
        // system title bar this is where the document name lives, as the in-app title is hidden.
        panels::sync_window_title(self, &ctx);
        let chrome = !self.ui.view.hides_chrome();
        if chrome {
            self.ui.panels.full_screen_chrome = false;
        }
        // In Full Screen Mode, Tab shows the menu bar, options bar, toolbar and dock (#6760).
        let tabbed_in = !chrome && self.ui.panels.full_screen_chrome;
        crate::komaphone_account::sync_post_sign_in(self);
        crate::komaphone_game_view::sync_round_lifecycle(self, ctx.input(|i| i.time));
        let was_live_paint = self.live_stroke.is_some() && matches!(self.ui.tool, crate::Tool::Brush | crate::Tool::Pencil) && !self.secondary_erase;
        let was_world_paint = self.ui.world.open
            && self.ui.world.unfinished()
            && matches!(self.ui.world.tool, crate::komaphone_world::WorldTool::Brush | crate::komaphone_world::WorldTool::Pencil);
        if !self.ui.world.open {
            crate::komaphone_world::clear_closed_state(self, &ctx);
        }
        let mut gallery_shown = false;
        if self.ui.world.open {
            crate::komaphone_world::show(self, ui);
            if self.ui.world.open {
                crate::paint_mouse::show_picker(self, &ctx);
            }
        } else if self.ui.canvas.open {
            crate::komaphone_canvas::show(self, ui);
        } else if self.ui.komaphone.enabled && (chrome || tabbed_in) {
            crate::komaphone_workspace::chrome(self, ui);
            let lobby_active = crate::komaphone_rooms::is_lobby_active(self);
            let reveal_active = crate::komaphone_game_view::has_reveal(self);
            let home_active = crate::komaphone_workspace::is_home_active(self);
            if !lobby_active && !self.ui.gallery.open && !reveal_active && !home_active {
                crate::komaphone_game_view::reference_panel(self, ui);
            }
            let t = theme::Tokens::get(&ctx);
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| {
                if lobby_active {
                    crate::komaphone_rooms::show(self, ui);
                } else if self.ui.gallery.open {
                    gallery_shown = true;
                    crate::komaphone_gallery::show(self, ui);
                } else if reveal_active {
                    crate::komaphone_game_view::reveal(self, ui);
                } else if home_active {
                    crate::komaphone_workspace::home(self, ui);
                } else {
                    canvas::document_area(self, ui);
                }
            });
            if !lobby_active && !self.ui.gallery.open && !reveal_active && !home_active {
                crate::komaphone_game_view::waiting_overlay(self, &ctx);
                crate::komaphone_game_view::round_cue_overlay(self, &ctx);
            }
        } else {
            if !self.ui.komaphone.enabled && self.session.local_projects.available() && chrome {
                crate::komaphone_workspace::advanced_return(self, ui);
            }
            if (chrome || tabbed_in) && self.ui.panels.menu_bar {
                panels::title_bar(self, ui);
            }
            if (chrome && self.ui.panels.options_bar) || tabbed_in {
                panels::options_bar(self, ui);
            }
            if chrome && self.ui.panels.status_bar {
                panels::status_bar(self, ui);
            }
            if (chrome && self.ui.panels.toolbar) || tabbed_in {
                panels::toolbar(self, ui);
            }
            // craft-ui's layout holds the canvas as its protected `canvas` panel.
            let docking = (chrome && self.ui.panels.dock) || tabbed_in;
            if docking {
                panels::dock_area(self, ui);
            } else {
                let t = theme::Tokens::get(&ctx);
                let backdrop = if chrome { prefs_ui::pasteboard_color(self).unwrap_or(t.canvas) } else { egui::Color32::BLACK };
                egui::CentralPanel::default().frame(egui::Frame::NONE.fill(backdrop)).show(ui, |ui| {
                    canvas::document_area(self, ui);
                });
                panels::properties_window(self, &ctx);
            }
        }
        if !gallery_shown || !self.ui.gallery.open {
            crate::komaphone_gallery::clear_closed_state(self, &ctx);
        }
        if !crate::komaphone_game_view::has_reveal(self) {
            self.ui.rooms.corpse_view.isolated_part = None;
        }
        if (self.ui.komaphone.enabled && was_live_paint && self.live_stroke.is_none()) || (self.ui.world.open && was_world_paint && !self.ui.world.unfinished())
        {
            let fg = self.session.tools.foreground;
            crate::komaphone_quick_wheel::record_recent_color(&mut self.ui.komaphone.quick_wheel, [fg[0], fg[1], fg[2]]);
        }
        crate::komaphone_quick_wheel::show(self, &ctx);
        brush_panel::window(self, &ctx);
        preset_panels::windows(self, &ctx);
        gradient_ui::editor_window(self, &ctx);
        type_panels_ui::windows(self, &ctx);
        analysis_ui::windows(self, &ctx);
        timeline_ui::windows(self, &ctx);
        workspace_ui::windows(self, &ctx);
        palette::show(self, &ctx);
        dialogs::show(self, &ctx);
        layers_panel_ui::show_dialog(self, &ctx);
        rasterize_prompt::run_pending(self, &ctx);
        jobs_ui::dialog(self, &ctx);
        discard_ui::show(self, &ctx);
        tiff_options_ui::show(self, &ctx);
        targa_options_ui::show(self, &ctx);
        jpeg_options_ui::show(self, &ctx);
        dds_options_ui::show(self, &ctx);
        smart_svg_ui::poll(self, &ctx);
        smart_svg_ui::show(self, &ctx);
        distort_ui::show(self, &ctx);
        camera_raw_ui::show(self, &ctx);
        wide_angle_ui::show(self, &ctx);
        canvas::extra_windows(self, &ctx);
        crate::komaphone_account::modal(self, &ctx);
        notices::show(self, &ctx);
        updates_ui::show(self, &ctx);
        gpu_status::show_fallback(self, &ctx);
        kys_import::show_offer(self, &ctx);
        if self.titlebar_modal_drag(chrome) {
            titlebar::modal_drag_overlay(&ctx);
        }
        if self.custom_titlebar {
            titlebar::resize_zones(ui);
        }
        // A device lost while drawing this frame: switch to the CPU canvas before the next one.
        gpu_status::check(self, &ctx);
        // The Brush Preset picker's view (its gear's card parts and the footer scale) is
        // remembered once the pointer is up. Here, after every panel, rather than in the
        // picker's own code: the control channel can set it while the picker is closed.
        brush_picker::persist(self, &ctx);
        // The tool's brush (settings and tip references) is remembered the same way. Like the
        // picker's view, in the frame loop, so the control channel can set it with the panels
        // closed; the engine's revision counter keeps an unchanged brush free.
        last_brush::persist(self, &ctx);
        // Tool options are remembered between launches the same way (#2814).
        tool_memory::persist(self, &ctx);
        // So are View › Extras, Show and Snap To (#3762).
        view_cmds::persist(self, &ctx);
        // Flush any pending dock color pick once the pointer is released.
        crate::komaphone_dock::flush_pending_recent_color(self, &ctx);
        // Track per-preset overrides whenever the active preset's brush settings change.
        crate::komaphone_presets::sync_from_session(self);
        // So are Komaphone local view preferences (shared-canvas sidebar, dock splits, recents, presets).
        crate::komaphone_world::persist_view_prefs(self, &ctx);
        // Remember the 0.37 panel sizes so a later 0.36 rollback's newer old-key values win on
        // the next upgrade (see `panels::migrate_panel_state`).
        panels::remember_panel_state(&ctx);
        self.automation_input = false;
        shape_stroke_ui::finish_frame(self, &ctx);
        native_menu::sync(self, &ctx);
        if screen_picker::busy(&ctx) {
            // Block input without a backdrop: the worker may still be capturing the screen.
            egui::Modal::new(egui::Id::unique("screen-color-wait")).frame(egui::Frame::NONE).backdrop_color(egui::Color32::TRANSPARENT).show(&ctx, |_| {});
            ctx.set_cursor_icon(egui::CursorIcon::Wait);
        }
        true
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod idle_wakeup_tests {
    use super::*;
    use photocraft_engine::scene::{
        self, CanvasId, OwnerId,
        shared::{DeviceId, WorldState},
        world_protocol::{CanvasSummary, Peer},
    };
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn repaint_delay(mut out: egui::FullOutput) -> Duration {
        out.textures_delta.clear();
        out.viewport_output.get(&egui::ViewportId::ROOT).map_or(Duration::MAX, |v| v.repaint_delay)
    }

    fn make_active_world(app: &mut PhotocraftApp) -> (CanvasId, OwnerId, DeviceId) {
        let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
        let owner = OwnerId::new(&"2".repeat(32)).unwrap();
        let my_device = DeviceId::new(&"3".repeat(32)).unwrap();
        let world = Arc::new(WorldState::new(canvas, owner, "Idle Shared Canvas".into()).unwrap());
        app.session.worlds.account = Some(photocraft_engine::worlds::Account { endpoint: "https://example.invalid".into(), profile: owner, device: my_device });
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
            notice: None,
        });
        (canvas, owner, my_device)
    }

    fn run_idle_pass(ctx: &egui::Context, app: &mut PhotocraftApp, time: f64, render_ui: impl FnMut(&mut PhotocraftApp, &mut egui::Ui)) -> egui::FullOutput {
        let mut render_ui = render_ui;
        let raw = egui::RawInput {
            time: Some(time),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0))),
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx().clone();
            app.ensure_session_wakeup(&ctx);
            app.session.poll_local_projects();
            app.session.poll_rooms();
            app.session.poll_gallery();
            app.session.poll_canvases();
            app.session.poll_worlds();
            crate::komaphone_world::prune(app, &ctx);
            crate::komaphone_gallery::prune_textures(app, &ctx);
            crate::komaphone_game_view::sync(app, &ctx);
            app.schedule_komaphone_idle_deadlines(&ctx);
            render_ui(app, ui);
            app.schedule_komaphone_idle_deadlines(&ctx);
        })
    }

    #[test]
    fn settled_idle_home_schedules_zero_repaint_timers() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        app.styled = true;
        app.fonts_ready = true;
        app.ensure_session_wakeup(&ctx);
        app.session.enable_rooms(dir.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.session.enable_local_projects(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
        app.session.enable_canvases(dir.path().join("canvases.sqlite3"), Default::default()).unwrap();
        app.session.enable_worlds(dir.path().join("world-queue.sqlite3"), Default::default()).unwrap();
        assert!(app.session.rooms.available(), "rooms worker must be active");

        // Let initial startup worker responses (initial status + draft/canvas listings) drain cleanly.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut t = 1.0;
        let mut last_delay = Duration::ZERO;
        while Instant::now() < deadline {
            let out = run_idle_pass(&ctx, &mut app, t, |app, ui| {
                crate::komaphone_workspace::chrome(app, ui);
                let tokens = theme::Tokens::get(ui.ctx());
                egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
                    crate::komaphone_workspace::home(app, ui);
                });
            });
            last_delay = repaint_delay(out);
            if !app.session.local_projects.has_pending() && !app.session.canvases.has_pending() && last_delay == Duration::MAX {
                break;
            }
            t += 0.05;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(last_delay, Duration::MAX, "settled idle Home screen with rooms.available() must schedule 0 Hz (Duration::MAX)");
    }

    #[test]
    fn settled_idle_shared_canvas_schedules_zero_unconditional_timers() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        app.styled = true;
        app.fonts_ready = true;
        app.ensure_session_wakeup(&ctx);
        app.session.enable_rooms(dir.path().join("rooms.sqlite3"), Default::default()).unwrap();
        let _ = make_active_world(&mut app);
        assert!(app.session.rooms.available(), "rooms worker must be active");
        assert!(app.ui.world.open && app.session.worlds.active.is_some(), "shared canvas must be open and active");

        // Pump frames until Presentation::worker, CPU tile presenter, and initial egui panel
        // layout settle on the active Shared Canvas.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut t = 1.0;
        let mut settled = false;
        let mut last_delay = Duration::ZERO;
        while Instant::now() < deadline {
            let out = run_idle_pass(&ctx, &mut app, t, |app, ui| {
                crate::komaphone_world::show(app, ui);
            });
            last_delay = repaint_delay(out);
            if app.world_render.can_render_current
                && !app.world_render.preparing
                && !app.world_render.stats.is_refining
                && app.world_render.stats.pending_tiles == 0
                && app.world_render.stats.anim_pending_tiles == 0
                && app.session.worlds.requests_pending() == 0
                && last_delay == Duration::MAX
            {
                settled = true;
                break;
            }
            t += 0.05;
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            settled,
            "Shared Canvas presentation must settle to 0 Hz (last_delay={last_delay:?}, can_render={}, preparing={}, refining={}, reqs={})",
            app.world_render.can_render_current,
            app.world_render.preparing,
            app.world_render.stats.is_refining,
            app.session.worlds.requests_pending(),
        );

        // Two consecutive settled idle frames must schedule ZERO unconditional 25 ms / 100 ms timers!
        for step in 1..=2 {
            t += 0.5;
            let out = run_idle_pass(&ctx, &mut app, t, |app, ui| {
                crate::komaphone_world::show(app, ui);
            });
            assert_eq!(repaint_delay(out), Duration::MAX, "settled idle Shared Canvas pass {step} must schedule 0 Hz (Duration::MAX)");
        }
    }

    #[test]
    fn armed_peer_ttl_schedules_exact_finite_deadline_and_expires_to_zero_hz() {
        let ctx = egui::Context::default();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        app.styled = true;
        app.fonts_ready = true;
        let (canvas, owner, _my_device) = make_active_world(&mut app);

        // Settle egui's initial font/context-setup repaint passes before measuring idle deadlines.
        for step in 0..3 {
            let out = ctx.run_ui(egui::RawInput { time: Some(f64::from(step) * 0.1), ..Default::default() }, |_ui| {});
            let _ = repaint_delay(out);
        }

        let peer_device = DeviceId::new(&"9".repeat(32)).unwrap();
        app.session.worlds.peers = vec![Peer {
            profile: owner,
            device: peer_device,
            camera: scene::coordinates::home(canvas),
            preview: vec![],
            cursor: None,
            stroke: None,
            expires_at_ms: u64::MAX,
            active_layer: 0,
        }];
        app.session.worlds.peers_received = Some(web_time::Instant::now());

        let out_armed = ctx.run_ui(egui::RawInput { time: Some(1.0), ..Default::default() }, |ui| {
            app.schedule_komaphone_idle_deadlines(ui.ctx());
        });
        let armed_delay = repaint_delay(out_armed);
        assert!(
            armed_delay > Duration::from_secs(1) && armed_delay <= Duration::from_secs(6),
            "armed peer TTL must schedule exact finite ~6 s deadline (not 25 ms/100 ms poll), got {armed_delay:?}"
        );

        // Expire the peer TTL, poll worlds, and verify clean return to 0 Hz (`Duration::MAX`).
        app.session.worlds.peers_received = Some(web_time::Instant::now() - Duration::from_secs(7));
        app.session.poll_worlds();
        assert!(app.session.worlds.peers.is_empty(), "expired peers must clear");
        assert!(app.session.worlds.peers_received.is_none(), "expired peers_received timestamp must clear");

        let out_expired = ctx.run_ui(egui::RawInput { time: Some(8.0), ..Default::default() }, |ui| {
            app.schedule_komaphone_idle_deadlines(ui.ctx());
        });
        assert_eq!(repaint_delay(out_expired), Duration::MAX, "after peer TTL expires, scheduler must return cleanly to 0 Hz");
    }
}

//! One background check at startup and a non-modal window for release information.

use photocraft_engine::party::room::Phase;
use photocraft_engine::updates_cmds::{Release, Status};
use serde_json::Value;

use crate::PhotocraftApp;

#[derive(Default)]
pub(crate) struct Runtime {
    startup_checked: bool,
    notified_version: Option<String>,
    manual_check: bool,
    deferred_release: Option<Release>,
    /// Browser-download release prompt for desktop builds (never in-place self-replacement).
    #[cfg(not(target_arch = "wasm32"))]
    prompt: Option<craft_update::StartupPrompt>,
}

impl Runtime {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn prompt_open(&self) -> bool {
        self.prompt.is_some()
    }
}

/// The release the engine found, as `craft-update` knows it.
#[cfg(not(target_arch = "wasm32"))]
fn release_of(found: &Release) -> craft_update::Release {
    craft_update::Release {
        tag: format!("v{}", found.version),
        version: craft_update::parse_version(&found.version),
        name: format!("Komaphone {}", found.version),
        html_url: found.url.clone(),
        ..Default::default()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn open_prompt(app: &mut PhotocraftApp, release: &Release) {
    let mut prompt = craft_update::StartupPrompt::new(&crate::UPDATE_APP, release_of(release), photocraft_engine::build_info::VERSION);
    // Komaphone distributes verified launcher ZIPs via GitHub Releases; open the verified
    // release page rather than attempting in-place self-replacement of hash-pinned binaries.
    prompt.is_self_updating = false;
    app.updates_rt.prompt = Some(prompt);
}

/// Avoid interrupting active drawing, stranded-draft recovery, playback, live party rounds,
/// active sign-in gates, or blocking file/close prompts with an automatic update dialog.
fn should_defer_prompt(app: &PhotocraftApp) -> bool {
    app.ui.world.unfinished()
        || app.ui.canvas.has_uncommitted_drawing()
        || crate::komaphone_workspace::editing_in_progress(app)
        || app.session.worlds.tour_playback.is_some()
        || app.session.worlds.active.as_ref().is_some_and(|a| a.viewer.review.as_ref().and_then(|r| r.interval.as_ref()).is_some_and(|i| i.playing))
        || app.session.rooms.status.room.as_ref().is_some_and(|room| matches!(room.phase, Phase::Drawing | Phase::Transfer))
        || crate::komaphone_rooms::is_lobby_active(app)
        || crate::komaphone_game_view::has_reveal(app)
        || app.ui.account.modal_open
        || app.discard.is_some()
        || app.ui.world.close_prompt
        || app.ui.canvas.close_prompt
        || app.file_dialog_open()
}

fn present_release(app: &mut PhotocraftApp, release: &Release) {
    app.updates_rt.notified_version = Some(release.version.clone());
    app.updates_rt.manual_check = false;
    app.updates_rt.deferred_release = None;
    app.ui.updates_open = true;
    #[cfg(not(target_arch = "wasm32"))]
    open_prompt(app, release);
}

pub(crate) fn check(app: &mut PhotocraftApp, _ctx: &egui::Context, params: Value) -> Result<Value, String> {
    let before = app.session.updates.status.clone();
    let result = app.run("help.checkForUpdates", params);
    // A check that fails to start still shows its failure and Check Again; the command error
    // stands. Only this call's failure: a Failed left from an earlier check doesn't open the
    // window for a call refused for another reason (bad params).
    let failed_to_start = match (&result, &app.session.updates.status) {
        (Err(error), status @ Status::Failed { message }) => *status != before || (!message.is_empty() && error.contains(message.as_str())),
        _ => false,
    };
    if result.is_ok() || failed_to_start {
        app.ui.updates_open = true;
        app.updates_rt.startup_checked = true;
        app.updates_rt.manual_check = true;
        // A release the user dismissed or deferred is offered again by a manual check.
        app.updates_rt.notified_version = None;
        app.updates_rt.deferred_release = None;
    }
    result
}

pub(crate) fn tick(app: &mut PhotocraftApp, ctx: &egui::Context) {
    // `updates.status` also polls (automation may consume the result before this frame).
    app.session.updates.poll();
    let available = match &app.session.updates.status {
        Status::Available { release } if app.updates_rt.notified_version.as_ref() != Some(&release.version) => Some(release.clone()),
        Status::Checking => None,
        _ => {
            app.updates_rt.manual_check = false;
            None
        }
    };
    if let Some(release) = available {
        if !app.updates_rt.manual_check && should_defer_prompt(app) {
            app.updates_rt.deferred_release = Some(release);
        } else {
            present_release(app, &release);
        }
    } else if app.updates_rt.deferred_release.is_some()
        && !should_defer_prompt(app)
        && let Some(release) = app.updates_rt.deferred_release.take()
        && app.updates_rt.notified_version.as_ref() != Some(&release.version)
    {
        present_release(app, &release);
    }
    if app.session.updates.check.is_none() {
        return;
    }
    if !app.updates_rt.startup_checked {
        app.updates_rt.startup_checked = true;
        if app.session.prefs().general.automatically_check_updates && matches!(app.session.updates.status, Status::Idle) {
            let _ = app.run("help.checkForUpdates", serde_json::json!({}));
        }
    }
    if matches!(app.session.updates.status, Status::Checking) {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn show(_app: &mut PhotocraftApp, _ctx: &egui::Context) {}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn show(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let mut download: Option<String> = None;
    let mut dismiss = false;
    if let Some(prompt) = app.updates_rt.prompt.as_mut() {
        match prompt.show(ctx) {
            craft_update::StartupPromptResponse::Pending => {}
            // Defense in depth: Komaphone never self-replaces hash-pinned launcher binaries;
            // both Download and any fallback action open the verified GitHub Release page.
            craft_update::StartupPromptResponse::Download | craft_update::StartupPromptResponse::UpdateAndRestart => {
                download = Some(prompt.release.html_url.clone());
                dismiss = true;
            }
            craft_update::StartupPromptResponse::Later => {
                dismiss = true;
            }
        }
    }
    if dismiss {
        app.updates_rt.prompt = None;
        app.ui.updates_open = false;
    }
    if let Some(url) = download {
        crate::links::open(app, ctx, &url);
    }
    if app.updates_rt.prompt_open() {
        return;
    }
    if app.ui.updates_open {
        let dialog = craft_update::CheckResultDialog::new(&crate::UPDATE_APP, photocraft_engine::build_info::VERSION);
        match dialog.show(ctx, &check_status(&app.session.updates.status)) {
            craft_update::CheckResultResponse::None => {}
            craft_update::CheckResultResponse::Close => app.ui.updates_open = false,
            craft_update::CheckResultResponse::CheckAgain => {
                let _ = check(app, ctx, serde_json::json!({}));
            }
        }
    }
}

/// The engine's check state as the result dialog shows it. An available release goes to the
/// startup prompt, so the dialog draws nothing for it.
#[cfg(not(target_arch = "wasm32"))]
fn check_status(status: &Status) -> craft_update::updater::Status {
    use craft_update::updater::Status as Shown;
    match status {
        Status::Checking => Shown::Checking,
        Status::UpToDate => Shown::UpToDate,
        Status::Failed { message } => Shown::Failed(message.clone()),
        Status::Idle | Status::Available { .. } => Shown::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Services, menus};
    use photocraft_engine::Session;
    use std::sync::{Arc, Mutex, mpsc};

    type Sender = Arc<Mutex<Option<mpsc::Sender<photocraft_engine::updates_cmds::CheckResult>>>>;

    fn app() -> (PhotocraftApp, Arc<Mutex<u32>>, Sender) {
        let calls = Arc::new(Mutex::new(0));
        let count = calls.clone();
        let sender = Arc::new(Mutex::new(None));
        let tx = sender.clone();
        let app = PhotocraftApp::new(
            Session::new(),
            Services {
                check_updates: Some(Box::new(move || {
                    *count.lock().unwrap() += 1;
                    let (sender, receiver) = mpsc::channel();
                    *tx.lock().unwrap() = Some(sender);
                    Ok(receiver)
                })),
                ..Default::default()
            },
        );
        (app, calls, sender)
    }

    fn at(app: &mut PhotocraftApp, ctx: &egui::Context, time: f64) {
        let mut output = ctx.run_ui(egui::RawInput { time: Some(time), ..Default::default() }, |ui| tick(app, ui.ctx()));
        output.textures_delta.clear();
    }

    #[test]
    fn automatic_check_runs_once_per_launch_even_after_days_or_preference_changes() {
        let (mut app, calls, sender) = app();
        let ctx = egui::Context::default();
        at(&mut app, &ctx, 0.0);
        at(&mut app, &ctx, 1.0);
        at(&mut app, &ctx, 2.0);
        assert_eq!(*calls.lock().unwrap(), 1);
        sender.lock().unwrap().as_ref().unwrap().send(Ok(None)).unwrap();
        at(&mut app, &ctx, 3.0);
        assert!(!app.ui.updates_open, "automatic up-to-date checks stay quiet");
        at(&mut app, &ctx, 86400.0);
        app.session.edit_prefs(|p| p.general.automatically_check_updates = false);
        at(&mut app, &ctx, 86401.0);
        app.session.edit_prefs(|p| p.general.automatically_check_updates = true);
        at(&mut app, &ctx, 172800.0);
        assert_eq!(*calls.lock().unwrap(), 1, "no periodic checks or preference-triggered rechecks");
        let (mut restarted, restarted_calls, _) = self::app();
        at(&mut restarted, &ctx, 0.0);
        assert_eq!(*restarted_calls.lock().unwrap(), 1, "the next launch checks again");
    }

    #[test]
    fn startup_opt_out_and_failed_checks_do_not_retry_automatically() {
        let (mut disabled, calls, _) = app();
        let ctx = egui::Context::default();
        disabled.session.edit_prefs(|p| p.general.automatically_check_updates = false);
        at(&mut disabled, &ctx, 0.0);
        disabled.session.edit_prefs(|p| p.general.automatically_check_updates = true);
        at(&mut disabled, &ctx, 86400.0);
        assert_eq!(*calls.lock().unwrap(), 0, "opt-out is evaluated at startup");

        let (mut failed, calls, sender) = app();
        at(&mut failed, &ctx, 0.0);
        sender.lock().unwrap().as_ref().unwrap().send(Err("offline".into())).unwrap();
        at(&mut failed, &ctx, 1.0);
        at(&mut failed, &ctx, 172800.0);
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(!failed.ui.updates_open, "an automatic failure stays quiet");
    }

    #[test]
    fn manual_check_works_when_automatic_checks_are_off_and_opens_status() {
        let (mut app, calls, sender) = app();
        let ctx = egui::Context::default();
        app.session.edit_prefs(|p| p.general.automatically_check_updates = false);
        assert!(menus::is_enabled(&app, "help.checkForUpdates"));
        menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({})).unwrap();
        assert!(app.ui.updates_open);
        assert_eq!(*calls.lock().unwrap(), 1);
        sender.lock().unwrap().as_ref().unwrap().send(Err("offline".into())).unwrap();
        at(&mut app, &ctx, 1.0);
        assert!(matches!(app.session.updates.status, Status::Failed { .. }));
        let mut web = PhotocraftApp::new(Session::new(), Services::default());
        assert!(!menus::is_enabled(&web, "help.checkForUpdates"));
        at(&mut web, &ctx, 2.0);
        assert_eq!(web.session.updates.status, Status::Idle);
    }

    #[test]
    fn available_release_notifies_once_even_when_automation_polls_first() {
        let (mut app, _, sender) = app();
        let ctx = egui::Context::default();
        at(&mut app, &ctx, 0.0);
        sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Ok(Some(Release { version: "99.0.0".into(), url: "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.0".into() })))
            .unwrap();
        app.run("updates.status", serde_json::json!({})).unwrap();
        at(&mut app, &ctx, 1.0);
        assert!(app.ui.updates_open);
        app.ui.updates_open = false;
        at(&mut app, &ctx, 2.0);
        assert!(!app.ui.updates_open);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn startup_update_prompt_uses_komaphone_branding_and_browser_download_only() {
        let (mut app, _, sender) = app();
        let ctx = egui::Context::default();
        at(&mut app, &ctx, 0.0);
        sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Ok(Some(Release { version: "99.0.0".into(), url: "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.0".into() })))
            .unwrap();
        at(&mut app, &ctx, 1.0);
        let prompt = app.updates_rt.prompt.as_ref().expect("startup prompt initialized on available release");
        assert!(!prompt.is_self_updating, "Komaphone must open GitHub Releases instead of in-place self-updating");
        assert_eq!(prompt.app.name, "Komaphone");
        assert_eq!(prompt.app.repo, "Teddy-ing/komaphone");
        assert!(!prompt.app.developer.contains("ArtCraft"));
        assert_eq!(prompt.release.name, "Komaphone 99.0.0");
        assert_eq!(prompt.release.html_url, "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.0");

        // Rendering show() renders the prompt modal cleanly without self-update triggers.
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            show(&mut app, ui.ctx());
        });
        output.textures_delta.clear();
        assert!(app.updates_rt.prompt_open());
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn automatic_update_prompt_defers_while_active_prompt_or_session_busy_and_opens_when_idle() {
        let (mut app, _, sender) = app();
        let ctx = egui::Context::default();
        // Simulate an active blocking Shared Canvas close prompt while the startup check completes.
        app.ui.world.close_prompt = true;
        at(&mut app, &ctx, 0.0);
        sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Ok(Some(Release { version: "99.0.0".into(), url: "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.0".into() })))
            .unwrap();
        at(&mut app, &ctx, 1.0);
        assert!(!app.updates_rt.prompt_open(), "automatic prompt must wait while active session work/prompt is open");
        assert!(!app.ui.updates_open);

        // Once the active prompt finishes, the deferred release prompt appears once.
        app.ui.world.close_prompt = false;
        at(&mut app, &ctx, 2.0);
        assert!(app.updates_rt.prompt_open(), "deferred prompt must open once idle");
        assert!(app.ui.updates_open);

        // Automatic startup update dialogs must also defer while the inline sign-in gate modal is open.
        let (mut gated, _, gated_sender) = self::app();
        gated.ui.account.modal_open = true;
        at(&mut gated, &ctx, 0.0);
        gated_sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Ok(Some(Release { version: "99.0.1".into(), url: "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.1".into() })))
            .unwrap();
        at(&mut gated, &ctx, 1.0);
        assert!(!gated.updates_rt.prompt_open(), "automatic prompt must wait while inline sign-in gate modal is open");
        assert!(!gated.ui.updates_open);
        gated.ui.account.modal_open = false;
        at(&mut gated, &ctx, 2.0);
        assert!(gated.updates_rt.prompt_open(), "deferred prompt opens after inline sign-in gate closes");
        assert!(gated.ui.updates_open);
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn manual_check_for_updates_opens_prompt_without_deferral() {
        let (mut app, _, sender) = app();
        let ctx = egui::Context::default();
        app.session.edit_prefs(|p| p.general.automatically_check_updates = false);
        app.ui.world.close_prompt = true;
        menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({})).unwrap();
        sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(Ok(Some(Release { version: "99.0.0".into(), url: "https://github.com/Teddy-ing/komaphone/releases/tag/v99.0.0".into() })))
            .unwrap();
        at(&mut app, &ctx, 1.0);
        assert!(app.updates_rt.prompt_open(), "explicit user check must display immediately");
    }

    #[test]
    fn a_manual_check_that_fails_to_start_opens_the_status_window() {
        let mut app =
            PhotocraftApp::new(Session::new(), Services { check_updates: Some(Box::new(|| Err("Could not start worker".into()))), ..Default::default() });
        let ctx = egui::Context::default();
        let error = menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({})).unwrap_err();
        assert!(error.contains("Could not start worker"), "{error}");
        assert!(matches!(app.session.updates.status, Status::Failed { .. }));
        assert!(app.ui.updates_open, "the failure and Check Again are shown");
        // Bad params are a caller error, not a failed check: nothing opens, also while the earlier
        // failure is still the status.
        app.ui.updates_open = false;
        assert!(menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({"x": 1})).is_err());
        assert!(matches!(app.session.updates.status, Status::Failed { .. }), "the earlier failure stays");
        assert!(!app.ui.updates_open, "bad params after a failed check");
        app.session.updates.status = Status::Idle;
        assert!(menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({"x": 1})).is_err());
        assert!(!app.ui.updates_open);
        // The same start failure again opens it again.
        app.session.updates.status = Status::Failed { message: "Could not start worker".into() };
        assert!(menus::invoke(&mut app, &ctx, "help.checkForUpdates", serde_json::json!({})).is_err());
        assert!(app.ui.updates_open, "a repeated start failure");
    }

    #[test]
    fn update_window_is_drivable_and_bad_state_changes_are_atomic() {
        let (mut app, _, _) = app();
        let ctx = egui::Context::default();
        let call = |app: &mut PhotocraftApp, method: &str, params: Value| {
            let (req, _) = crate::control::ControlRequest::new(method, params);
            match crate::control::handle(app, &ctx, &req) {
                crate::control::Outcome::Done(value) => value,
                _ => panic!("expected an immediate reply"),
            }
        };
        assert_eq!(call(&mut app, "ui.set", serde_json::json!({"updatesOpen": true}))["ok"], true);
        let inspected = call(&mut app, "ui.inspect", serde_json::json!({}));
        assert_eq!(inspected["result"]["updatesOpen"], true);
        assert_eq!(inspected["result"]["updates"]["supported"], true);
        assert_eq!(call(&mut app, "ui.set", serde_json::json!({"updatesOpen": false, "maskTarget": "bad"}))["ok"], false);
        assert!(app.ui.updates_open);
        assert_eq!(call(&mut app, "ui.set", serde_json::json!({"updatesOpen": false}))["ok"], true);
        assert!(!app.ui.updates_open);
    }
}

use egui::{Event, PointerButton, Pos2, Rect, Vec2};
use photocraft_engine::Session;
use photocraft_ui_egui::{PhotocraftApp, komaphone_account, komaphone_workspace};
use serde_json::json;

#[test]
fn room_is_mouse_accessible_and_invitation_is_not_in_state_or_debug() {
    let mut app = PhotocraftApp::new(Session::new(), Default::default());
    app.ui.komaphone.enabled = true;
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
    let frame = |app: &mut PhotocraftApp, events: Vec<Event>| {
        let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), events, ..Default::default() }, |ui| {
            komaphone_account::sync_post_sign_in(app);
            komaphone_workspace::chrome(app, ui);
            let home_active = komaphone_workspace::is_home_active(app);
            egui::CentralPanel::default().show(ui, |ui| {
                if home_active {
                    komaphone_workspace::home(app, ui);
                } else {
                    photocraft_ui_egui::canvas::document_area(app, ui);
                }
            });
            komaphone_account::modal(app, ui.ctx());
        });
        output.textures_delta.clear();
    };
    let click = |app: &mut PhotocraftApp, id: &str| {
        frame(app, vec![]);
        let rect = komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing control `{id}`"));
        assert!(viewport.contains_rect(rect), "control `{id}` clipped outside viewport: {rect:?}");
        let pos = rect.center();
        frame(app, vec![Event::PointerMoved(pos), Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }]);
        frame(app, vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        frame(app, vec![]);
    };

    // 1. Toolbar-free Home Hub (0 docs open): signed-out `home.room` opens inline sign-in gate.
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    assert!(komaphone_workspace::is_home_active(&app));
    assert!(komaphone_workspace::control_rect(&ctx, "workspace.room").is_none(), "Home Hub hides drawing header controls");
    click(&mut app, "home.room");
    assert!(app.ui.account.modal_open, "signed-out Party Game click opens inline sign-in gate");
    assert_eq!(app.ui.account.post_sign_in, Some(komaphone_account::PostSignInTarget::PartyGame { join_code: false }));
    assert!(!app.ui.rooms.open);

    // 2. Completing sign-in auto-opens Party Game, and signed-in `home.room` opens it directly.
    app.session.rooms.status.paired = true;
    app.session.rooms.status.hosted = true;
    app.session.rooms.status.signed_in = true;
    frame(&mut app, vec![]);
    assert!(!app.ui.account.modal_open);
    assert!(app.ui.rooms.open);

    app.ui.rooms.open = false;
    frame(&mut app, vec![]);
    click(&mut app, "home.room");
    assert!(app.ui.rooms.open, "signed-in Home Hub opens Party Game directly");

    // 3. Solo Drawing header (`workspace.room`) opens Party Game when a document is open.
    app.ui.rooms.open = false;
    app.run("file.new", json!({"width": 256, "height": 256, "background": "white"})).unwrap();
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    assert!(!komaphone_workspace::is_home_active(&app));
    click(&mut app, "workspace.room");
    assert!(app.ui.rooms.open, "Solo Drawing header opens Party Game when signed in");

    // 4. Invitation secret must never leak into serialized state or Debug output (HIC-09).
    let secret = "abcdef0123456789".repeat(4);
    app.ui.rooms.join_link = format!("komaphone://room/{}?invite={secret}", "a".repeat(32));
    app.ui.rooms.pending_room_invite =
        Some(photocraft_ui_egui::file_open::DeepLinkRoom { room_id: "a".repeat(32), invitation: secret.clone(), endpoint: None });
    let state = serde_json::to_string(&app.ui).unwrap();
    let debug = format!("{:?}", app.ui);
    assert!(!state.contains(&secret));
    assert!(!debug.contains(&secret));
}

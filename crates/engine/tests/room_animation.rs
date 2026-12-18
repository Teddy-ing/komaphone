//! Mode-specific engine checks. Room projections here are synthetic; the native
//! multi-client harness separately proves service delivery and actual UI behavior.
#![cfg(not(target_arch = "wasm32"))]

use image::ImageEncoder;
use photocraft_doc::{Color, ColorMode, Document, LayerContent, SampleType, Size};
use photocraft_engine::Session;
use photocraft_engine::rooms::animation::{can_copy_previous, copy_previous_frame, previous_reference, reveal_chain};
use photocraft_party::room::{Assignment, AssignmentView, MemberView, Phase, Reference, RevealedEntry, RoomView};
use photocraft_party::{AssetHash, AssetRef, AssignmentId, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, RoomId};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

fn person(n: u8) -> Participant {
    Participant {
        id: ParticipantId::new(&format!("{:032x}", n + 1)).unwrap(),
        device: DeviceId::new(&format!("{:032x}", n + 11)).unwrap(),
        display_name: format!("Artist {n}"),
    }
}
fn png(width: u32, height: u32) -> Vec<u8> {
    png_color(width, height, [188, 188, 188, 255])
}
fn png_color(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
    let mut encoded = Vec::new();
    image::codecs::png::PngEncoder::new(&mut encoded)
        .write_image(&color.repeat(width as usize * height as usize), width, height, image::ExtendedColorType::Rgba8)
        .unwrap();
    encoded
}

#[test]
fn transparent_initial_copy_keeps_animation_background_and_legacy_single_layer_hides_pristine() {
    let bytes = png_color(1536, 1024, [188, 188, 188, 64]);
    let root = tempfile::tempdir().unwrap();
    let mut session = session(root.path(), &bytes);
    // New Animation rounds open with [Background (white), Layer 1 (transparent)] and Layer 1 active.
    assert_eq!(session.active().unwrap().doc.layers.len(), 2);
    let background = session.active().unwrap().doc.layers[0].id;
    let layer1 = session.active().unwrap().doc.layers[1].id;
    assert_eq!(session.active().unwrap().active_layer, Some(layer1));
    copy_previous_frame(&mut session, &bytes).unwrap();
    assert!(session.active().unwrap().doc.layer(background).unwrap().visible, "pinned Animation Background stays visible");
    assert!(session.undo());

    // Legacy single-layer single-Background document (saved before Batch 7) still hides pristine background on transparent copy.
    let legacy_root = tempfile::tempdir().unwrap();
    let legacy_project = view(2, 2).assignment.unwrap().assignment.project;
    {
        let mut store = photocraft_local_store::Store::open(legacy_root.path().join("drafts.sqlite3"), Default::default()).unwrap();
        let legacy = Document::with_background("Room drawing", Size { width: 1536, height: 1024 }, ColorMode::Rgb, SampleType::U8, Color::WHITE);
        store
            .save(&photocraft_local_store::SaveRequest {
                project: legacy_project,
                expected_revision: 0,
                request_id: photocraft_local_store::fresh_event_id().unwrap(),
                title: "Room drawing".into(),
                document: legacy,
                event: photocraft_local_store::ReplayRecord {
                    schema_version: 1,
                    command: "file.new".into(),
                    params: serde_json::json!({"width": 1536, "height": 1024, "background": "white"}),
                    elapsed_ms: 0,
                    kind: photocraft_local_store::ReplayKind::Baseline,
                },
            })
            .unwrap();
    }
    let mut legacy_session = self::session(legacy_root.path(), &bytes);
    let legacy_bg = legacy_session.active().unwrap().doc.layers[0].id;
    assert_eq!(legacy_session.active().unwrap().doc.layers.len(), 1);
    copy_previous_frame(&mut legacy_session, &bytes).unwrap();
    assert!(!legacy_session.active().unwrap().doc.layer(legacy_bg).unwrap().visible);
    let composite = photocraft_compose::flatten(&legacy_session.active().unwrap().doc);
    assert!((composite.px[0][3] - 64.0 / 255.0).abs() < 0.001);
    assert!(legacy_session.undo());
    assert!(legacy_session.active().unwrap().doc.layer(legacy_bg).unwrap().visible);
}
fn asset(bytes: &[u8]) -> AssetRef {
    AssetRef { hash: AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).unwrap(), bytes: bytes.len() as u64 }
}
fn view(players: u8, rotations: u8) -> RoomView {
    RoomView {
        id: RoomId::new(&format!("{:032x}", 50)).unwrap(),
        revision: 20,
        epoch: 3,
        phase: Phase::Drawing,
        round: 1,
        mode: Mode::Animation { rotations },
        timer_ms: None,
        moderator: person(0).id,
        members: (0..players).map(|n| MemberView { participant: person(n), connected: true, ready: true }).collect(),
        waiting: Vec::new(),
        paused: None,
        deadline_ms: None,
        assignment: Some(AssignmentView {
            assignment: Assignment {
                id: AssignmentId { game: GameId::new(&format!("{:032x}", 100)).unwrap(), chain: 1, round: 1 },
                player: person(0).id,
                project: ProjectId::new(&format!("{:032x}", 200)).unwrap(),
            },
            submitted: false,
            reference: None,
            background: None,
        }),
        reveal: Vec::new(),
    }
}
fn session(root: &std::path::Path, bytes: &[u8]) -> Session {
    let mut session = Session::new();
    session.enable_local_projects(root.join("drafts.sqlite3"), Default::default()).unwrap();
    session.flush_local_projects(Duration::from_secs(20)).unwrap();
    let mut room = view(2, 2);
    room.assignment.as_mut().unwrap().reference =
        Some(Reference::Animation { image: asset(bytes), note: "Keep the moon moving".into(), guide: None, foreground: None });
    session.rooms.status.room = Some(room);
    session.rooms.status.profile = Some(person(0));
    session.open_room_draft().unwrap();
    session.flush_local_projects(Duration::from_secs(20)).unwrap();
    session
}

#[test]
fn explicit_copy_is_independent_undoable_and_excludes_note_pixels() {
    let root = tempfile::tempdir().unwrap();
    let bytes = png(1536, 1024);
    let original = bytes.clone();
    let mut session = session(root.path(), &bytes);
    let blank = session.active().unwrap().doc.clone();
    let id = copy_previous_frame(&mut session, &bytes).unwrap();
    let copied = &session.active().unwrap().doc;
    assert_eq!(copied.layers.len(), 3);
    assert_ne!(id, blank.layers[0].id);
    assert_ne!(id, blank.layers[1].id);
    assert_eq!(&bytes, &original);
    let layer = copied.layer(id).unwrap();
    assert!(layer.xmp.as_ref().unwrap().contains(asset(&bytes).hash.as_str()));
    assert!(!layer.xmp.as_ref().unwrap().contains("moon"));
    let LayerContent::Raster(surface) = &layer.content else { panic!("Copied pixels must be editable") };
    for (x, y) in [(0, 0), (768, 512), (1535, 1023)] {
        let samples = surface.pixel(x, y);
        assert!((samples[0] - 188.0 / 255.0).abs() < 0.001);
        assert_eq!(samples[3], 1.0);
    }
    assert!(session.undo());
    assert_eq!(*session.active().unwrap().doc, *blank);
    assert!(session.redo());
    assert!(session.active().unwrap().doc.layer(id).is_some());
}

#[test]
fn copying_preserves_destination_profile_and_depth_and_converts_srgb_samples() {
    let bytes = png(1536, 1024);
    for depth in [SampleType::U8, SampleType::U16, SampleType::F32] {
        let root = tempfile::tempdir().unwrap();
        let mut session = session(root.path(), &bytes);
        let original_id = session.active().unwrap().doc.id;
        let mut linear = Document::with_background("Linear assignment", Size { width: 1536, height: 1024 }, ColorMode::Rgb, depth, Color::WHITE);
        linear.id = original_id;
        let profile = photocraft_cms::Builtin::LinearSrgb.profile().to_bytes();
        linear.icc_profile = Some(profile.clone());
        let state = session.active_mut().unwrap();
        state.active_layer = Some(linear.layers[0].id);
        state.doc = Arc::new(linear);
        let id = copy_previous_frame(&mut session, &bytes).unwrap();
        let document = &session.active().unwrap().doc;
        assert_eq!(document.depth, depth);
        assert_eq!(document.icc_profile.as_ref(), Some(&profile));
        let LayerContent::Raster(surface) = &document.layer(id).unwrap().content else { panic!("raster") };
        assert_eq!(surface.format().sample, depth);
        assert!((surface.pixel(0, 0)[0] - 0.502_886_5).abs() < 0.004, "{depth:?}");
    }
}

#[test]
fn wrong_asset_or_dimensions_and_forbidden_assignment_never_change_document() {
    let root = tempfile::tempdir().unwrap();
    let bytes = png(1536, 1024);
    let mut session = session(root.path(), &bytes);
    let before = session.active().unwrap().doc.clone();
    assert!(copy_previous_frame(&mut session, b"wrong image").is_err());
    let wrong_size = png(2, 2);
    session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().reference =
        Some(Reference::Animation { image: asset(&wrong_size), note: String::new(), guide: None, foreground: None });
    assert!(copy_previous_frame(&mut session, &wrong_size).is_err());
    assert_eq!(*session.active().unwrap().doc, *before);
    session.rooms.status.room.as_mut().unwrap().phase = Phase::Transfer;
    assert!(can_copy_previous(&session).is_err());
    session.rooms.status.room.as_mut().unwrap().phase = Phase::Drawing;
    session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = true;
    assert!(can_copy_previous(&session).is_err());
    session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = false;
    session.rooms.status.profile = Some(person(1));
    assert!(copy_previous_frame(&mut session, &wrong_size).is_err());
    assert_eq!(*session.active().unwrap().doc, *before);
}

#[test]
fn references_require_current_authorized_animation_assignment() {
    let mut room = view(2, 2);
    let actor = person(0).id;
    assert!(previous_reference(&room, actor).unwrap().is_none());
    room.assignment.as_mut().unwrap().reference = Some(Reference::Missing);
    assert!(previous_reference(&room, actor).unwrap().is_none());
    room.assignment.as_mut().unwrap().reference = Some(Reference::Animation { image: asset(b"fixture"), note: "Note".into(), guide: None, foreground: None });
    assert_eq!(previous_reference(&room, actor).unwrap().unwrap().note, "Note");
    assert!(previous_reference(&room, person(1).id).is_err());
    room.assignment.as_mut().unwrap().reference =
        Some(Reference::Animation { image: asset(b"fixture"), note: "x".repeat(photocraft_party::MAX_NOTE_BYTES + 1), guide: None, foreground: None });
    assert!(previous_reference(&room, actor).is_err());
    room.assignment.as_mut().unwrap().reference = Some(Reference::Animation { image: asset(b"fixture"), note: "Note".into(), guide: None, foreground: None });
    room.assignment.as_mut().unwrap().assignment.id.round = 0;
    assert!(previous_reference(&room, actor).is_err());
    room.assignment.as_mut().unwrap().assignment.id.round = 1;
    room.phase = Phase::Reveal;
    assert!(previous_reference(&room, actor).is_err());
    room.phase = Phase::Drawing;
    room.mode = Mode::ExquisiteCorpse;
    assert!(previous_reference(&room, actor).is_err());
}

#[test]
fn complete_chains_sort_cyclic_authors_and_keep_explicit_missing_slots() {
    for players in 2..=(photocraft_party::MAX_PLAYERS as u8) {
        for rotations in 1..=4 {
            let mut room = view(players, rotations);
            room.phase = Phase::Archived;
            let game = room.assignment.as_ref().unwrap().assignment.id.game;
            let rounds = room.mode.rounds(usize::from(players)).unwrap();
            for round in (0..rounds).rev() {
                for chain in (0..players).rev() {
                    room.reveal.push(RevealedEntry::Missing {
                        assignment: Assignment {
                            id: AssignmentId { game, chain, round },
                            player: person((chain + round) % players).id,
                            project: ProjectId::new(&format!("{:032x}", 300 + u16::from(round) * u16::from(players) + u16::from(chain))).unwrap(),
                        },
                        reason: "Participant skipped".into(),
                    });
                }
            }
            for chain in 0..players {
                assert_eq!(reveal_chain(&room, chain).unwrap().len(), usize::from(rounds));
            }
            assert!(reveal_chain(&room, players).is_err());
            room.phase = Phase::Drawing;
            assert!(reveal_chain(&room, 0).is_err(), "Even preloaded caches must not reveal early");
            room.phase = Phase::Reveal;
            let duplicate = room.reveal.last().unwrap().clone();
            room.reveal.push(duplicate);
            assert!(reveal_chain(&room, 0).is_err());
        }
    }
}

#[test]
fn copy_previous_frame_ignores_incoming_guide_and_copies_only_image() {
    let root = tempfile::tempdir().unwrap();
    let frame_bytes = png_color(1536, 1024, [120, 40, 200, 255]);
    let guide_bytes = png_color(1536, 1024, [10, 250, 20, 128]);
    let mut session = session(root.path(), &frame_bytes);
    session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().reference =
        Some(Reference::Animation { image: asset(&frame_bytes), note: "Use guide".into(), guide: Some(asset(&guide_bytes)), foreground: None });
    let room = session.rooms.status.room.as_ref().unwrap();
    let actor = person(0).id;
    let anim_ref = previous_reference(room, actor).unwrap().unwrap();
    assert_eq!(*anim_ref.image, asset(&frame_bytes));
    assert_eq!(anim_ref.note, "Use guide");
    assert_eq!(anim_ref.guide.copied(), Some(asset(&guide_bytes)));
    assert_eq!(anim_ref.foreground, None);

    // Attempting to pass guide bytes to copy_previous_frame is rejected by digest check.
    assert!(copy_previous_frame(&mut session, &guide_bytes).is_err());
    // Passing frame bytes succeeds and does not include guide pixels.
    let layer_id = copy_previous_frame(&mut session, &frame_bytes).unwrap();
    let LayerContent::Raster(surface) = &session.active().unwrap().doc.layer(layer_id).unwrap().content else { panic!("raster") };
    let px = surface.pixel(10, 10);
    assert!((px[0] - 120.0 / 255.0).abs() < 0.01);
    assert!((px[1] - 40.0 / 255.0).abs() < 0.01);
    assert!((px[2] - 200.0 / 255.0).abs() < 0.01);
}

#[test]
fn copy_previous_frame_prefers_foreground_and_keeps_inherited_background() {
    let root = tempfile::tempdir().unwrap();
    let bg_bytes = png_color(1536, 1024, [20, 160, 40, 255]);
    let fg_bytes = png_color(1536, 1024, [220, 50, 90, 128]);
    let composite_bytes = png_color(1536, 1024, [120, 105, 65, 255]);
    let bg_ref = asset(&bg_bytes);
    let fg_ref = asset(&fg_bytes);
    let img_ref = asset(&composite_bytes);

    let mut s = Session::new();
    s.enable_local_projects(root.path().join("drafts.sqlite3"), Default::default()).unwrap();
    s.enable_rooms(root.path().join("rooms.sqlite3"), Default::default()).unwrap();
    s.flush_local_projects(Duration::from_secs(20)).unwrap();
    let mut room = view(2, 2);
    room.assignment.as_mut().unwrap().background = Some(bg_ref);
    room.assignment.as_mut().unwrap().reference = Some(Reference::Animation { image: img_ref, note: String::new(), guide: None, foreground: Some(fg_ref) });
    let room_id = room.id;
    s.rooms.status.paired = true;
    s.rooms.status.room = Some(room);
    s.rooms.status.profile = Some(person(0));

    // Opening before bg_bytes arrives in RoomMedia fails cleanly (and command is disabled with loading reason).
    assert!(!s.is_enabled("komaphone.room.openDraft"));
    assert!(s.disabled_reason("komaphone.room.openDraft").unwrap().starts_with("Loading the inherited background"));
    assert!(s.open_room_draft().is_err());

    // Deliver bg_bytes and img_bytes (NOT fg_bytes yet); open succeeds and seeds Background + Layer 1.
    let status = s.rooms.status.clone();
    s.rooms.media.accept(&status, room_id, bg_ref, Arc::new(bg_bytes.clone())).unwrap();
    s.rooms.media.accept(&status, room_id, img_ref, Arc::new(composite_bytes.clone())).unwrap();
    assert!(s.is_enabled("komaphone.room.openDraft"));
    s.open_room_draft().unwrap();
    s.flush_local_projects(Duration::from_secs(20)).unwrap();
    // Before `fg_ref` arrives, `komaphone.animation.copyPrevious` waits (must NOT fall back to `image`).
    assert!(s.execute("komaphone.animation.copyPrevious", serde_json::json!({})).is_err());
    s.rooms.media.accept(&status, room_id, fg_ref, Arc::new(fg_bytes.clone())).unwrap();
    let doc = &s.active().unwrap().doc;
    assert_eq!(doc.layers.len(), 2);
    let bg_id = doc.layers[0].id;
    let l1_id = doc.layers[1].id;
    assert_eq!(s.active().unwrap().active_layer, Some(l1_id));
    let LayerContent::Raster(bg_surf) = &doc.layer(bg_id).unwrap().content else { panic!("raster") };
    assert!((bg_surf.pixel(10, 10)[1] - 160.0 / 255.0).abs() < 0.01);
    // Inherited background is the read-only baseline: undo cannot remove it.
    assert!(!s.undo());

    // When `foreground` is Some, passing composite `image` bytes to copy_previous_frame is rejected!
    assert!(copy_previous_frame(&mut s, &composite_bytes).is_err());
    // Command `komaphone.animation.copyPrevious` copies foreground-only while keeping Background visible.
    s.execute("komaphone.animation.copyPrevious", serde_json::json!({})).unwrap();
    let after = &s.active().unwrap().doc;
    assert_eq!(after.layers.len(), 3);
    assert!(after.layer(bg_id).unwrap().visible);
    let copied = after.layers.iter().find(|l| l.id != bg_id && l.id != l1_id).unwrap();
    let LayerContent::Raster(fg_surf) = &copied.content else { panic!("raster") };
    let px = fg_surf.pixel(10, 10);
    assert!((px[0] - 220.0 / 255.0).abs() < 0.01 && (px[3] - 128.0 / 255.0).abs() < 0.01);

    // Crash recovery: drop Session and reopen without media cache; `open_room_draft` works offline.
    s.flush_local_projects(Duration::from_secs(20)).unwrap();
    let saved_room = s.rooms.status.room.clone();
    drop(s);
    let mut restarted = Session::new();
    restarted.enable_local_projects(root.path().join("drafts.sqlite3"), Default::default()).unwrap();
    restarted.enable_rooms(root.path().join("rooms2.sqlite3"), Default::default()).unwrap();
    restarted.flush_local_projects(Duration::from_secs(20)).unwrap();
    restarted.rooms.status.paired = true;
    restarted.rooms.status.room = saved_room;
    restarted.rooms.status.profile = Some(person(0));
    assert!(restarted.is_enabled("komaphone.room.openDraft"));
    restarted.open_room_draft().unwrap();
    restarted.flush_local_projects(Duration::from_secs(20)).unwrap();
    assert_eq!(restarted.active().unwrap().doc.layers.len(), 3);

    // Invalid params on commands return Err cleanly (never panic).
    assert!(restarted.execute("komaphone.animation.copyPrevious", serde_json::json!("bad")).is_err());
    assert!(restarted.execute("komaphone.room.openDraft", serde_json::json!("bad")).is_err());
}

#[test]
fn pinned_animation_background_blocks_destructive_commands_and_allows_local_hide_lock_paint_and_guide() {
    let root = tempfile::tempdir().unwrap();
    let bytes = png(1536, 1024);
    let mut s = session(root.path(), &bytes);
    // Use round 0 so Guide mode is also enabled.
    s.rooms.status.room.as_mut().unwrap().round = 0;
    s.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().assignment.id.round = 0;
    s.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().assignment.id.chain = 0;
    s.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().reference = None;

    let bg_id = s.active().unwrap().doc.layers[0].id;
    let l1_id = s.active().unwrap().doc.layers[1].id;
    assert!(s.is_pinned_animation_background(bg_id));
    assert!(!s.is_pinned_animation_background(l1_id));

    // Merge down from Layer 1 into Background is blocked.
    assert!(s.execute("layer.mergeDown", serde_json::json!({})).is_err());
    assert!(s.execute("layer.mergeLayers", serde_json::json!({})).is_err());

    // Select Background and verify every forbidden command fails atomically.
    s.execute("layer.select", serde_json::json!({"layer": bg_id.0})).unwrap();
    let before = s.active().unwrap().doc.clone();
    let forbidden: Vec<(&str, serde_json::Value)> = vec![
        ("layer.delete", serde_json::json!({})),
        ("layer.new.layerFromBackground", serde_json::json!({})),
        ("layer.new.layerFromBackground", serde_json::json!({"ifPresent": true})),
        ("layer.arrange.bringForward", serde_json::json!({})),
        ("layer.arrange.bringToFront", serde_json::json!({})),
        ("layer.arrange.sendBackward", serde_json::json!({})),
        ("layer.arrange.sendToBack", serde_json::json!({})),
        ("layer.flattenImage", serde_json::json!({})),
        ("layer.mergeVisible", serde_json::json!({})),
        ("layer.groupLayers", serde_json::json!({})),
        ("layer.new.groupFromLayers", serde_json::json!({})),
        ("layer.renameLayer", serde_json::json!({"name": "Renamed"})),
        ("layer.setProps", serde_json::json!({"layer": bg_id.0, "opacity": 50.0})),
        ("layer.setProps", serde_json::json!({"layer": bg_id.0, "fill": 50.0})),
        ("layer.setProps", serde_json::json!({"layer": bg_id.0, "blend": "Multiply"})),
        ("layer.setProps", serde_json::json!({"layer": bg_id.0, "locks": {"transparency": false}})),
        ("layer.setProps", serde_json::json!({"layer": bg_id.0, "locks": {"position": false}})),
        ("layer.layerMask.revealAll", serde_json::json!({})),
    ];
    for (cmd, params) in forbidden {
        assert!(s.execute(cmd, params.clone()).is_err(), "{cmd} with {params} must be refused on pinned Background");
    }
    // Moving Layer 1 below Background is also refused.
    assert!(s.execute("layer.moveTo", serde_json::json!({"layer": l1_id.0, "target": bg_id.0, "position": "below"})).is_err());
    assert_eq!(*s.active().unwrap().doc, *before);

    // Local hide is allowed; `layer.delete.hiddenLayers` must still refuse deleting hidden Background.
    s.execute("layer.setProps", serde_json::json!({"layer": bg_id.0, "visible": false})).unwrap();
    assert!(!s.active().unwrap().doc.layer(bg_id).unwrap().visible);
    assert!(s.execute("layer.delete.hiddenLayers", serde_json::json!({})).is_err());
    s.execute("layer.setProps", serde_json::json!({"layer": bg_id.0, "visible": true})).unwrap();

    // Local lock toggle (`locks.all`) blocks pixel fill until unlocked.
    s.execute("layer.setProps", serde_json::json!({"layer": bg_id.0, "locks": {"all": true}})).unwrap();
    assert!(s.active().unwrap().doc.layer(bg_id).unwrap().locks.all);
    assert!(s.execute("edit.fill", serde_json::json!({"color": "#2244aa"})).is_err());
    s.execute("layer.setProps", serde_json::json!({"layer": bg_id.0, "locks": {"all": false, "pixels": false}})).unwrap();
    assert!(!s.active().unwrap().doc.layer(bg_id).unwrap().locks.all);
    assert!(s.active().unwrap().doc.is_background(bg_id), "unlocking edit lock must keep Background pinned/opaque");
    s.execute("edit.fill", serde_json::json!({"color": "#2244aa"})).unwrap();
    let LayerContent::Raster(bg_surf) = &s.active().unwrap().doc.layer(bg_id).unwrap().content else { panic!("raster") };
    assert!(bg_surf.pixel(0, 0)[2] > 0.6);

    // Guide mode works cleanly alongside the pinned Background layer (painting/clearing guide leaves Background intact).
    s.flush_local_projects(Duration::from_secs(20)).unwrap();
    s.execute("komaphone.animation.setGuideMode", serde_json::json!({"enabled": true})).unwrap();
    assert!(s.animation_guide_editing());
    assert!(s.is_pinned_animation_background(bg_id), "Background stays pinned outside scoped guide swap");
    s.execute("edit.fill", serde_json::json!({"color": "#00ff00"})).unwrap();
    assert!(s.animation_guide_has_content());
    s.execute("komaphone.animation.clearGuide", serde_json::json!({})).unwrap();
    assert!(!s.animation_guide_has_content());
    s.execute("komaphone.animation.setGuideMode", serde_json::json!({"enabled": false})).unwrap();
    assert!(!s.animation_guide_editing());
    assert!(s.is_pinned_animation_background(bg_id));
    assert_eq!(s.active().unwrap().doc.layers.len(), 2);
    let LayerContent::Raster(bg_after_guide) = &s.active().unwrap().doc.layer(bg_id).unwrap().content else { panic!("raster") };
    assert!(bg_after_guide.pixel(0, 0)[2] > 0.6 && bg_after_guide.pixel(0, 0)[1] < 0.4, "guide fill must not alter Background");
}

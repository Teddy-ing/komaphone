//! Consumer-side note authorization tests. A queue may outlive a room transition;
//! room IDs and phase epochs alone cannot identify a game.
use super::*;
use photocraft_party::room::{Assignment, MemberView, Phase, RevealedEntry, RoomView};
use photocraft_party::{CheckpointId, CheckpointRef, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef};

fn participant(index: u8) -> Participant {
    Participant {
        id: ParticipantId::new(&format!("{:032x}", index + 1)).unwrap(),
        device: DeviceId::new(&format!("{:032x}", index + 11)).unwrap(),
        display_name: format!("Artist {}", index + 1),
    }
}
fn game(number: u8) -> GameId {
    GameId::new(&format!("{number:032x}")).unwrap()
}
fn assignment(game: GameId, round: u8) -> Assignment {
    Assignment {
        id: AssignmentId { game, chain: 0, round },
        player: participant(round % 2).id,
        project: ProjectId::new(&format!("{:032x}", 100 + u16::from(round))).unwrap(),
    }
}
fn status(game: GameId) -> photocraft_room_client::ClientStatus {
    let checkpoint =
        CheckpointRef { id: CheckpointId::new(&"1".repeat(32)).unwrap(), asset: AssetRef { hash: AssetHash::new(&"1".repeat(64)).unwrap(), bytes: 100 } };
    photocraft_room_client::ClientStatus {
        profile: Some(participant(0)),
        room: Some(RoomView {
            id: RoomId::new(&"b".repeat(32)).unwrap(),
            revision: 30,
            epoch: 4,
            phase: Phase::Reveal,
            round: 3,
            mode: Mode::Animation { rotations: 2 },
            timer_ms: None,
            moderator: participant(0).id,
            members: (0..2).map(|index| MemberView { participant: participant(index), connected: true, ready: true }).collect(),
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: None,
            reveal: vec![
                RevealedEntry::Artwork {
                    assignment: assignment(game, 0),
                    revision: 1,
                    image: AssetRef { hash: AssetHash::new(&"2".repeat(64)).unwrap(), bytes: 100 },
                    checkpoint,
                    replay: Box::new(ReplayRef {
                        id: ReplayId::new(&"3".repeat(32)).unwrap(),
                        manifest: None,
                        baseline: checkpoint,
                        end_event: None,
                        event_count: 0,
                        duration_ms: 0,
                    }),
                    assets: vec![checkpoint.asset],
                    extent: None,
                },
                RevealedEntry::Missing { assignment: assignment(game, 1), reason: "Explicit skip".into() },
            ],
        }),
        ..Default::default()
    }
}

#[test]
fn next_game_same_room_and_epoch_prunes_previously_loaded_note_metadata() {
    let first = status(game(1));
    let room = first.room.as_ref().unwrap();
    let mut media = RoomMedia::default();
    media.accept_notes(&first, room.id, game(1), room.epoch, vec![(assignment(game(1), 0).id, "First game's instruction".into())]);
    assert!(media.notes_loaded(room.id, room.epoch));
    assert_eq!(media.notes.len(), 1);
    let second = status(game(2));
    assert_eq!(first.room.as_ref().unwrap().id, second.room.as_ref().unwrap().id);
    assert_eq!(first.room.as_ref().unwrap().epoch, second.room.as_ref().unwrap().epoch);
    media.reconcile(&second);
    assert!(media.notes.is_empty());
    assert!(!media.notes_loaded(room.id, room.epoch));
}

#[test]
fn delayed_previous_game_events_including_empty_notes_cannot_acknowledge_new_game() {
    let current = status(game(2));
    let room = current.room.as_ref().unwrap();
    for delayed in [vec![], vec![(assignment(game(1), 0).id, "Old event".into())]] {
        let mut media = RoomMedia::default();
        media.accept_notes(&current, room.id, game(1), room.epoch, delayed);
        assert!(media.notes.is_empty());
        assert!(!media.notes_loaded(room.id, room.epoch), "Even an empty old response cannot mark this game loaded");
    }
    let mut media = RoomMedia::default();
    let expected = vec![(assignment(game(2), 0).id, "Current instruction".into())];
    media.accept_notes(&current, room.id, game(2), room.epoch, expected.clone());
    media.accept_notes(&current, room.id, game(1), room.epoch, vec![]);
    assert_eq!(media.notes, expected);
    assert!(media.notes_loaded(room.id, room.epoch));
}

#[test]
fn missing_parts_foreign_assignments_and_invalid_text_cannot_enter_notes_cache() {
    let current = status(game(2));
    let room = current.room.as_ref().unwrap();
    for invalid in [
        vec![(assignment(game(1), 0).id, "Another game".into())],
        vec![(assignment(game(2), 1).id, "A missing part has no note".into())],
        vec![(assignment(game(2), 0).id, "x".repeat(photocraft_party::MAX_NOTE_BYTES + 1))],
        vec![(assignment(game(2), 0).id, "embedded\u{0000}control".into())],
    ] {
        let mut media = RoomMedia::default();
        media.accept_notes(&current, room.id, game(2), room.epoch, invalid);
        assert!(media.notes.is_empty());
        assert!(!media.notes_loaded(room.id, room.epoch));
    }
    let mut media = RoomMedia::default();
    media.accept_notes(&current, room.id, game(2), room.epoch, vec![]);
    assert!(media.notes.is_empty());
    assert!(media.notes_loaded(room.id, room.epoch), "An explicitly fetched empty current response is a valid completed load");
}

#[test]
fn membership_or_phase_loss_clears_loaded_notes_and_rejects_queued_responses() {
    let original = status(game(2));
    let room = original.room.as_ref().unwrap();
    for leave_membership in [false, true] {
        let mut media = RoomMedia::default();
        let notes = vec![(assignment(game(2), 0).id, "Private revealed metadata".into())];
        media.accept_notes(&original, room.id, game(2), room.epoch, notes.clone());
        let mut changed = original.clone();
        if leave_membership {
            changed.profile = Some(participant(2));
        } else {
            changed.room.as_mut().unwrap().phase = Phase::Drawing;
        }
        media.reconcile(&changed);
        assert!(media.notes.is_empty());
        assert!(!media.notes_loaded(room.id, room.epoch));
        media.accept_notes(&changed, room.id, game(2), room.epoch, notes);
        assert!(media.notes.is_empty());
        assert!(!media.notes_loaded(room.id, room.epoch));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn lru_decoded_cache_handles_over_42_animation_frames_and_lazily_redecodes() {
    use image::ImageEncoder;
    use photocraft_party::room::{Assignment, AssignmentView, MemberView, Reference, RevealedEntry, RoomView};
    use photocraft_party::{
        ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, DeviceId, Mode, Participant, ParticipantId,
        ProjectId, ReplayId, ReplayRef,
    };
    use sha2::{Digest, Sha256};

    let players = 8u8;
    let rotations = 1u8; // 8 chains × 8 rounds = 64 frames (> 42 frames at 6 MiB = 384 MiB RGBA8)
    let rounds = 8u8;
    let person = |i: u8| Participant {
        id: ParticipantId::new(&format!("{:032x}", i + 1)).unwrap(),
        device: DeviceId::new(&format!("{:032x}", i + 101)).unwrap(),
        display_name: format!("P{i}"),
    };
    let members: Vec<_> = (0..players).map(|i| MemberView { participant: person(i), connected: true, ready: true }).collect();
    let mut reveal = Vec::new();
    let mut blobs: Vec<(AssetRef, Arc<Vec<u8>>)> = Vec::new();
    let mut pixels = vec![0u8; (ANIMATION_WIDTH * ANIMATION_HEIGHT * 4) as usize];
    let frame_count = 44usize; // 44 × 6 MiB = 264 MiB > 192 MiB decoded cap & > 256 MiB old cap
    for idx in 0..frame_count {
        let chain = (idx / usize::from(rounds)) as u8;
        let round = (idx % usize::from(rounds)) as u8;
        let r = (idx * 5) as u8;
        for px in pixels.as_chunks_mut::<4>().0.iter_mut() {
            px.copy_from_slice(&[r, 20, 40, 255]);
        }
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(&mut encoded, image::codecs::png::CompressionType::Fast, image::codecs::png::FilterType::Sub)
            .write_image(&pixels, ANIMATION_WIDTH, ANIMATION_HEIGHT, image::ExtendedColorType::Rgba8)
            .unwrap();
        let hash = AssetHash::new(&format!("{:x}", Sha256::digest(&encoded))).unwrap();
        let asset = AssetRef { hash, bytes: encoded.len() as u64 };
        let cp = CheckpointRef { id: CheckpointId::new(&format!("{:032x}", idx + 10)).unwrap(), asset };
        reveal.push(RevealedEntry::Artwork {
            assignment: Assignment {
                id: AssignmentId { game: game(9), chain, round },
                player: person((chain + round) % players).id,
                project: ProjectId::new(&format!("{:032x}", idx + 500)).unwrap(),
            },
            revision: 1,
            image: asset,
            checkpoint: cp,
            replay: Box::new(ReplayRef {
                id: ReplayId::new(&format!("{:032x}", idx + 900)).unwrap(),
                manifest: None,
                baseline: cp,
                end_event: None,
                event_count: 0,
                duration_ms: 0,
            }),
            assets: vec![asset],
            extent: None,
        });
        blobs.push((asset, Arc::new(encoded)));
    }
    let room_id = RoomId::new(&"7".repeat(32)).unwrap();
    let st = photocraft_room_client::ClientStatus {
        profile: Some(person(0)),
        room: Some(RoomView {
            id: room_id,
            revision: 10,
            epoch: 2,
            phase: Phase::Reveal,
            round: rounds - 1,
            mode: Mode::Animation { rotations },
            timer_ms: None,
            moderator: person(0).id,
            members: members.clone(),
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: None,
            reveal,
        }),
        ..Default::default()
    };
    let mut media = RoomMedia::default();
    for (asset, bytes) in &blobs {
        media.accept(&st, room_id, *asset, Arc::clone(bytes)).unwrap();
    }
    let decoded_bytes: usize = media.images.values().map(|img| img.rgba.len()).sum();
    assert!(decoded_bytes <= MAX_DECODED_IMAGE_BYTES);
    assert!(media.images.len() < frame_count, "expected LRU eviction of decoded frames");
    for (asset, _) in &blobs {
        assert!(media.has_image(asset.hash), "compressed PNG must remain retained");
    }
    // Re-decode the earliest (evicted) frame lazily and confirm exact pixel value.
    let first = blobs[0].0.hash;
    assert!(!media.images.contains_key(&first));
    let redecoded = media.decoded_image(first).expect("lazy re-decode should succeed");
    assert_eq!((redecoded.width, redecoded.height), (ANIMATION_WIDTH, ANIMATION_HEIGHT));
    assert_eq!(&redecoded.rgba[..4], &[0, 20, 40, 255]);
    assert!(media.images.contains_key(&first));

    // Also confirm incoming Animation guide PNG (1536×1024 RGBA8) is accepted alongside previous frame.
    let draw_st = photocraft_room_client::ClientStatus {
        profile: Some(person(1)),
        room: Some(RoomView {
            id: room_id,
            revision: 11,
            epoch: 3,
            phase: Phase::Drawing,
            round: 1,
            mode: Mode::Animation { rotations: 1 },
            timer_ms: None,
            moderator: person(0).id,
            members,
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: Some(AssignmentView {
                assignment: Assignment {
                    id: AssignmentId { game: game(10), chain: 0, round: 1 },
                    player: person(1).id,
                    project: ProjectId::new(&format!("{:032x}", 9999)).unwrap(),
                },
                submitted: false,
                reference: Some(Reference::Animation { image: blobs[0].0, note: String::new(), guide: Some(blobs[1].0), foreground: None }),
                background: None,
            }),
            reveal: vec![],
        }),
        ..Default::default()
    };
    media.accept(&draw_st, room_id, blobs[1].0, Arc::clone(&blobs[1].1)).unwrap();
    assert!(media.decoded_image(blobs[1].0.hash).is_some());
}

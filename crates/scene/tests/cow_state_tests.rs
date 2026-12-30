//! Exhaustive tests for `CowMap`, `CowEventLog`, and COW structural sharing in `WorldState`.
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::time::Instant;

use photocraft_scene::shared::cow_events::{CHUNK_SIZE, CowEventLog};
use photocraft_scene::shared::cow_map::CowMap;
use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, Error, Limits, MAX_EVENT_PAGE, OpId, ReviewState, Tour, TourStop, WorldOp, WorldState};
use photocraft_scene::{Camera, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, Wide};

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

fn canvas_id(n: u128) -> CanvasId {
    CanvasId::new(&hex32(n)).unwrap()
}

fn owner_id(n: u128) -> OwnerId {
    OwnerId::new(&hex32(n)).unwrap()
}

fn device_id(n: u128) -> DeviceId {
    DeviceId::new(&hex32(n)).unwrap()
}

fn op_id(n: u128) -> OpId {
    OpId::new(&hex32(n)).unwrap()
}

fn stroke_id(n: u128) -> StrokeId {
    StrokeId::new(&hex32(n)).unwrap()
}

fn make_stroke(canvas: CanvasId, owner: OwnerId, n: u128) -> Stroke {
    let x = ((n % 512) as f64) * 2.0;
    let y = (((n / 512) % 512) as f64) * 2.0;
    Stroke {
        id: stroke_id(n),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: vec![[x, y], [x + 5.0, y + 3.0]],
        width: 4.0,
        color: Srgba { rgba: [0.2, 0.4, 0.6, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: (n % 8) as u8,
        preserve_alpha: false,
    }
}

fn make_add_stroke_op(canvas: CanvasId, author: OwnerId, device: DeviceId, rev: u64, seq: u64, n: u128) -> AcceptedOp {
    AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: op_id(n),
            canvas,
            author,
            device,
            sequence: seq,
            authority_epoch: 1,
            action: Edit::AddStroke { stroke: make_stroke(canvas, author, n) },
        },
    }
}

#[derive(Clone, Copy)]
struct Actor {
    canvas: CanvasId,
    author: OwnerId,
    device: DeviceId,
}

fn make_visibility_op(actor: Actor, rev: u64, seq: u64, op_n: u128, target: StrokeId, visible: bool) -> AcceptedOp {
    AcceptedOp {
        revision: rev,
        op: WorldOp {
            id: op_id(op_n),
            canvas: actor.canvas,
            author: actor.author,
            device: actor.device,
            sequence: seq,
            authority_epoch: 1,
            action: Edit::SetStrokeVisible { stroke: target, visible },
        },
    }
}

#[test]
fn cow_map_sequential_insert_and_reverse_delete_match_btree_map() {
    let mut cow = CowMap::new();
    let mut reference = BTreeMap::new();
    for i in 0..2000u32 {
        assert_eq!(cow.insert(i, i * 3 + 1), reference.insert(i, i * 3 + 1));
    }
    assert_eq!(cow.len(), 2000);
    assert!(!cow.is_empty());
    assert_eq!(cow.first_key_value(), Some((&0, &1)));
    assert_eq!(cow.last_key_value(), Some((&1999, &(1999 * 3 + 1))));

    // Verify sorted iteration order across iter, iter_arc, keys, values, and IntoIterator for &CowMap.
    let expected_pairs: Vec<(u32, u32)> = reference.iter().map(|(&k, &v)| (k, v)).collect();
    let actual_pairs: Vec<(u32, u32)> = cow.iter().map(|(&k, &v)| (k, v)).collect();
    assert_eq!(actual_pairs, expected_pairs);
    assert_eq!(cow.iter().len(), 2000);
    assert_eq!(cow.iter_arc().map(|(&k, v)| (k, **v)).collect::<Vec<_>>(), expected_pairs);
    assert_eq!(cow.keys().copied().collect::<Vec<_>>(), reference.keys().copied().collect::<Vec<_>>());
    assert_eq!(cow.values().copied().collect::<Vec<_>>(), reference.values().copied().collect::<Vec<_>>());
    assert_eq!((&cow).into_iter().map(|(&k, &v)| (k, v)).collect::<Vec<_>>(), expected_pairs);

    // Reverse deletion of every entry.
    for i in (0..2000u32).rev() {
        assert_eq!(cow.remove(&i), reference.remove(&i));
        assert_eq!(cow.len(), reference.len());
    }
    assert!(cow.is_empty());
    assert_eq!(cow.first_key_value(), None);
    assert_eq!(cow.last_key_value(), None);
}

#[test]
fn cow_map_reverse_insert_and_random_mutations_match_btree_map() {
    let mut cow = CowMap::new();
    let mut reference = BTreeMap::new();
    for i in (0..2000u32).rev() {
        assert_eq!(cow.insert(i, format!("val-{i}")), reference.insert(i, format!("val-{i}")));
    }
    assert_eq!(cow.len(), 2000);
    assert_eq!(cow.iter().map(|(&k, v)| (k, v.clone())).collect::<BTreeMap<_, _>>(), reference);

    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_u32 = || {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        (rng >> 32) as u32
    };
    for step in 0..4000u32 {
        let key = next_u32() % 2400;
        match step % 4 {
            0 => {
                let val = format!("ins-{step}-{key}");
                assert_eq!(cow.insert(key, val.clone()), reference.insert(key, val));
            }
            1 => {
                assert_eq!(cow.get(&key), reference.get(&key));
                assert_eq!(cow.contains_key(&key), reference.contains_key(&key));
                assert_eq!(cow.get_key_value(&key), reference.get_key_value(&key));
            }
            2 => {
                let c = cow.get_mut(&key);
                let r = reference.get_mut(&key);
                assert_eq!(c.is_some(), r.is_some());
                if let (Some(cv), Some(rv)) = (c, r) {
                    cv.push_str("+m");
                    rv.push_str("+m");
                }
            }
            _ => {
                assert_eq!(cow.remove(&key), reference.remove(&key));
            }
        }
    }
    assert_eq!(cow.len(), reference.len());
    assert_eq!(cow.to_btree_map(), reference);
    assert_eq!(cow.clone().into_iter().collect::<BTreeMap<_, _>>(), reference);
}

#[test]
fn cow_map_structural_sharing_and_miss_non_copying() {
    let mut base: CowMap<u32, String> = (0..2000u32).map(|i| (i, format!("entry-{i}"))).collect();
    let cloned = base.clone();
    assert!(base.root_ptr_eq(&cloned));
    assert_eq!(base, cloned);

    // Missing get_mut and missing remove must NOT copy nodes or break root sharing.
    assert_eq!(base.get_mut(&999_999), None);
    assert_eq!(base.remove(&999_999), None);
    assert!(base.root_ptr_eq(&cloned), "miss must not trigger COW path copy");

    // Mutating one key copies only its path and its value Arc; untouched entries share exact Arcs.
    let untouched_a = Arc::clone(cloned.get_arc(&10).unwrap());
    let untouched_b = Arc::clone(cloned.get_arc(&1990).unwrap());
    let touched_before = Arc::clone(cloned.get_arc(&1000).unwrap());

    *base.get_mut(&1000).unwrap() = "mutated-1000".to_owned();
    assert!(!base.root_ptr_eq(&cloned));
    assert_ne!(base, cloned);
    assert_eq!(base[&1000], "mutated-1000");
    assert_eq!(cloned[&1000], "entry-1000");
    assert!(!Arc::ptr_eq(base.get_arc(&1000).unwrap(), &touched_before));
    assert!(Arc::ptr_eq(base.get_arc(&10).unwrap(), &untouched_a), "untouched key 10 must share Arc<V>");
    assert!(Arc::ptr_eq(base.get_arc(&1990).unwrap(), &untouched_b), "untouched key 1990 must share Arc<V>");

    // Inserting a brand-new key also preserves untouched value Arcs.
    let before_insert = base.clone();
    assert_eq!(base.insert(2000, "entry-2000".to_owned()), None);
    assert!(!base.root_ptr_eq(&before_insert));
    assert!(Arc::ptr_eq(base.get_arc(&10).unwrap(), &untouched_a));
    assert_eq!(before_insert.get(&2000), None);
}

#[test]
fn cow_map_range_matches_btree_map_across_all_bound_kinds() {
    let reference: BTreeMap<u32, u32> = (0..500u32).map(|i| (i * 2, i * 10)).collect();
    let cow = CowMap::from_btree_map(reference.clone());

    let queries: Vec<(Bound<u32>, Bound<u32>)> = vec![
        (Bound::Unbounded, Bound::Unbounded),
        (Bound::Included(0), Bound::Included(998)),
        (Bound::Included(60), Bound::Included(140)),
        (Bound::Included(61), Bound::Included(139)),
        (Bound::Excluded(60), Bound::Excluded(140)),
        (Bound::Excluded(61), Bound::Excluded(139)),
        (Bound::Included(60), Bound::Excluded(60)),
        (Bound::Excluded(60), Bound::Included(60)),
        (Bound::Included(60), Bound::Included(60)),
        (Bound::Included(61), Bound::Included(61)),
        (Bound::Included(990), Bound::Unbounded),
        (Bound::Unbounded, Bound::Excluded(20)),
        (Bound::Included(1000), Bound::Included(2000)),
        (Bound::Unbounded, Bound::Excluded(0)),
    ];

    for (start, end) in queries {
        let actual: Vec<(u32, u32)> = cow.range((start, end)).map(|(&k, &v)| (k, v)).collect();
        let expected: Vec<(u32, u32)> = if matches!((start, end), (Bound::Excluded(a), Bound::Included(b)) if a == b) {
            Vec::new()
        } else {
            reference.range((start, end)).map(|(&k, &v)| (k, v)).collect()
        };
        assert_eq!(actual, expected, "range mismatch for ({start:?}, {end:?})");
    }

    // Inverted range must return empty instead of panicking.
    assert!(cow.range((Bound::Included(500), Bound::Included(100))).next().is_none());
    assert!(cow.range((Bound::Excluded(500), Bound::Excluded(500))).next().is_none());
}

#[test]
fn cow_map_serde_debug_and_eq_match_btree_map() {
    let mut btree = BTreeMap::new();
    let mut cow = CowMap::new();
    for i in [42u32, 7, 1000, 1, 99, 500, 16, 31, 32, 63, 64, 255] {
        let k = format!("k_{i:04}");
        let v = format!("v_{i}");
        btree.insert(k.clone(), v.clone());
        cow.insert(k, v);
    }

    // Byte-for-byte identical JSON serialization.
    let btree_json = serde_json::to_vec(&btree).unwrap();
    let cow_json = serde_json::to_vec(&cow).unwrap();
    assert_eq!(cow_json, btree_json, "CowMap JSON must be byte-identical to BTreeMap");

    // Round-trip deserialize from BTreeMap JSON into CowMap.
    let decoded: CowMap<String, String> = serde_json::from_slice(&btree_json).unwrap();
    assert_eq!(decoded, cow);
    assert_eq!(format!("{cow:?}"), format!("{btree:?}"));
    assert_eq!(cow["k_0042"], "v_42");
}

#[test]
#[should_panic]
fn cow_map_index_missing_key_panics_like_btree_map() {
    let mut map: CowMap<u32, u32> = CowMap::new();
    map.insert(1, 10);
    let _ = map[&2];
}

#[test]
fn cow_map_iter_mut_and_values_mut_preserve_lazy_cow_isolation() {
    // Empty map iter_mut / values_mut.
    let mut empty: CowMap<u32, String> = CowMap::new();
    assert_eq!(empty.iter_mut().len(), 0);
    assert!(empty.iter_mut().next().is_none());
    assert_eq!(empty.values_mut().len(), 0);
    assert!(empty.values_mut().next().is_none());

    // Multi-level tree (2000 entries): values_mut().next() only isolates the visited first value
    // while keeping unvisited entries structurally shared with existing clones.
    let mut map: CowMap<u32, String> = (0..2000u32).map(|i| (i, format!("v-{i}"))).collect();
    let snapshot = map.clone();
    let unvisited_arc = Arc::clone(snapshot.get_arc(&1999).unwrap());
    let first_arc_before = Arc::clone(snapshot.get_arc(&0).unwrap());

    if let Some(first) = map.values_mut().next() {
        first.push_str("-edited");
    }
    assert_eq!(map[&0], "v-0-edited");
    assert_eq!(snapshot[&0], "v-0");
    assert!(!Arc::ptr_eq(map.get_arc(&0).unwrap(), &first_arc_before));
    assert!(Arc::ptr_eq(map.get_arc(&1999).unwrap(), &unvisited_arc), "unvisited entry must remain structurally shared");

    // Full iter_mut + (&mut map) traversal visits all 2000 keys in strict sorted order and keeps snapshot isolated.
    let mut seen_keys = Vec::with_capacity(2000);
    let mut it = map.iter_mut();
    assert_eq!(it.len(), 2000);
    for (k, v) in &mut it {
        seen_keys.push(*k);
        v.push_str("+all");
    }
    assert_eq!(it.len(), 0);
    assert_eq!(seen_keys, (0..2000u32).collect::<Vec<_>>());
    assert_eq!(map[&0], "v-0-edited+all");
    assert_eq!(map[&1999], "v-1999+all");
    assert_eq!(snapshot[&0], "v-0");
    assert_eq!(snapshot[&1999], "v-1999");

    // ValuesMut full traversal + ExactSizeIterator.
    let mut vm = map.values_mut();
    assert_eq!(vm.len(), 2000);
    let mut count = 0usize;
    for v in &mut vm {
        v.push('!');
        count += 1;
    }
    assert_eq!(count, 2000);
    assert_eq!(vm.len(), 0);
    assert_eq!(map[&42], "v-42+all!");
    assert_eq!(snapshot[&42], "v-42");
}

#[test]
fn cow_event_log_multichunk_fork_sealing_and_serde_parity() {
    let c = canvas_id(10);
    let a = owner_id(11);
    let d = device_id(12);

    let mut log = CowEventLog::new();
    let mut reference = Vec::new();
    for i in 1..=1200u64 {
        let op = make_add_stroke_op(c, a, d, i, i, u128::from(i));
        log.push(op.clone());
        reference.push(op);
    }
    assert_eq!(log.len(), 1200);
    assert_eq!(log.chunk_count(), 1200usize.div_ceil(CHUNK_SIZE));

    // Fork mid-chunk (chunk 4 currently has 1200 - 1024 = 176 items < 256).
    let mut forked = log.clone();
    assert!(log.chunk_ptr_eq(&forked, 0));
    assert!(log.chunk_ptr_eq(&forked, 4));

    // Pushing onto forked seals chunk 4 (shared) and starts chunk 5 without cloning prior ops.
    let op_1201 = make_add_stroke_op(c, a, d, 1201, 1201, 1201);
    forked.push(op_1201.clone());
    assert_eq!(forked.len(), 1201);
    assert_eq!(forked.chunk_count(), 6);
    assert_eq!(log.len(), 1200);
    assert_eq!(log.chunk_count(), 5);
    assert!(log.chunk_ptr_eq(&forked, 4), "sealed chunk 4 must remain shared");

    // Second push on forked appends in-place to newly unshared chunk 5!
    let op_1202 = make_add_stroke_op(c, a, d, 1202, 1202, 1202);
    forked.push(op_1202.clone());
    assert_eq!(forked.chunk_count(), 6, "unshared tail chunk must append in-place");

    // Logical equality ignores differing chunk boundaries.
    let mut linear = CowEventLog::new();
    for op in &reference {
        linear.push(op.clone());
    }
    linear.push(op_1201.clone());
    linear.push(op_1202.clone());
    assert_eq!(linear.chunk_count(), 5);
    assert_eq!(forked.chunk_count(), 6);
    assert_eq!(forked, linear, "PartialEq must compare logical sequences across different chunk splits");

    // Exact byte-for-byte JSON array serialization parity with Vec<AcceptedOp>.
    let mut expected_vec = reference.clone();
    expected_vec.push(op_1201);
    expected_vec.push(op_1202);
    let log_json = serde_json::to_vec(&forked).unwrap();
    let vec_json = serde_json::to_vec(&expected_vec).unwrap();
    assert_eq!(log_json, vec_json);
    let decoded: CowEventLog = serde_json::from_slice(&vec_json).unwrap();
    assert_eq!(decoded, forked);

    // ExactSizeIterator crossing both 256-boundaries and fork-sealed boundary (1200 -> 1201).
    let mut iter = forked.iter_range(250, 1202).unwrap();
    assert_eq!(iter.len(), 952);
    assert_eq!(iter.size_hint(), (952, Some(952)));
    let mut idx = 250usize;
    while let Some(ev) = iter.next() {
        assert_eq!(ev, &expected_vec[idx]);
        idx += 1;
        assert_eq!(iter.len(), 1202 - idx);
    }
    assert_eq!(idx, 1202);
    assert_eq!(iter.len(), 0);
    assert!(iter.next().is_none());
}

fn build_forked_650_world() -> (WorldState, Vec<WorldState>, u64) {
    let c = canvas_id(20);
    let alice = owner_id(21);
    let bob = owner_id(22);
    let dev_a = device_id(23);
    let dev_b = device_id(24);

    let mut world = WorldState::new(c, alice, "EventsWorld".into()).unwrap();
    let mut seq_a = 0u64;
    let mut seq_b = 0u64;
    let mut snapshots = Vec::new();

    for rev in 1..=650u64 {
        let (author, dev, seq) = if rev % 2 == 0 {
            seq_a += 1;
            (alice, dev_a, seq_a)
        } else {
            seq_b += 1;
            (bob, dev_b, seq_b)
        };
        world.apply(&make_add_stroke_op(c, author, dev, rev, seq, u128::from(rev) + 1000)).unwrap();
        // Keep snapshots alive to force fork-sealed chunk boundaries at revs 200 and 300.
        if rev == 200 || rev == 300 {
            snapshots.push(world.clone());
        }
    }
    (world, snapshots, seq_a)
}

#[test]
fn world_state_events_after_and_iter_events_after_cross_boundaries() {
    let (world, snapshots, _) = build_forked_650_world();
    assert_eq!(snapshots.len(), 2);

    // 1. events_after pagination loop visits every single revision 1..=650 in exact order.
    let mut collected = Vec::new();
    let mut after = 0u64;
    while after < world.revision {
        let page = world.events_after(after, MAX_EVENT_PAGE).unwrap();
        assert!(!page.is_empty());
        for ev in page {
            collected.push(ev.revision);
            after = ev.revision;
        }
    }
    assert_eq!(collected, (1..=650u64).collect::<Vec<_>>());
    assert_eq!(world.events_after(650, MAX_EVENT_PAGE).unwrap().len(), 0);
    assert_eq!(world.events_after(651, MAX_EVENT_PAGE), Err(Error::Invalid("event page")));
    assert_eq!(world.events_after(0, 0), Err(Error::Invalid("event page")));
    assert_eq!(world.events_after(0, MAX_EVENT_PAGE + 1), Err(Error::Invalid("event page")));

    // 2. iter_events_after crosses chunk (256) and fork-sealed (200, 300) boundaries in one pass.
    let iter = world.iter_events_after(190, 200).unwrap();
    assert_eq!(iter.len(), 200);
    let revs: Vec<u64> = iter.map(|ev| ev.revision).collect();
    assert_eq!(revs, (191..=390u64).collect::<Vec<_>>());

    // iter_events_after supports > MAX_EVENT_PAGE and 0 cleanly.
    let all_iter = world.iter_events_after(0, usize::MAX).unwrap();
    assert_eq!(all_iter.len(), 650);
    assert_eq!(world.iter_events_after(650, 10).unwrap().len(), 0);
    assert_eq!(world.iter_events_after(0, 0).unwrap().len(), 0);
    assert!(world.iter_events_after(651, 10).is_err());
}

#[test]
fn world_state_event_at_review_and_checkpoint_base_revision() {
    let c = canvas_id(20);
    let alice = owner_id(21);
    let dev_a = device_id(23);
    let (world, _snapshots, mut seq_a) = build_forked_650_world();

    // 1. event_at exact lookups across boundaries and out-of-range checks.
    assert_eq!(world.event_at(0), None);
    for rev in [1u64, 200, 201, 256, 257, 300, 301, 650] {
        assert_eq!(world.event_at(rev).map(|e| e.revision), Some(rev));
    }
    assert_eq!(world.event_at(651), None);

    // 2. ReviewState::changes crosses chunk + fork boundaries without short-paging.
    let mut review = ReviewState::first_visit(c, alice, 180).unwrap();
    review.begin(world.revision).unwrap();
    let page = review.changes(&world, 180, 150, None, true).unwrap();
    assert_eq!(page.scanned_through, 330, "ReviewState::changes must scan full requested page across fork/chunk boundaries");
    assert_eq!(page.changes.len(), 150);

    // 3. Checkpoint-backed WorldState base_revision handling for event_at / iter_events_after.
    let mut from_ckpt = WorldState::from_checkpoint(world.to_checkpoint()).unwrap();
    assert_eq!(from_ckpt.base_revision(), 650);
    assert_eq!(from_ckpt.event_at(650), None);
    assert!(from_ckpt.iter_events_after(649, 10).is_err());
    assert_eq!(from_ckpt.iter_events_after(650, 10).unwrap().len(), 0);
    seq_a += 1;
    from_ckpt.apply(&make_add_stroke_op(c, alice, dev_a, 651, seq_a, 9999)).unwrap();
    assert_eq!(from_ckpt.event_at(650), None);
    assert_eq!(from_ckpt.event_at(651).map(|e| e.revision), Some(651));
    assert_eq!(from_ckpt.iter_events_after(650, 10).unwrap().len(), 1);
}

#[test]
fn world_state_15k_structural_sharing_hash_parity_and_fast_cow_apply() {
    let c = canvas_id(30);
    let author = owner_id(31);
    let device = device_id(32);

    let mut world = WorldState::with_limits(c, author, "Mural15k".into(), Limits::default()).unwrap();
    let mut forks = Vec::new();
    let total_strokes = 15_000u64;
    for rev in 1..=total_strokes {
        let op = make_add_stroke_op(c, author, device, rev, rev, u128::from(rev) + 100_000);
        world.apply(&op).unwrap();
        // Force periodic fork-sealed chunks inside the 15k log.
        if rev == 500 || rev == 7_500 || rev == 14_900 {
            forks.push(world.clone());
        }
    }
    // Also exercise tours and visibility toggle.
    let tour_id = photocraft_scene::shared::TourId::new(&hex32(777)).unwrap();
    let tour = Tour {
        id: tour_id,
        canvas: c,
        name: "Overview".into(),
        revision: 0,
        stops: vec![TourStop {
            camera: Camera { canvas: c, region: RegionKey::default(), offset: [Wide(0), Wide(0)], zoom: 1.0 },
            travel_ms: 0,
            pause_ms: 500,
            target: None,
        }],
    };
    let rev_tour = total_strokes + 1;
    world
        .apply(&AcceptedOp {
            revision: rev_tour,
            op: WorldOp {
                id: op_id(200_001),
                canvas: c,
                author,
                device,
                sequence: rev_tour,
                authority_epoch: 1,
                action: Edit::PutTour { tour, expected_revision: 0 },
            },
        })
        .unwrap();

    // Verify canonical_hash & checkpoint round-trip parity between forked world and fresh replayed world.
    let replayed = world.replay_to(world.revision).unwrap();
    assert_eq!(world, replayed);
    assert_eq!(world.canonical_hash().unwrap(), replayed.canonical_hash().unwrap());
    assert_eq!(serde_json::to_vec(&world).unwrap(), serde_json::to_vec(&replayed).unwrap());

    let ckpt = world.to_checkpoint();
    let ckpt_replayed = replayed.to_checkpoint();
    assert_eq!(ckpt.state_hash().unwrap(), ckpt_replayed.state_hash().unwrap());
    let restored = WorldState::from_checkpoint(ckpt.clone()).unwrap();
    assert_eq!(restored.to_checkpoint().state_hash().unwrap(), ckpt.state_hash().unwrap());
    assert_eq!(restored.strokes.len(), 15_000);

    // Proof of O(log N) COW structural sharing on Arc::make_mut + apply at 15,000 strokes:
    let base_arc = Arc::new(world);
    let pinned_reader = Arc::clone(&base_arc); // holds refcount = 2 so Arc::make_mut MUST clone WorldState!

    let sample_untouched_ids = [stroke_id(100_001), stroke_id(107_500), stroke_id(114_999)];
    let untouched_arcs_before: Vec<_> = sample_untouched_ids.iter().map(|id| Arc::clone(pinned_reader.strokes.get_arc(id).unwrap())).collect();
    let target_undo_id = stroke_id(105_000);
    let target_arc_before = Arc::clone(pinned_reader.strokes.get_arc(&target_undo_id).unwrap());

    let mut working = base_arc;
    let t0 = Instant::now();
    // 1. Optimistic AddStroke on shared 15k Arc<WorldState>.
    let add_rev = rev_tour + 1;
    let add_op = make_add_stroke_op(c, author, device, add_rev, add_rev, 300_001);
    Arc::make_mut(&mut working).apply(&add_op).unwrap();

    // 2. Re-pin (simulate worker handoff) + Undo via SetStrokeVisible on shared 15k Arc<WorldState>.
    let after_add_reader = Arc::clone(&working);
    let undo_rev = add_rev + 1;
    let undo_op = make_visibility_op(Actor { canvas: c, author, device }, undo_rev, undo_rev, 300_002, target_undo_id, false);
    Arc::make_mut(&mut working).apply(&undo_op).unwrap();
    let elapsed_cow = t0.elapsed();

    // Untouched strokes MUST share the exact same Arc<SharedStroke> allocations!
    for (id, before_arc) in sample_untouched_ids.iter().zip(&untouched_arcs_before) {
        let after_arc = working.strokes.get_arc(id).unwrap();
        assert!(Arc::ptr_eq(before_arc, after_arc), "untouched stroke {id:?} was deep-cloned instead of structurally shared!");
    }
    // Touched stroke MUST be isolated from pinned_reader & after_add_reader.
    let target_arc_after = working.strokes.get_arc(&target_undo_id).unwrap();
    assert!(!Arc::ptr_eq(&target_arc_before, target_arc_after));
    assert!(pinned_reader.strokes[&target_undo_id].visible);
    assert!(after_add_reader.strokes[&target_undo_id].visible);
    assert!(!working.strokes[&target_undo_id].visible);

    // Performance sanity check: 2 shared COW Arc::make_mut + apply ops on 15k strokes must stay fast
    // (well below 100ms even in unoptimized debug builds; O(N) deep-clone takes hundreds of ms).
    assert!(elapsed_cow.as_millis() < 250, "2 COW Arc::make_mut+apply operations on 15k WorldState took too long: {elapsed_cow:?}");

    // Keep forks alive until end of test so fork-sealing refcounts were genuinely > 1.
    assert_eq!(forks.len(), 3);
}

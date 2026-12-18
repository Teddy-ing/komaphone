#!/usr/bin/env python3
"""Synthetic, local-only populated recovery receipt regressions."""
import contextlib
import copy
import importlib.util
import json
import pathlib
import shutil
import sqlite3
import tempfile
import unittest
import zlib

spec = importlib.util.spec_from_file_location("receipt", pathlib.Path(__file__).with_name("content-receipt.py"))
receipt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receipt)
ROOM, GAME, CANVAS, AUTHOR = (f"{number:032x}" for number in range(1, 5))
PRIVATE = "PRIVATE_LABEL_OR_AUTHORITY_MUST_NOT_APPEAR"


class ContentReceiptTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.database = pathlib.Path(self.temporary.name) / "fixture.sqlite3"
        image = b"synthetic accepted image bytes"
        asset = {"hash": receipt.sha(image), "bytes": len(image)}
        value = {"assignment": {"game": GAME, "round": 0, "chain": 0}, "author": AUTHOR,
                 "assets": [asset], "image": asset, "note": PRIVATE}
        state = {"id": ROOM, "game": GAME, "revision": 8, "phase": "reveal",
                 "entries": [{"kind": "submitted", "value": value}], "private_label": PRIVATE,
                 "members": [{"connected": True, "private_label": PRIVATE}], "waiting": [], "last_now_ms": 100}
        world = {"canvas": CANVAS, "revision": 1, "name": PRIVATE, "strokes": {"s1": {"points": [1, 2]}}, "media": {}, "tours": {}}
        with contextlib.closing(sqlite3.connect(self.database)) as db:
            with db:
                db.executescript('''CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB);
                CREATE TABLE archives(room TEXT,revision INTEGER,snapshot BLOB,PRIMARY KEY(room,revision));
                CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT,actor TEXT,hash TEXT,total INTEGER,received INTEGER,complete INTEGER,data BLOB);
                CREATE TABLE worlds(id TEXT PRIMARY KEY,revision INTEGER,state BLOB,hash TEXT);
                CREATE TABLE world_events(canvas TEXT,revision INTEGER,body BLOB,hash TEXT,PRIMARY KEY(canvas,revision));
                CREATE TABLE world_members(canvas TEXT,profile TEXT,epoch INTEGER,active INTEGER,PRIMARY KEY(canvas,profile));
                CREATE TABLE world_media_sources(source_key TEXT PRIMARY KEY,body BLOB,hash TEXT);
                CREATE TABLE world_blobs(canvas TEXT,hash TEXT,total INTEGER,data BLOB,PRIMARY KEY(canvas,hash));
                CREATE TABLE world_trash(canvas TEXT PRIMARY KEY,deleted_at_ms INTEGER,owner_epoch INTEGER);
                CREATE TABLE receipts(actor TEXT,id TEXT,hash TEXT,response BLOB,PRIMARY KEY(actor,id));''')
            with db:
                db.execute("INSERT INTO rooms VALUES(?,?)", (ROOM, receipt.encoded(state)))
                db.execute("INSERT INTO archives VALUES(?,?,?)", (ROOM, 8, receipt.encoded(state)))
                db.execute("INSERT INTO objects VALUES(1,?,?,?,?,?,?,?)", (ROOM, AUTHOR, asset["hash"], len(image), len(image), 1, image))
                body = receipt.encoded(world)
                db.execute("INSERT INTO worlds VALUES(?,?,?,?)", (CANVAS, 1, body, receipt.sha(body)))
                event = b'{"revision":1}'
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 1, event, receipt.sha(event)))
                db.execute("INSERT INTO world_members VALUES(?,?,1,1)", (CANVAS, AUTHOR))
                source = b'{"synthetic_source":1}'
                db.execute("INSERT INTO world_media_sources VALUES(?,?,?)", ("source", source, receipt.sha(source)))
                db.execute("INSERT INTO world_blobs VALUES(?,?,?,?)", (CANVAS, receipt.sha(image), len(image), image))
                db.execute("INSERT INTO world_trash VALUES(?,1,2)", (CANVAS,))
                db.execute("INSERT INTO receipts VALUES(?,?,?,?)", (AUTHOR, "request", "hash", PRIVATE.encode()))
        export = {"room": ROOM, "game": GAME, "authors": 1, "acceptedEntries": 1, "files": [PRIVATE],
                  "art": [{"assignment": value["assignment"], "image": asset}]}
        self.expected = {"schema": 1, "games": [receipt.game_expectation(export)],
                         "canvases": [{"canvas": CANVAS, "revision": 1, "stroke_count": 1}]}

    def inspect(self):
        return receipt.inspect(self.database, self.expected, True)

    def test_populated_content_copy_matches_and_receipt_does_not_disclose_data(self):
        before = receipt.sha(self.database.read_bytes())
        observed = self.inspect()
        self.assertEqual(len(observed["tables"]), 10)
        self.assertEqual(observed["matched_games"], [GAME])
        self.assertEqual(observed["matched_canvases"], [CANVAS])
        self.assertNotIn(PRIVATE, json.dumps(observed))
        self.assertNotIn(AUTHOR, json.dumps(observed))
        self.assertEqual(before, receipt.sha(self.database.read_bytes()))
        destination = self.database.with_name("restored.sqlite3")
        shutil.copyfile(self.database, destination)
        self.assertEqual(observed, receipt.inspect(destination, self.expected, True))

    def test_previously_uncompared_content_changes_are_detected(self):
        before = self.inspect()
        changes = {
            "world_media_sources": ("UPDATE world_media_sources SET body=?,hash=?", (b"changed", receipt.sha(b"changed"))),
            "world_blobs": ("UPDATE world_blobs SET data=?,hash=?,total=?", (b"changed", receipt.sha(b"changed"), 7)),
            "world_trash": ("UPDATE world_trash SET owner_epoch=3", ()),
            "receipts": ("UPDATE receipts SET response=?", (b"changed",)),
        }
        for table, (sql, args) in changes.items():
            with self.subTest(table=table):
                with contextlib.closing(sqlite3.connect(self.database)) as db:
                    with db:
                        db.execute(sql, args)
                self.assertNotEqual(before["tables"][table], self.inspect()["tables"][table])

    def test_corrupt_completed_object_is_rejected(self):
        with contextlib.closing(sqlite3.connect(self.database)) as db:
            with db:
                db.execute("UPDATE objects SET data=zeroblob(total)")
        with self.assertRaisesRegex(ValueError, "artwork hash"):
            self.inspect()

    def test_unacknowledged_art_hash_is_rejected(self):
        self.expected["games"][0]["art"][0]["hash"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "game content"):
            self.inspect()

    def test_canvas_revision_or_event_loss_is_rejected(self):
        self.expected["canvases"][0]["revision"] = 2
        with self.assertRaisesRegex(ValueError, "canvas content"):
            self.inspect()
        self.expected["canvases"][0]["revision"] = 1
        with contextlib.closing(sqlite3.connect(self.database)) as db:
            with db:
                db.execute("DELETE FROM world_events")
        with self.assertRaisesRegex(ValueError, "event revision"):
            self.inspect()

    def test_partial_preallocated_object_does_not_claim_completed_art(self):
        with contextlib.closing(sqlite3.connect(self.database)) as db:
            with db:
                db.execute("INSERT INTO objects VALUES(2,?,?,?,?,?,?,?)", (ROOM, AUTHOR, "0" * 64, 16, 3, 0, b"abc" + b"\0" * 13))
        self.assertEqual(self.inspect()["complete_objects"], 1)

    def test_population_and_complete_acknowledgements_required(self):
        with self.assertRaisesRegex(ValueError, "expectations required"):
            receipt.inspect(self.database, None, True)
        self.expected["canvases"] = []
        with self.assertRaisesRegex(ValueError, "expectations required"):
            self.inspect()

    def test_export_receipt_allowlist_discards_extra_private_fields(self):
        expected = copy.deepcopy(self.expected["games"][0])
        self.assertNotIn(PRIVATE, json.dumps(expected))
        self.assertEqual(set(expected), {"room", "game", "accepted_entries", "authors", "art"})

    def test_exact_restart_changes_accepted_but_art_changes_rejected(self):
        before = self.inspect()
        restored = self.database.with_name("restarted.sqlite3")
        shutil.copyfile(self.database, restored)
        with contextlib.closing(sqlite3.connect(restored)) as db:
            with db:
                state = json.loads(db.execute("SELECT snapshot FROM rooms").fetchone()[0])
                state["revision"] += 1
                state["last_now_ms"] = 250
                state["members"][0]["connected"] = False
                db.execute("UPDATE rooms SET snapshot=?", (receipt.encoded(state),))
        after = receipt.inspect(restored, self.expected, True)
        self.assertEqual(receipt.compare_restored(self.database, restored, before, after)["validated_room_restart_transitions"], 1)
        with contextlib.closing(sqlite3.connect(restored)) as db:
            with db:
                state["entries"][0]["value"]["note"] = "changed artwork attribution"
                db.execute("UPDATE rooms SET snapshot=?", (receipt.encoded(state),))
        with self.assertRaisesRegex(ValueError, "beyond exact restart"):
            receipt.compare_restored(self.database, restored, before, receipt.inspect(restored, self.expected, True))

    def test_restart_reconnect_requires_exact_presence_revision_increment(self):
        before = self.inspect()
        restored = self.database.with_name("reconnected.sqlite3")
        shutil.copyfile(self.database, restored)
        with contextlib.closing(sqlite3.connect(restored)) as db:
            with db:
                state = json.loads(db.execute("SELECT snapshot FROM rooms").fetchone()[0])
                state["revision"] += 2  # One restart, one member reconnect.
                state["last_now_ms"] = 250
                db.execute("UPDATE rooms SET snapshot=?", (receipt.encoded(state),))
        after = receipt.inspect(restored, self.expected, True)
        self.assertTrue(receipt.compare_restored(self.database, restored, before, after, True)["reconnect_presence_transitions_allowed"])
        with contextlib.closing(sqlite3.connect(restored)) as db:
            with db:
                state["revision"] += 1
                db.execute("UPDATE rooms SET snapshot=?", (receipt.encoded(state),))
        with self.assertRaisesRegex(ValueError, "beyond exact restart"):
            receipt.compare_restored(self.database, restored, before, receipt.inspect(restored, self.expected, True), True)

    def test_schema6_compressed_and_raw_events_chain_hash_and_tamper_rejection(self):
        s6_db = self.database.with_name("schema6.sqlite3")
        ev1 = b'{"revision":1,"kind":"raw"}'
        ev2 = (b'{"revision":2,"kind":"compressed","pad":"' + b"x" * 600 + b'"}')
        ev2_stored = receipt.EVENT_ZLIB_MAGIC + zlib.compress(ev2, 5)
        chain = receipt.chain_hash_init(CANVAS, AUTHOR, PRIVATE)
        chain = receipt.chain_hash_step(chain, 1, receipt.sha(ev1))
        chain = receipt.chain_hash_step(chain, 2, receipt.sha(ev2))
        image = b"synthetic accepted image bytes"
        asset = {"hash": receipt.sha(image), "bytes": len(image)}
        value = {"assignment": {"game": GAME, "round": 0, "chain": 0}, "author": AUTHOR,
                 "assets": [asset], "image": asset, "note": PRIVATE}
        state = {"id": ROOM, "game": GAME, "revision": 8, "phase": "reveal",
                 "entries": [{"kind": "submitted", "value": value}], "private_label": PRIVATE,
                 "members": [{"connected": True, "private_label": PRIVATE}], "waiting": [], "last_now_ms": 100}
        with contextlib.closing(sqlite3.connect(s6_db)) as db:
            with db:
                db.executescript('''CREATE TABLE world_schema(version INTEGER NOT NULL);
                    CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB);
                    CREATE TABLE archives(room TEXT,revision INTEGER,snapshot BLOB,PRIMARY KEY(room,revision));
                    CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT,actor TEXT,hash TEXT,total INTEGER,received INTEGER,complete INTEGER,data BLOB);
                    CREATE TABLE worlds(id TEXT PRIMARY KEY,owner TEXT,name TEXT,initial_name TEXT,revision INTEGER,state BLOB,hash TEXT);
                    CREATE TABLE world_events(canvas TEXT,revision INTEGER,body BLOB,hash TEXT,PRIMARY KEY(canvas,revision));
                    CREATE TABLE world_members(canvas TEXT,profile TEXT,epoch INTEGER,active INTEGER,PRIMARY KEY(canvas,profile));
                    CREATE TABLE world_media_sources(source_key TEXT PRIMARY KEY,body BLOB,hash TEXT);
                    CREATE TABLE world_blobs(canvas TEXT,hash TEXT,total INTEGER,data BLOB,PRIMARY KEY(canvas,hash));
                    CREATE TABLE world_trash(canvas TEXT PRIMARY KEY,deleted_at_ms INTEGER,owner_epoch INTEGER);
                    CREATE TABLE receipts(actor TEXT,id TEXT,hash TEXT,response BLOB,PRIMARY KEY(actor,id));
                    CREATE TABLE world_meta(canvas TEXT PRIMARY KEY,schema_ver INTEGER,metadata_revision INTEGER,chain_hash TEXT,limits_json BLOB,stroke_count INTEGER,point_count INTEGER,media_count INTEGER,media_frame_count INTEGER,tour_count INTEGER);
                    CREATE TABLE world_devices(canvas TEXT,device TEXT,author TEXT,last_sequence INTEGER,PRIMARY KEY(canvas,device));
                    CREATE TABLE world_strokes_idx(canvas TEXT,stroke TEXT,owner TEXT,device TEXT,points INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,stroke));
                    CREATE TABLE world_media_idx(canvas TEXT,media TEXT,owner TEXT,device TEXT,frame_count INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,media));
                    CREATE TABLE world_tours_idx(canvas TEXT,tour TEXT,revision INTEGER,present INTEGER,PRIMARY KEY(canvas,tour));
                    CREATE TABLE world_checkpoints(canvas TEXT,revision INTEGER,schema_ver INTEGER,chain_hash TEXT,state_hash TEXT,compressed_sha256 TEXT,compressed_bytes INTEGER,uncompressed_bytes INTEGER,body_zlib BLOB,PRIMARY KEY(canvas,revision));''')
                db.execute("INSERT INTO world_schema VALUES(6)")
                db.execute("INSERT INTO rooms VALUES(?,?)", (ROOM, receipt.encoded(state)))
                db.execute("INSERT INTO archives VALUES(?,?,?)", (ROOM, 8, receipt.encoded(state)))
                db.execute("INSERT INTO objects VALUES(1,?,?,?,?,?,?,?)", (ROOM, AUTHOR, asset["hash"], len(image), len(image), 1, image))
                db.execute("INSERT INTO worlds VALUES(?,?,?,?,?,?,?)", (CANVAS, AUTHOR, PRIVATE, PRIVATE, 2, b"", chain))
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 1, ev1, receipt.sha(ev1)))
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 2, ev2_stored, receipt.sha(ev2)))
                db.execute("INSERT INTO world_members VALUES(?,?,1,1)", (CANVAS, AUTHOR))
                db.execute("INSERT INTO world_meta VALUES(?,2,0,?,X'7b7d',1,2,0,0,0)", (CANVAS, chain))
                db.execute("INSERT INTO world_strokes_idx VALUES(?,?,?,?,'2',1,1,1)", (CANVAS, "s1", AUTHOR, "d1"))
        expected_s6 = copy.deepcopy(self.expected)
        expected_s6["canvases"][0]["revision"] = 2
        expected_s6["canvases"][0]["state_sha256"] = chain
        observed = receipt.inspect(s6_db, expected_s6, True)
        self.assertEqual(len(observed["tables"]), 16)
        self.assertEqual(observed["matched_canvases"], [CANVAS])
        self.assertNotIn(PRIVATE, json.dumps(observed))
        self.assertNotIn(AUTHOR, json.dumps(observed))
        with contextlib.closing(sqlite3.connect(s6_db)) as db:
            with db:
                db.execute("UPDATE world_events SET body=? WHERE revision=2", (receipt.EVENT_ZLIB_MAGIC + zlib.compress(b"{}", 5),))
        with self.assertRaisesRegex(ValueError, "event history"):
            receipt.inspect(s6_db, expected_s6, True)

    def test_schema7_profile_prefs_short_code_and_updated_ms_receipt_and_tamper_rejection(self):
        s7_db = self.database.with_name("schema7.sqlite3")
        ev1 = b'{"revision":1,"kind":"raw"}'
        chain = receipt.chain_hash_init(CANVAS, AUTHOR, PRIVATE)
        chain = receipt.chain_hash_step(chain, 1, receipt.sha(ev1))
        image = b"synthetic accepted image bytes"
        asset = {"hash": receipt.sha(image), "bytes": len(image)}
        value = {"assignment": {"game": GAME, "round": 0, "chain": 0}, "author": AUTHOR,
                 "assets": [asset], "image": asset, "note": PRIVATE}
        state = {"id": ROOM, "game": GAME, "revision": 8, "phase": "reveal",
                 "entries": [{"kind": "submitted", "value": value}], "private_label": PRIVATE,
                 "members": [{"connected": True, "private_label": PRIVATE}], "waiting": [], "last_now_ms": 100}
        with contextlib.closing(sqlite3.connect(s7_db)) as db:
            with db:
                db.executescript('''CREATE TABLE world_schema(version INTEGER NOT NULL);
                    CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB);
                    CREATE TABLE archives(room TEXT,revision INTEGER,snapshot BLOB,PRIMARY KEY(room,revision));
                    CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT,actor TEXT,hash TEXT,total INTEGER,received INTEGER,complete INTEGER,data BLOB);
                    CREATE TABLE worlds(id TEXT PRIMARY KEY,owner TEXT,name TEXT,initial_name TEXT,revision INTEGER,state BLOB,hash TEXT);
                    CREATE TABLE world_events(canvas TEXT,revision INTEGER,body BLOB,hash TEXT,PRIMARY KEY(canvas,revision));
                    CREATE TABLE world_members(canvas TEXT,profile TEXT,epoch INTEGER,active INTEGER,PRIMARY KEY(canvas,profile));
                    CREATE TABLE world_invites(canvas TEXT,id TEXT,recipient TEXT,verifier TEXT,expires INTEGER,status INTEGER,short_code_verifier TEXT,PRIMARY KEY(canvas,id));
                    CREATE TABLE world_media_sources(source_key TEXT PRIMARY KEY,body BLOB,hash TEXT);
                    CREATE TABLE world_blobs(canvas TEXT,hash TEXT,total INTEGER,data BLOB,PRIMARY KEY(canvas,hash));
                    CREATE TABLE world_trash(canvas TEXT PRIMARY KEY,deleted_at_ms INTEGER,owner_epoch INTEGER);
                    CREATE TABLE receipts(actor TEXT,id TEXT,hash TEXT,response BLOB,PRIMARY KEY(actor,id));
                    CREATE TABLE world_meta(canvas TEXT PRIMARY KEY,schema_ver INTEGER,metadata_revision INTEGER,chain_hash TEXT,limits_json BLOB,stroke_count INTEGER,point_count INTEGER,media_count INTEGER,media_frame_count INTEGER,tour_count INTEGER,updated_ms INTEGER NOT NULL DEFAULT 0);
                    CREATE TABLE world_devices(canvas TEXT,device TEXT,author TEXT,last_sequence INTEGER,PRIMARY KEY(canvas,device));
                    CREATE TABLE world_strokes_idx(canvas TEXT,stroke TEXT,owner TEXT,device TEXT,points INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,stroke));
                    CREATE TABLE world_media_idx(canvas TEXT,media TEXT,owner TEXT,device TEXT,frame_count INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,media));
                    CREATE TABLE world_tours_idx(canvas TEXT,tour TEXT,revision INTEGER,present INTEGER,PRIMARY KEY(canvas,tour));
                    CREATE TABLE world_checkpoints(canvas TEXT,revision INTEGER,schema_ver INTEGER,chain_hash TEXT,state_hash TEXT,compressed_sha256 TEXT,compressed_bytes INTEGER,uncompressed_bytes INTEGER,body_zlib BLOB,PRIMARY KEY(canvas,revision));
                    CREATE TABLE profile_prefs(profile TEXT NOT NULL,canvas TEXT NOT NULL,reviewed_revision INTEGER NOT NULL DEFAULT 0,bookmarks_json TEXT NOT NULL DEFAULT '[]',bookmarks_updated_ms INTEGER NOT NULL DEFAULT 0,updated_ms INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(profile,canvas)) STRICT;''')
                db.execute("INSERT INTO world_schema VALUES(7)")
                db.execute("INSERT INTO rooms VALUES(?,?)", (ROOM, receipt.encoded(state)))
                db.execute("INSERT INTO archives VALUES(?,?,?)", (ROOM, 8, receipt.encoded(state)))
                db.execute("INSERT INTO objects VALUES(1,?,?,?,?,?,?,?)", (ROOM, AUTHOR, asset["hash"], len(image), len(image), 1, image))
                db.execute("INSERT INTO worlds VALUES(?,?,?,?,?,?,?)", (CANVAS, AUTHOR, PRIVATE, PRIVATE, 1, b"", chain))
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 1, ev1, receipt.sha(ev1)))
                db.execute("INSERT INTO world_members VALUES(?,?,1,1)", (CANVAS, AUTHOR))
                db.execute("INSERT INTO world_invites VALUES(?,?,?,?,?,?,?)",
                           (CANVAS, ROOM, AUTHOR, receipt.sha(b"secret"), 999999, 0, receipt.sha(b"23456789")))
                db.execute("INSERT INTO world_meta VALUES(?,2,0,?,X'7b7d',1,2,0,0,0,12345)", (CANVAS, chain))
                db.execute("INSERT INTO world_strokes_idx VALUES(?,?,?,?,'2',1,1,1)", (CANVAS, "s1", AUTHOR, "d1"))
                db.execute("INSERT INTO profile_prefs VALUES(?,?,?,?,?,?)",
                           (AUTHOR, CANVAS, 1, json.dumps([{"name": PRIVATE, "camera": {}}]), 100, 12345))
        expected_s7 = copy.deepcopy(self.expected)
        expected_s7["canvases"][0]["revision"] = 1
        expected_s7["canvases"][0]["state_sha256"] = chain
        observed = receipt.inspect(s7_db, expected_s7, True)
        self.assertEqual(len(observed["tables"]), 17)
        self.assertEqual(observed["matched_canvases"], [CANVAS])
        self.assertNotIn(PRIVATE, json.dumps(observed))
        self.assertNotIn(AUTHOR, json.dumps(observed))

        with contextlib.closing(sqlite3.connect(s7_db)) as db:
            with db:
                db.execute("UPDATE world_invites SET short_code_verifier='invalid'")
        with self.assertRaisesRegex(ValueError, "short_code_verifier"):
            receipt.inspect(s7_db, expected_s7, True)

    def test_schema8_layers_patches_upgrade_comparability_and_tamper_rejection(self):
        s7_db = self.database.with_name("schema7_upgrade.sqlite3")
        ev1 = b'{"revision":1,"kind":"raw"}'
        chain = receipt.chain_hash_init(CANVAS, AUTHOR, PRIVATE)
        chain = receipt.chain_hash_step(chain, 1, receipt.sha(ev1))
        image = b"synthetic accepted image bytes"
        asset = {"hash": receipt.sha(image), "bytes": len(image)}
        value = {"assignment": {"game": GAME, "round": 0, "chain": 0}, "author": AUTHOR,
                 "assets": [asset], "image": asset, "note": PRIVATE}
        state = {"id": ROOM, "game": GAME, "revision": 8, "phase": "reveal",
                 "entries": [{"kind": "submitted", "value": value}], "private_label": PRIVATE,
                 "members": [{"connected": True, "private_label": PRIVATE}], "waiting": [], "last_now_ms": 100}
        with contextlib.closing(sqlite3.connect(s7_db)) as db:
            with db:
                db.executescript('''CREATE TABLE world_schema(version INTEGER NOT NULL);
                    CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB);
                    CREATE TABLE archives(room TEXT,revision INTEGER,snapshot BLOB,PRIMARY KEY(room,revision));
                    CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT,actor TEXT,hash TEXT,total INTEGER,received INTEGER,complete INTEGER,data BLOB);
                    CREATE TABLE worlds(id TEXT PRIMARY KEY,owner TEXT,name TEXT,initial_name TEXT,revision INTEGER,state BLOB,hash TEXT);
                    CREATE TABLE world_events(canvas TEXT,revision INTEGER,body BLOB,hash TEXT,PRIMARY KEY(canvas,revision));
                    CREATE TABLE world_members(canvas TEXT,profile TEXT,epoch INTEGER,active INTEGER,PRIMARY KEY(canvas,profile));
                    CREATE TABLE world_invites(canvas TEXT,id TEXT,recipient TEXT,verifier TEXT,expires INTEGER,status INTEGER,short_code_verifier TEXT,PRIMARY KEY(canvas,id));
                    CREATE TABLE world_media_sources(source_key TEXT PRIMARY KEY,body BLOB,hash TEXT);
                    CREATE TABLE world_blobs(canvas TEXT,hash TEXT,total INTEGER,data BLOB,PRIMARY KEY(canvas,hash));
                    CREATE TABLE world_trash(canvas TEXT PRIMARY KEY,deleted_at_ms INTEGER,owner_epoch INTEGER);
                    CREATE TABLE receipts(actor TEXT,id TEXT,hash TEXT,response BLOB,PRIMARY KEY(actor,id));
                    CREATE TABLE world_meta(canvas TEXT PRIMARY KEY,schema_ver INTEGER,metadata_revision INTEGER,chain_hash TEXT,limits_json BLOB,stroke_count INTEGER,point_count INTEGER,media_count INTEGER,media_frame_count INTEGER,tour_count INTEGER,updated_ms INTEGER NOT NULL DEFAULT 0);
                    CREATE TABLE world_devices(canvas TEXT,device TEXT,author TEXT,last_sequence INTEGER,PRIMARY KEY(canvas,device));
                    CREATE TABLE world_strokes_idx(canvas TEXT,stroke TEXT,owner TEXT,device TEXT,points INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,stroke));
                    CREATE TABLE world_media_idx(canvas TEXT,media TEXT,owner TEXT,device TEXT,frame_count INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,media));
                    CREATE TABLE world_tours_idx(canvas TEXT,tour TEXT,revision INTEGER,present INTEGER,PRIMARY KEY(canvas,tour));
                    CREATE TABLE world_checkpoints(canvas TEXT,revision INTEGER,schema_ver INTEGER,chain_hash TEXT,state_hash TEXT,compressed_sha256 TEXT,compressed_bytes INTEGER,uncompressed_bytes INTEGER,body_zlib BLOB,PRIMARY KEY(canvas,revision));
                    CREATE TABLE profile_prefs(profile TEXT NOT NULL,canvas TEXT NOT NULL,reviewed_revision INTEGER NOT NULL DEFAULT 0,bookmarks_json TEXT NOT NULL DEFAULT '[]',bookmarks_updated_ms INTEGER NOT NULL DEFAULT 0,updated_ms INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(profile,canvas)) STRICT;''')
                db.execute("INSERT INTO world_schema VALUES(7)")
                db.execute("INSERT INTO rooms VALUES(?,?)", (ROOM, receipt.encoded(state)))
                db.execute("INSERT INTO archives VALUES(?,?,?)", (ROOM, 8, receipt.encoded(state)))
                db.execute("INSERT INTO objects VALUES(1,?,?,?,?,?,?,?)", (ROOM, AUTHOR, asset["hash"], len(image), len(image), 1, image))
                db.execute("INSERT INTO worlds VALUES(?,?,?,?,?,?,?)", (CANVAS, AUTHOR, PRIVATE, PRIVATE, 1, b"", chain))
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 1, ev1, receipt.sha(ev1)))
                db.execute("INSERT INTO world_members VALUES(?,?,1,1)", (CANVAS, AUTHOR))
                db.execute("INSERT INTO world_invites VALUES(?,?,?,?,?,?,?)",
                           (CANVAS, ROOM, AUTHOR, receipt.sha(b"secret"), 999999, 0, receipt.sha(b"23456789")))
                db.execute("INSERT INTO world_meta VALUES(?,2,0,?,X'7b7d',1,2,0,0,0,12345)", (CANVAS, chain))
                db.execute("INSERT INTO world_strokes_idx VALUES(?,?,?,?,'2',1,1,1)", (CANVAS, "s1", AUTHOR, "d1"))
                db.execute("INSERT INTO profile_prefs VALUES(?,?,?,?,?,?)",
                           (AUTHOR, CANVAS, 1, json.dumps([{"name": PRIVATE, "camera": {}}]), 100, 12345))
        expected_base = copy.deepcopy(self.expected)
        expected_base["canvases"][0]["revision"] = 1
        expected_base["canvases"][0]["state_sha256"] = chain
        before_s7 = receipt.inspect(s7_db, expected_base, True)

        s8_db = self.database.with_name("schema8.sqlite3")
        shutil.copyfile(s7_db, s8_db)
        with contextlib.closing(sqlite3.connect(s8_db)) as db:
            with db:
                db.executescript('''
                    CREATE TABLE world_layers_state(canvas TEXT PRIMARY KEY,layers_revision INTEGER NOT NULL,layers_json BLOB NOT NULL,layer_order_json BLOB NOT NULL,patch_count INTEGER NOT NULL);
                    CREATE TABLE world_object_layers(canvas TEXT NOT NULL,kind INTEGER NOT NULL,id TEXT NOT NULL,layer INTEGER NOT NULL,PRIMARY KEY(canvas,kind,id));
                    CREATE TABLE world_patches_idx(canvas TEXT NOT NULL,patch TEXT NOT NULL,owner TEXT NOT NULL,device TEXT NOT NULL,layer INTEGER NOT NULL,visible INTEGER NOT NULL,created_revision INTEGER NOT NULL,changed_revision INTEGER NOT NULL,PRIMARY KEY(canvas,patch));
                    CREATE TABLE world_patch_staging(canvas TEXT NOT NULL,device TEXT NOT NULL,hash TEXT NOT NULL,profile TEXT NOT NULL,total_bytes INTEGER NOT NULL,received_bytes INTEGER NOT NULL,updated_ms INTEGER NOT NULL,data BLOB NOT NULL,PRIMARY KEY(canvas,device,hash));
                    CREATE TABLE world_canvas_blobs(canvas TEXT NOT NULL,hash TEXT NOT NULL,byte_len INTEGER NOT NULL,width INTEGER NOT NULL,height INTEGER NOT NULL,color_type INTEGER NOT NULL,PRIMARY KEY(canvas,hash));
                    UPDATE world_schema SET version=8;''')
        after_s8 = receipt.inspect(s8_db, expected_base, True)
        self.assertEqual(len(after_s8["tables"]), 22)
        for table, digest in before_s7["tables"].items():
            self.assertEqual(after_s8["tables"][table], digest, f"Schema 7->8 altered shared table {table}")
        self.assertEqual(after_s8["canvases"][0]["patch_count"], 0)

        # Populate valid Schema 8 layer & patch state matching real Rust DDL (kind 0/1, color_type 0/1, layer 0..7)
        # and verify receipt + tamper detection.
        patch_id, device_id, stroke_id = f"{9:032x}", f"{10:032x}", f"{11:032x}"
        rgba_bytes = b"\x89PNG\r\n\x1a\nsynthetic-patch-rgba"
        rgba_hash = receipt.sha(rgba_bytes)
        mask_bytes = b"\x89PNG\r\n\x1a\nsynthetic-patch-mask"
        mask_hash = receipt.sha(mask_bytes)
        layers_json = receipt.encoded([{"id": i, "name": f"Layer {i+1}", "opacity": 1.0, "locked": False} for i in range(8)])
        order_json = receipt.encoded([7, 6, 5, 4, 3, 2, 1, 0])
        with contextlib.closing(sqlite3.connect(s8_db)) as db:
            with db:
                db.execute("INSERT INTO world_blobs VALUES(?,?,?,?)", (CANVAS, rgba_hash, len(rgba_bytes), rgba_bytes))
                db.execute("INSERT INTO world_blobs VALUES(?,?,?,?)", (CANVAS, mask_hash, len(mask_bytes), mask_bytes))
                db.execute("INSERT INTO world_canvas_blobs VALUES(?,?,?,?,?,?)", (CANVAS, rgba_hash, len(rgba_bytes), 64, 64, 0))
                db.execute("INSERT INTO world_canvas_blobs VALUES(?,?,?,?,?,?)", (CANVAS, mask_hash, len(mask_bytes), 64, 64, 1))
                db.execute("INSERT INTO world_layers_state VALUES(?,?,?,?,?)", (CANVAS, 1, layers_json, order_json, 1))
                db.execute("INSERT INTO world_object_layers VALUES(?,?,?,?)", (CANVAS, 0, stroke_id, 2))
                db.execute("INSERT INTO world_patches_idx VALUES(?,?,?,?,?,?,?,?)", (CANVAS, patch_id, AUTHOR, device_id, 2, 1, 1, 1))
        expected_s8 = copy.deepcopy(expected_base)
        expected_s8["canvases"][0]["patch_count"] = 1
        populated_s8 = receipt.inspect(s8_db, expected_s8, True)
        self.assertEqual(populated_s8["canvases"][0]["patch_count"], 1)
        self.assertNotIn(PRIVATE, json.dumps(populated_s8))
        self.assertNotIn(AUTHOR, json.dumps(populated_s8))

        # Tamper rejection on Schema 8 tables.
        tamper_cases = [
            ("UPDATE world_layers_state SET layer_order_json=?", (receipt.encoded([0, 0, 2, 3, 4, 5, 6, 7]),), "layer_order"),
            ("UPDATE world_object_layers SET layer=8", (), "object layer"),
            ("UPDATE world_object_layers SET kind=2", (), "world_object_layers kind"),
            ("UPDATE world_patches_idx SET layer=8", (), "patch layer"),
            ("UPDATE world_canvas_blobs SET color_type=2 WHERE hash=?", (rgba_hash,), "color_type"),
            ("UPDATE world_layers_state SET patch_count=9", (), "patch index count"),
            ("DELETE FROM world_blobs WHERE hash=?", (mask_hash,), "world_canvas_blobs"),
        ]
        for sql_stmt, sql_args, pattern in tamper_cases:
            with self.subTest(pattern=pattern):
                tampered = self.database.with_name(f"tampered_{pattern.replace(' ', '_')}.sqlite3")
                shutil.copyfile(s8_db, tampered)
                with contextlib.closing(sqlite3.connect(tampered)) as db:
                    with db:
                        db.execute(sql_stmt, sql_args)
                with self.assertRaisesRegex(ValueError, pattern):
                    receipt.inspect(tampered, expected_s8, True)

    def test_schema9_local_auth_upgrade_comparability_privacy_and_tamper_rejection(self):
        s8_db = self.database.with_name("schema8_for_s9.sqlite3")
        ev1 = b'{"revision":1,"kind":"raw"}'
        chain = receipt.chain_hash_init(CANVAS, AUTHOR, PRIVATE)
        chain = receipt.chain_hash_step(chain, 1, receipt.sha(ev1))
        image = b"synthetic accepted image bytes"
        asset = {"hash": receipt.sha(image), "bytes": len(image)}
        value = {"assignment": {"game": GAME, "round": 0, "chain": 0}, "author": AUTHOR,
                 "assets": [asset], "image": asset, "note": PRIVATE}
        state = {"id": ROOM, "game": GAME, "revision": 8, "phase": "reveal",
                 "entries": [{"kind": "submitted", "value": value}], "private_label": PRIVATE,
                 "members": [{"connected": True, "private_label": PRIVATE}], "waiting": [], "last_now_ms": 100}
        with contextlib.closing(sqlite3.connect(s8_db)) as db:
            with db:
                db.executescript('''CREATE TABLE world_schema(version INTEGER NOT NULL);
                    CREATE TABLE identity_accounts(issuer TEXT NOT NULL,subject TEXT NOT NULL,profile TEXT NOT NULL UNIQUE,PRIMARY KEY(issuer,subject));
                    CREATE TABLE rooms(id TEXT PRIMARY KEY,snapshot BLOB);
                    CREATE TABLE archives(room TEXT,revision INTEGER,snapshot BLOB,PRIMARY KEY(room,revision));
                    CREATE TABLE objects(id INTEGER PRIMARY KEY,room TEXT,actor TEXT,hash TEXT,total INTEGER,received INTEGER,complete INTEGER,data BLOB);
                    CREATE TABLE worlds(id TEXT PRIMARY KEY,owner TEXT,name TEXT,initial_name TEXT,revision INTEGER,state BLOB,hash TEXT);
                    CREATE TABLE world_events(canvas TEXT,revision INTEGER,body BLOB,hash TEXT,PRIMARY KEY(canvas,revision));
                    CREATE TABLE world_members(canvas TEXT,profile TEXT,epoch INTEGER,active INTEGER,PRIMARY KEY(canvas,profile));
                    CREATE TABLE world_invites(canvas TEXT,id TEXT,recipient TEXT,verifier TEXT,expires INTEGER,status INTEGER,short_code_verifier TEXT,PRIMARY KEY(canvas,id));
                    CREATE TABLE world_media_sources(source_key TEXT PRIMARY KEY,body BLOB,hash TEXT);
                    CREATE TABLE world_blobs(canvas TEXT,hash TEXT,total INTEGER,data BLOB,PRIMARY KEY(canvas,hash));
                    CREATE TABLE world_trash(canvas TEXT PRIMARY KEY,deleted_at_ms INTEGER,owner_epoch INTEGER);
                    CREATE TABLE receipts(actor TEXT,id TEXT,hash TEXT,response BLOB,PRIMARY KEY(actor,id));
                    CREATE TABLE world_meta(canvas TEXT PRIMARY KEY,schema_ver INTEGER,metadata_revision INTEGER,chain_hash TEXT,limits_json BLOB,stroke_count INTEGER,point_count INTEGER,media_count INTEGER,media_frame_count INTEGER,tour_count INTEGER,updated_ms INTEGER NOT NULL DEFAULT 0);
                    CREATE TABLE world_devices(canvas TEXT,device TEXT,author TEXT,last_sequence INTEGER,PRIMARY KEY(canvas,device));
                    CREATE TABLE world_strokes_idx(canvas TEXT,stroke TEXT,owner TEXT,device TEXT,points INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,stroke));
                    CREATE TABLE world_media_idx(canvas TEXT,media TEXT,owner TEXT,device TEXT,frame_count INTEGER,visible INTEGER,created_revision INTEGER,changed_revision INTEGER,PRIMARY KEY(canvas,media));
                    CREATE TABLE world_tours_idx(canvas TEXT,tour TEXT,revision INTEGER,present INTEGER,PRIMARY KEY(canvas,tour));
                    CREATE TABLE world_checkpoints(canvas TEXT,revision INTEGER,schema_ver INTEGER,chain_hash TEXT,state_hash TEXT,compressed_sha256 TEXT,compressed_bytes INTEGER,uncompressed_bytes INTEGER,body_zlib BLOB,PRIMARY KEY(canvas,revision));
                    CREATE TABLE profile_prefs(profile TEXT NOT NULL,canvas TEXT NOT NULL,reviewed_revision INTEGER NOT NULL DEFAULT 0,bookmarks_json TEXT NOT NULL DEFAULT '[]',bookmarks_updated_ms INTEGER NOT NULL DEFAULT 0,updated_ms INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(profile,canvas)) STRICT;
                    CREATE TABLE world_layers_state(canvas TEXT PRIMARY KEY,layers_revision INTEGER NOT NULL,layers_json BLOB NOT NULL,layer_order_json BLOB NOT NULL,patch_count INTEGER NOT NULL);
                    CREATE TABLE world_object_layers(canvas TEXT NOT NULL,kind INTEGER NOT NULL,id TEXT NOT NULL,layer INTEGER NOT NULL,PRIMARY KEY(canvas,kind,id));
                    CREATE TABLE world_patches_idx(canvas TEXT NOT NULL,patch TEXT NOT NULL,owner TEXT NOT NULL,device TEXT NOT NULL,layer INTEGER NOT NULL,visible INTEGER NOT NULL,created_revision INTEGER NOT NULL,changed_revision INTEGER NOT NULL,PRIMARY KEY(canvas,patch));
                    CREATE TABLE world_patch_staging(canvas TEXT NOT NULL,device TEXT NOT NULL,hash TEXT NOT NULL,profile TEXT NOT NULL,total_bytes INTEGER NOT NULL,received_bytes INTEGER NOT NULL,updated_ms INTEGER NOT NULL,data BLOB NOT NULL,PRIMARY KEY(canvas,device,hash));
                    CREATE TABLE world_canvas_blobs(canvas TEXT NOT NULL,hash TEXT NOT NULL,byte_len INTEGER NOT NULL,width INTEGER NOT NULL,height INTEGER NOT NULL,color_type INTEGER NOT NULL,PRIMARY KEY(canvas,hash));
                    PRAGMA user_version=8;''')
                db.execute("INSERT INTO world_schema VALUES(8)")
                db.execute("INSERT INTO rooms VALUES(?,?)", (ROOM, receipt.encoded(state)))
                db.execute("INSERT INTO archives VALUES(?,?,?)", (ROOM, 8, receipt.encoded(state)))
                db.execute("INSERT INTO objects VALUES(1,?,?,?,?,?,?,?)", (ROOM, AUTHOR, asset["hash"], len(image), len(image), 1, image))
                db.execute("INSERT INTO worlds VALUES(?,?,?,?,?,?,?)", (CANVAS, AUTHOR, PRIVATE, PRIVATE, 1, b"", chain))
                db.execute("INSERT INTO world_events VALUES(?,?,?,?)", (CANVAS, 1, ev1, receipt.sha(ev1)))
                db.execute("INSERT INTO world_members VALUES(?,?,1,1)", (CANVAS, AUTHOR))
                db.execute("INSERT INTO world_meta VALUES(?,2,0,?,X'7b7d',1,2,0,0,0,12345)", (CANVAS, chain))
                db.execute("INSERT INTO world_strokes_idx VALUES(?,?,?,?,'2',1,1,1)", (CANVAS, "s1", AUTHOR, "d1"))
        expected = copy.deepcopy(self.expected)
        expected["canvases"][0]["revision"] = 1
        expected["canvases"][0]["state_sha256"] = chain
        expected["canvases"][0]["patch_count"] = 0
        before_s8 = receipt.inspect(s8_db, expected, True)
        self.assertEqual(len(before_s8["tables"]), 22)

        s9_db = self.database.with_name("schema9.sqlite3")
        shutil.copyfile(s8_db, s9_db)
        with contextlib.closing(sqlite3.connect(s9_db)) as db:
            with db:
                db.executescript('''
                    CREATE TABLE local_credentials(profile TEXT PRIMARY KEY,username TEXT NOT NULL UNIQUE,username_display TEXT NOT NULL,password_hash TEXT NOT NULL,created_ms INTEGER NOT NULL,updated_ms INTEGER NOT NULL);
                    CREATE TABLE local_password_resets(verifier TEXT PRIMARY KEY,profile TEXT NOT NULL,expires_ms INTEGER NOT NULL,revoked INTEGER NOT NULL,used_ms INTEGER,created_ms INTEGER NOT NULL);
                    PRAGMA user_version=9;''')
        after_s9 = receipt.inspect(s9_db, expected, True)
        self.assertEqual(len(after_s9["tables"]), 24)
        for table, digest in before_s8["tables"].items():
            self.assertEqual(after_s9["tables"][table], digest, f"Schema 8->9 altered shared table {table}")

        local_user = "secret_user_42"
        phc_hash = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$c29tZWhhc2hzb21laGFzaHNvbWVoYXNoc29tZWhhc2g"
        reset_verifier = receipt.sha(b"one-time-reset-secret")
        opaque_subject = receipt.sha(b"opaque-local-subject")
        with contextlib.closing(sqlite3.connect(s9_db)) as db:
            with db:
                db.execute("INSERT INTO identity_accounts VALUES(?,?,?)", ("urn:komaphone:local", opaque_subject, AUTHOR))
                db.execute("INSERT INTO local_credentials VALUES(?,?,?,?,?,?)", (AUTHOR, local_user, "Secret_User_42", phc_hash, 100, 100))
                db.execute("INSERT INTO local_password_resets VALUES(?,?,?,?,?,?)", (reset_verifier, AUTHOR, 5000, 0, None, 200))
        populated = receipt.inspect(s9_db, expected, True)
        self.assertEqual(populated["tables"]["local_credentials"]["rows"], 1)
        self.assertEqual(populated["tables"]["local_password_resets"]["rows"], 1)
        dumped = json.dumps(populated)
        for secret in (local_user, "Secret_User_42", phc_hash, reset_verifier, opaque_subject, PRIVATE, AUTHOR):
            self.assertNotIn(secret, dumped)

        tamper_cases = [
            ("UPDATE local_credentials SET password_hash='$argon2i$v=19$m=19456,t=2,p=1$abc$def012345678901234567890'", (), "password_hash"),
            ("UPDATE local_credentials SET username='bad..name'", (), "username"),
            ("UPDATE local_credentials SET username_display='other_user'", (), "username_display"),
            ("DELETE FROM identity_accounts", (), "identity_accounts mapping"),
            ("UPDATE local_password_resets SET verifier='not-hex'", (), "verifier"),
            ("UPDATE local_password_resets SET revoked=2", (), "revoked flag"),
            ("UPDATE local_password_resets SET profile=?", (f"{99:032x}",), "missing local_credentials"),
            ("PRAGMA user_version=10", (), "Unsupported user_version"),
        ]
        for sql_stmt, sql_args, pattern in tamper_cases:
            with self.subTest(pattern=pattern):
                tampered = self.database.with_name(f"tampered_s9_{pattern.replace(' ', '_')}.sqlite3")
                shutil.copyfile(s9_db, tampered)
                with contextlib.closing(sqlite3.connect(tampered)) as db:
                    with db:
                        db.execute(sql_stmt, sql_args)
                with self.assertRaisesRegex(ValueError, pattern):
                    receipt.inspect(tampered, expected, True)


if __name__ == "__main__":
    unittest.main(verbosity=2)

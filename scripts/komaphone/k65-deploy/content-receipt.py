#!/usr/bin/env python3
"""Read-only content receipts: IDs/counts/hashes, never snapshots or authority."""
import argparse
import contextlib
import copy
import hashlib
import json
import pathlib
import re
import sqlite3
import struct
import zlib

TABLES = {"rooms": "id", "archives": "room,revision", "objects": "id", "worlds": "id",
          "world_events": "canvas,revision", "world_members": "canvas,profile",
          "world_media_sources": "source_key", "world_blobs": "canvas,hash",
          "world_trash": "canvas", "receipts": "actor,id"}
SCHEMA6_TABLES = {"world_meta": "canvas", "world_devices": "canvas,device",
                  "world_strokes_idx": "canvas,stroke", "world_media_idx": "canvas,media",
                  "world_tours_idx": "canvas,tour", "world_checkpoints": "canvas,revision"}
SCHEMA7_TABLES = {**SCHEMA6_TABLES, "profile_prefs": "profile,canvas"}
SCHEMA8_TABLES = {
    **SCHEMA7_TABLES,
    "world_layers_state": "canvas",
    "world_object_layers": "canvas,kind,id",
    "world_patches_idx": "canvas,patch",
    "world_patch_staging": "canvas,device,hash",
    "world_canvas_blobs": "canvas,hash",
}
SCHEMA9_TABLES = {
    **SCHEMA8_TABLES,
    "local_credentials": "profile",
    "local_password_resets": "verifier",
}
LOCAL_ISSUER = "urn:komaphone:local"
LOCAL_USERNAME_RE = re.compile(r"^[a-z0-9](?:[a-z0-9._-]{1,30})[a-z0-9]$")
EVENT_ZLIB_MAGIC = b"KZ1\x00"
MAX_CELL = 64 * 1024 * 1024


def chain_hash_init(canvas, owner, initial_name):
    h = hashlib.sha256()
    h.update(b"komaphone-chain-v1:")
    h.update(canvas.encode("utf-8"))
    h.update(b"\x00")
    h.update(owner.encode("utf-8"))
    h.update(b"\x00")
    h.update(initial_name.encode("utf-8"))
    return h.hexdigest()


def chain_hash_step(prev_chain, revision, event_hash):
    h = hashlib.sha256()
    h.update(b"komaphone-chain-v1:")
    h.update(prev_chain.encode("utf-8"))
    h.update(struct.pack(">Q", revision))
    h.update(event_hash.encode("utf-8"))
    return h.hexdigest()


def decode_event_body(raw):
    require(len(raw) <= MAX_CELL, "Canvas event exceeds size limit")
    if raw.startswith(EVENT_ZLIB_MAGIC):
        dec = zlib.decompressobj()
        out = dec.decompress(raw[len(EVENT_ZLIB_MAGIC):], MAX_CELL + 1)
        require(len(out) <= MAX_CELL and dec.eof and not dec.unconsumed_tail and not dec.unused_data, "Invalid compressed canvas event")
        return out
    return raw


def world_schema_version(database):
    has = database.execute("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='world_schema')").fetchone()[0]
    if not has:
        return None
    rows = database.execute("SELECT version FROM world_schema LIMIT 2").fetchall()
    require(len(rows) == 1, "Invalid world_schema table")
    return rows[0][0]


def require(value, message):
    if not value:
        raise ValueError(message)


def sha(value):
    return hashlib.sha256(value).hexdigest()


def encoded(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False).encode()


def identifier(value):
    require(isinstance(value, str) and re.fullmatch("[0-9a-f]{32}", value), "Invalid content identifier")
    return value


def read_json(path):
    with pathlib.Path(path).open("rb") as source:
        body = source.read(4 * 1024 * 1024 + 1)
    require(len(body) <= 4 * 1024 * 1024, "Receipt exceeds size limit")
    return json.loads(body)


def game_expectation(receipt):
    """Allowlist an export receipt; exclude filenames, identities and extra fields."""
    room, game = identifier(receipt["room"]), identifier(receipt["game"])
    art = []
    for entry in receipt["art"]:
        assignment, image = entry["assignment"], entry["image"]
        require(assignment["game"] == game, "Receipt game mismatch")
        require(type(assignment["chain"]) is int and type(assignment["round"]) is int, "Invalid assignment")
        require(type(image["bytes"]) is int and 0 < image["bytes"] <= MAX_CELL, "Invalid image size")
        require(isinstance(image["hash"], str) and re.fullmatch("[0-9a-f]{64}", image["hash"]), "Invalid image hash")
        art.append({"chain": assignment["chain"], "round": assignment["round"], "hash": image["hash"], "bytes": image["bytes"]})
    require(0 < len(art) <= 1000 and len(art) == receipt["acceptedEntries"], "Accepted art count mismatch")
    require(len({(item["chain"], item["round"]) for item in art}) == len(art), "Duplicate accepted assignment")
    return {"room": room, "game": game, "accepted_entries": len(art), "authors": receipt["authors"],
            "art": sorted(art, key=lambda item: (item["round"], item["chain"]))}


def table_receipt(database, table, order):
    columns = database.execute(f'PRAGMA table_info("{table}")').fetchall()
    require(columns, "Required content table missing")
    for column in columns:
        quoted = '"' + column[1].replace('"', '""') + '"'
        require(database.execute(f'SELECT COALESCE(MAX(length({quoted})),0) FROM "{table}"').fetchone()[0] <= MAX_CELL,
                "Content cell exceeds receipt limit")
    digest = hashlib.sha256(encoded([(row[1], row[2]) for row in columns]) + b"\n")
    count = 0
    for row in database.execute(f'SELECT * FROM "{table}" ORDER BY {order}'):
        count += 1
        require(count <= 1000000, "Content row count exceeds receipt limit")
        values = [["blob", len(value), sha(value)] if isinstance(value, bytes) else [type(value).__name__, value] for value in row]
        digest.update(encoded(values) + b"\n")
    return {"rows": count, "sha256": digest.hexdigest()}


def inspect(path, expectations=None, require_populated=False):
    path = pathlib.Path(path).resolve(strict=True)
    require(path.is_file() and path.stat().st_size <= 4 * 1024**3, "Invalid receipt database")
    with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=10)) as database:
        database.execute("PRAGMA query_only=ON")
        database.execute("BEGIN")
        require(database.execute("PRAGMA quick_check").fetchone()[0] == "ok", "Database integrity failed")
        wschema = world_schema_version(database)
        user_ver = database.execute("PRAGMA user_version").fetchone()[0]
        if user_ver > 9:
            raise ValueError(f"Unsupported user_version: {user_ver}")
        local_tables = database.execute(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('local_credentials','local_password_resets')"
        ).fetchone()[0]
        active_tables = dict(TABLES)
        if wschema == 6:
            active_tables.update(SCHEMA6_TABLES)
        elif wschema == 7:
            active_tables.update(SCHEMA7_TABLES)
        elif wschema == 8:
            active_tables.update(SCHEMA8_TABLES)
        elif wschema is not None:
            raise ValueError(f"Unsupported world_schema version: {wschema}")
        if user_ver == 9:
            require(wschema is None or wschema == 8, "Schema 9 requires world_schema 8")
            require(local_tables == 2, "Schema 9 local auth tables missing")
            active_tables.update(SCHEMA9_TABLES)
        elif user_ver != 0 and local_tables != 0:
            raise ValueError("Unexpected Schema 9 local auth tables before user_version 9")
        tables = {table: table_receipt(database, table, order) for table, order in active_tables.items()}
        objects = {}
        complete_bytes = complete_count = 0
        for room, actor, digest, total, received, complete, data in database.execute("SELECT room,actor,hash,total,received,complete,data FROM objects"):
            require(len(data) == total and 0 <= received <= total, "Object size mismatch")
            if complete:
                require(received == total and sha(data) == digest, "Completed artwork hash mismatch")
                objects[(room, digest)] = total
                complete_count += 1
                complete_bytes += total
        for digest, total, data in database.execute("SELECT hash,total,data FROM world_blobs"):
            require(len(data) == total and sha(data) == digest, "Canvas media blob mismatch")
        for body, digest in database.execute("SELECT body,hash FROM world_media_sources"):
            require(sha(body) == digest, "Canvas media source mismatch")
        games = {}
        for room, body in database.execute("SELECT id,snapshot FROM rooms UNION ALL SELECT room,snapshot FROM archives"):
            require(len(body) <= 12 * 1024 * 1024, "Room snapshot exceeds limit")
            state = json.loads(body)
            require(state["id"] == room, "Room identity mismatch")
            if state["game"] is None:
                continue
            game = identifier(state["game"])
            art, authors = [], set()
            for entry in state["entries"]:
                if entry["kind"] != "submitted":
                    continue
                value = entry["value"]
                require(value["assignment"]["game"] == game, "Stored assignment game mismatch")
                for asset in value["assets"]:
                    require(objects.get((room, asset["hash"])) == asset["bytes"], "Accepted submission dependency missing")
                image = value["image"]
                require(objects.get((room, image["hash"])) == image["bytes"], "Accepted image missing")
                authors.add(value["author"])
                art.append({"chain": value["assignment"]["chain"], "round": value["assignment"]["round"], "hash": image["hash"], "bytes": image["bytes"]})
            summary = {"room": identifier(room), "game": game, "revision": state["revision"], "phase": state["phase"],
                       "accepted_entries": len(art), "authors": len(authors), "snapshot_sha256": sha(body),
                       "art": sorted(art, key=lambda item: (item["round"], item["chain"]))}
            key = (room, game)
            if key not in games or games[key]["revision"] < summary["revision"]:
                games[key] = summary
        canvases = {}
        if wschema in (6, 7, 8):
            if wschema in (7, 8):
                invite_cols = {row[1] for row in database.execute('PRAGMA table_info("world_invites")').fetchall()}
                require("short_code_verifier" in invite_cols, "Schema 7 world_invites.short_code_verifier missing")
                bad_codes = database.execute(
                    "SELECT COUNT(*) FROM world_invites WHERE short_code_verifier IS NOT NULL AND "
                    "(typeof(short_code_verifier)!='text' OR length(CAST(short_code_verifier AS BLOB))!=64 OR short_code_verifier GLOB '*[^0-9a-f]*')"
                ).fetchone()[0]
                require(bad_codes == 0, "Invalid Schema 7 short_code_verifier")
                meta_cols = {row[1] for row in database.execute('PRAGMA table_info("world_meta")').fetchall()}
                require("updated_ms" in meta_cols, "Schema 7 world_meta.updated_ms missing")
                pref_cols = {row[1] for row in database.execute('PRAGMA table_info("profile_prefs")').fetchall()}
                require({"profile", "canvas", "reviewed_revision", "bookmarks_json", "bookmarks_updated_ms", "updated_ms"}.issubset(pref_cols),
                        "Schema 7 profile_prefs columns missing")
                for p_prof, p_canvas, p_rev, p_bm_json, p_bm_ms, p_upd_ms in database.execute(
                    "SELECT profile,canvas,reviewed_revision,bookmarks_json,bookmarks_updated_ms,updated_ms FROM profile_prefs"
                ):
                    identifier(p_prof)
                    identifier(p_canvas)
                    require(type(p_rev) is int and p_rev >= 0, "Invalid profile_prefs reviewed_revision")
                    require(type(p_bm_ms) is int and p_bm_ms >= 0, "Invalid profile_prefs bookmarks_updated_ms")
                    require(type(p_upd_ms) is int and p_upd_ms >= 0, "Invalid profile_prefs updated_ms")
                    require(isinstance(p_bm_json, str) and len(p_bm_json.encode("utf-8")) <= 32 * 1024,
                            "Invalid profile_prefs bookmarks_json")
                    bookmarks = json.loads(p_bm_json)
                    require(isinstance(bookmarks, list) and len(bookmarks) <= 128, "Invalid profile_prefs bookmarks list")
            if wschema == 8:
                world_blob_sizes = {
                    (c, h): total
                    for c, h, total in database.execute("SELECT canvas,hash,total FROM world_blobs")
                }
                for l_canvas, l_rev, l_layers_raw, l_order_raw, l_patches in database.execute(
                    "SELECT canvas,layers_revision,layers_json,layer_order_json,patch_count FROM world_layers_state"
                ):
                    identifier(l_canvas)
                    require(type(l_rev) is int and l_rev >= 0, "Invalid Schema 8 layers_revision")
                    require(type(l_patches) is int and l_patches >= 0, "Invalid Schema 8 patch_count")
                    require(isinstance(l_layers_raw, bytes) and len(l_layers_raw) <= 8192, "Invalid Schema 8 layers_json")
                    require(isinstance(l_order_raw, bytes) and len(l_order_raw) <= 256, "Invalid Schema 8 layer_order_json")
                    layers_list = json.loads(l_layers_raw)
                    order_list = json.loads(l_order_raw)
                    require(isinstance(layers_list, list) and len(layers_list) == 8, "Invalid Schema 8 layers array")
                    require(isinstance(order_list, list) and sorted(order_list) == list(range(8)), "Invalid Schema 8 layer_order permutation")
                for o_canvas, o_kind, o_id, o_layer in database.execute(
                    "SELECT canvas,kind,id,layer FROM world_object_layers"
                ):
                    identifier(o_canvas)
                    require(o_kind in (0, 1), "Invalid Schema 8 world_object_layers kind")
                    identifier(o_id)
                    require(type(o_layer) is int and 0 <= o_layer < 8, "Invalid Schema 8 object layer index")
                for p_canvas, p_id, p_owner, p_device, p_layer, p_vis, p_created, p_changed in database.execute(
                    "SELECT canvas,patch,owner,device,layer,visible,created_revision,changed_revision FROM world_patches_idx"
                ):
                    identifier(p_canvas)
                    identifier(p_id)
                    identifier(p_owner)
                    identifier(p_device)
                    require(type(p_layer) is int and 0 <= p_layer < 8, "Invalid Schema 8 patch layer index")
                    require(p_vis in (0, 1), "Invalid Schema 8 patch visible flag")
                    require(type(p_created) is int and p_created > 0 and type(p_changed) is int and p_changed >= p_created,
                            "Invalid Schema 8 patch revision bounds")
                for b_canvas, b_hash, b_len, b_w, b_h, b_color in database.execute(
                    "SELECT canvas,hash,byte_len,width,height,color_type FROM world_canvas_blobs"
                ):
                    identifier(b_canvas)
                    require(isinstance(b_hash, str) and re.fullmatch("[0-9a-f]{64}", b_hash), "Invalid Schema 8 canvas blob hash")
                    require(type(b_len) is int and 0 < b_len <= 4 * 1024 * 1024, "Invalid Schema 8 canvas blob byte_len")
                    require(type(b_w) is int and 1 <= b_w <= 2048 and type(b_h) is int and 1 <= b_h <= 2048,
                            "Invalid Schema 8 canvas blob dimensions")
                    require(b_color in (0, 1), "Invalid Schema 8 canvas blob color_type")
                    require(b_color != 1 or b_len <= 2 * 1024 * 1024, "Invalid Schema 8 Gray8 canvas blob byte_len")
                    require(world_blob_sizes.get((b_canvas, b_hash)) == b_len, "Schema 8 world_canvas_blobs missing backing world_blobs entry")
                for s_canvas, s_device, s_hash, s_prof, s_total, s_recv, s_data in database.execute(
                    "SELECT canvas,device,hash,profile,total_bytes,received_bytes,data FROM world_patch_staging"
                ):
                    identifier(s_canvas)
                    identifier(s_device)
                    identifier(s_prof)
                    require(isinstance(s_hash, str) and re.fullmatch("[0-9a-f]{64}", s_hash), "Invalid Schema 8 patch staging hash")
                    require(type(s_total) is int and 0 < s_total <= 4 * 1024 * 1024, "Invalid Schema 8 patch staging total_bytes")
                    require(type(s_recv) is int and 0 <= s_recv <= s_total, "Invalid Schema 8 patch staging received_bytes")
                    require(isinstance(s_data, bytes) and len(s_data) == s_total, "Invalid Schema 8 patch staging data length")
            for canvas, owner, initial_name, revision, state_body, digest in database.execute(
                "SELECT id,owner,initial_name,revision,state,hash FROM worlds ORDER BY id"
            ):
                require(len(state_body) == 0, "Schema 6/7/8 worlds.state must be empty")
                meta = database.execute(
                    "SELECT chain_hash,stroke_count,media_count,tour_count FROM world_meta WHERE canvas=?",
                    (canvas,),
                ).fetchone()
                require(meta is not None and meta[0] == digest, "Canvas schema 6/7/8 metadata mismatch")
                if wschema in (7, 8):
                    updated_ms = database.execute("SELECT updated_ms FROM world_meta WHERE canvas=?", (canvas,)).fetchone()
                    require(updated_ms is not None and type(updated_ms[0]) is int and updated_ms[0] >= 0,
                            "Canvas schema 7/8 updated_ms mismatch")
                meta_chain, stroke_count, media_count, tour_count = meta
                chain = chain_hash_init(canvas, owner, initial_name)
                event_count = 0
                for event_revision, body, event_hash in database.execute(
                    "SELECT revision,body,hash FROM world_events WHERE canvas=? ORDER BY revision", (canvas,)
                ):
                    event_count += 1
                    decoded = decode_event_body(body)
                    require(event_revision == event_count and sha(decoded) == event_hash, "Canvas event history mismatch")
                    chain = chain_hash_step(chain, event_revision, event_hash)
                require(event_count == revision, "Canvas event revision count mismatch")
                require(chain == digest and chain == meta_chain, "Canvas chain hash mismatch")
                stroke_rows = database.execute(
                    "SELECT stroke,owner,device,points,visible,created_revision,changed_revision FROM world_strokes_idx WHERE canvas=? ORDER BY stroke",
                    (canvas,),
                ).fetchall()
                require(len(stroke_rows) == stroke_count, "Canvas stroke index count mismatch")
                media_idx_count = database.execute("SELECT COUNT(*) FROM world_media_idx WHERE canvas=?", (canvas,)).fetchone()[0]
                require(media_idx_count == media_count, "Canvas media index count mismatch")
                tour_idx_count = database.execute("SELECT COUNT(*) FROM world_tours_idx WHERE canvas=? AND present=1", (canvas,)).fetchone()[0]
                require(tour_idx_count == tour_count, "Canvas tour index count mismatch")
                for c_rev, c_sha, c_bytes, c_body in database.execute(
                    "SELECT revision,compressed_sha256,compressed_bytes,body_zlib FROM world_checkpoints WHERE canvas=? ORDER BY revision",
                    (canvas,),
                ):
                    require(0 < c_rev <= revision and len(c_body) == c_bytes and sha(c_body) == c_sha, "Canvas checkpoint integrity mismatch")
                canvas_entry = {
                    "canvas": identifier(canvas),
                    "revision": revision,
                    "state_sha256": digest,
                    "event_count": event_count,
                    "stroke_count": stroke_count,
                    "stroke_ids_sha256": sha(encoded([r[0] for r in stroke_rows])),
                    "stroke_metadata_sha256": sha(encoded([list(r) for r in stroke_rows])),
                    "media_count": media_count,
                    "tour_count": tour_count,
                }
                if wschema == 8:
                    patch_idx_count = database.execute("SELECT COUNT(*) FROM world_patches_idx WHERE canvas=?", (canvas,)).fetchone()[0]
                    ls_row = database.execute("SELECT patch_count FROM world_layers_state WHERE canvas=?", (canvas,)).fetchone()
                    expected_patches = ls_row[0] if ls_row is not None else 0
                    require(patch_idx_count == expected_patches, "Canvas Schema 8 patch index count mismatch")
                    canvas_entry["patch_count"] = patch_idx_count
                canvases[canvas] = canvas_entry
        else:
            for canvas, revision, state_body, digest in database.execute("SELECT id,revision,state,hash FROM worlds ORDER BY id"):
                require(len(state_body) <= 32 * 1024 * 1024 and sha(state_body) == digest, "Canvas state hash mismatch")
                state = json.loads(state_body)
                require(state["canvas"] == canvas and state["revision"] == revision, "Canvas revision mismatch")
                event_count = 0
                for event_revision, body, event_hash in database.execute("SELECT revision,body,hash FROM world_events WHERE canvas=? ORDER BY revision", (canvas,)):
                    event_count += 1
                    require(event_revision == event_count and sha(body) == event_hash, "Canvas event history mismatch")
                require(event_count == revision, "Canvas event revision count mismatch")
                canvases[canvas] = {"canvas": identifier(canvas), "revision": revision, "state_sha256": digest,
                                    "event_count": event_count, "stroke_count": len(state["strokes"]),
                                    "stroke_ids_sha256": sha(encoded(sorted(state["strokes"]))),
                                    "stroke_metadata_sha256": sha(encoded(state["strokes"])),
                                    "media_count": len(state["media"]), "tour_count": len(state["tours"])}
        if user_ver == 9:
            cred_cols = {row[1] for row in database.execute('PRAGMA table_info("local_credentials")').fetchall()}
            require(
                {"profile", "username", "username_display", "password_hash", "created_ms", "updated_ms"}.issubset(cred_cols),
                "Schema 9 local_credentials columns missing",
            )
            reset_cols = {row[1] for row in database.execute('PRAGMA table_info("local_password_resets")').fetchall()}
            require(
                {"verifier", "profile", "expires_ms", "revoked", "used_ms", "created_ms"}.issubset(reset_cols),
                "Schema 9 local_password_resets columns missing",
            )
            has_identity_accounts = bool(
                database.execute("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='identity_accounts')").fetchone()[0]
            )
            local_profiles = set()
            for c_prof, c_user, c_disp, c_hash, c_created, c_updated in database.execute(
                "SELECT profile,username,username_display,password_hash,created_ms,updated_ms FROM local_credentials"
            ):
                identifier(c_prof)
                require(
                    isinstance(c_user, str) and LOCAL_USERNAME_RE.fullmatch(c_user) and ".." not in c_user,
                    "Invalid Schema 9 local_credentials username",
                )
                require(
                    isinstance(c_disp, str) and c_disp.isascii() and c_disp.lower() == c_user,
                    "Invalid Schema 9 local_credentials username_display",
                )
                require(
                    isinstance(c_hash, str) and 32 <= len(c_hash.encode("utf-8")) <= 512 and c_hash.startswith("$argon2id$"),
                    "Invalid Schema 9 local_credentials password_hash",
                )
                require(type(c_created) is int and c_created >= 0 and type(c_updated) is int and c_updated >= 0,
                        "Invalid Schema 9 local_credentials timestamps")
                if has_identity_accounts:
                    linked = database.execute(
                        "SELECT EXISTS(SELECT 1 FROM identity_accounts WHERE issuer=? AND profile=?)",
                        (LOCAL_ISSUER, c_prof),
                    ).fetchone()[0]
                    require(linked == 1, "Schema 9 local_credentials missing identity_accounts mapping")
                local_profiles.add(c_prof)
            for r_ver, r_prof, r_exp, r_rev, r_used, r_created in database.execute(
                "SELECT verifier,profile,expires_ms,revoked,used_ms,created_ms FROM local_password_resets"
            ):
                require(isinstance(r_ver, str) and re.fullmatch("[0-9a-f]{64}", r_ver),
                        "Invalid Schema 9 local_password_resets verifier")
                identifier(r_prof)
                require(r_prof in local_profiles, "Schema 9 local_password_resets missing local_credentials profile")
                require(type(r_exp) is int and r_exp > 0, "Invalid Schema 9 local_password_resets expires_ms")
                require(r_rev in (0, 1), "Invalid Schema 9 local_password_resets revoked flag")
                require(r_used is None or (type(r_used) is int and r_used >= 0), "Invalid Schema 9 local_password_resets used_ms")
                require(type(r_created) is int and r_created >= 0, "Invalid Schema 9 local_password_resets created_ms")
        matched_games, matched_canvases = [], []
        if expectations is not None:
            require(expectations.get("schema") == 1, "Unknown expectation schema")
            for expected in expectations["games"]:
                key = (expected["room"], expected["game"])
                require(key in games, "Acknowledged game missing")
                actual = games[key]
                require(actual["phase"] in ("reveal", "archived"), "Acknowledged game is not terminal")
                for field in ("accepted_entries", "authors", "art"):
                    require(actual[field] == expected[field], "Acknowledged game content mismatch")
                require(actual["revision"] >= expected.get("minimum_revision", 0), "Acknowledged game revision missing")
                matched_games.append(expected["game"])
            for expected in expectations["canvases"]:
                require(expected["canvas"] in canvases, "Acknowledged canvas missing")
                actual = canvases[expected["canvas"]]
                require("revision" in expected and "stroke_count" in expected, "Canvas revision/count expectations required")
                for field, value in expected.items():
                    require(field in actual and actual[field] == value, "Acknowledged canvas content mismatch")
                matched_canvases.append(expected["canvas"])
        if require_populated:
            require(matched_games and matched_canvases and complete_count > 0, "Populated acknowledgement expectations required")
        return {"tables": tables, "games": [games[key] for key in sorted(games)], "canvases": [canvases[key] for key in sorted(canvases)],
                "complete_objects": complete_count, "complete_object_bytes": complete_bytes,
                "matched_games": matched_games, "matched_canvases": matched_canvases}


def compare_restored(source, restored, before, after, allow_reconnect=False):
    """The restore CLI opens Store once: validate its exact Room::restart effects."""
    require(set(before["tables"]) == set(after["tables"]), "Restored content table set differs")
    for table in before["tables"]:
        if table != "rooms":
            require(before["tables"][table] == after["tables"][table], "Restored content table differs")
    with contextlib.closing(sqlite3.connect(pathlib.Path(source).resolve().as_uri() + "?mode=ro", uri=True)) as original, \
         contextlib.closing(sqlite3.connect(pathlib.Path(restored).resolve().as_uri() + "?mode=ro", uri=True)) as recovered:
        old_rows = original.execute("SELECT id,snapshot FROM rooms ORDER BY id").fetchall()
        new_rows = recovered.execute("SELECT id,snapshot FROM rooms ORDER BY id").fetchall()
        require(len(old_rows) == len(new_rows), "Restored room count differs")
        for (old_id, old_body), (new_id, new_body) in zip(old_rows, new_rows):
            require(old_id == new_id, "Restored room identity differs")
            old, new = json.loads(old_body), json.loads(new_body)
            expected = copy.deepcopy(old)
            expected["revision"] += 1
            require(type(new["last_now_ms"]) is int and new["last_now_ms"] >= 0, "Invalid restored clock")
            expected["last_now_ms"] = new["last_now_ms"]
            for member in expected["members"] + expected.get("waiting", []):
                member["connected"] = False
            if allow_reconnect:
                old_members = expected["members"] + expected.get("waiting", [])
                new_members = new["members"] + new.get("waiting", [])
                require(len(old_members) == len(new_members), "Membership changed during restart")
                for member, observed in zip(old_members, new_members):
                    require(type(observed["connected"]) is bool, "Invalid connection state")
                    member["connected"] = observed["connected"]
                    expected["revision"] += int(observed["connected"])
            if expected["phase"] in ("drawing", "transfer"):
                if expected["paused"] is None:
                    deadline = expected["deadline_ms"]
                    expected["remaining_ms"] = None if deadline is None else max(0, deadline - old["last_now_ms"])
                    expected["deadline_ms"] = None
                expected["paused"] = "restart"
            require(expected == new, "Restored room differs beyond exact restart transition")
    return {"identical_nonroom_tables": len(before["tables"]) - 1, "validated_room_restart_transitions": len(old_rows),
            "reconnect_presence_transitions_allowed": allow_reconnect,
            "all_room_art_and_permissions_preserved": True}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--database", required=True, type=pathlib.Path)
    parser.add_argument("--expectations", type=pathlib.Path)
    parser.add_argument("--require-populated", action="store_true")
    args = parser.parse_args()
    print(json.dumps(inspect(args.database, read_json(args.expectations) if args.expectations else None, args.require_populated), indent=2))

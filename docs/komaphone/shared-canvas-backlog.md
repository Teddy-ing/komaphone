# Komaphone Shared Canvas — Plain-English Roadmap & Tracked Backlog

*Last updated: 2026-12-21 (Phase 0 & Phase 1 implemented locally on `main`, pending coordinated GCP + Client rollout)*

This document is the single living tracker for deferred playtest findings, owner product decisions, and upcoming Shared Canvas milestones. Instead of abandoning deferred items in old audit reports or piling more fragile fallback band-aids onto the flattened CPU tile cache, every future `/run-videos` audit logs new evidence against these entries so recurring pain rises to the top cleanly.

---

## 1. Recommended Execution Sequence

No permanent dual-renderer rollback switch is planned — each phase ships as a standalone, gate-verified release (keeping archived Candidate ZIPs and `Start-Komaphone-Safe-GPU.exe` CPU fallback intact) and gets a real playtest before moving to the next stage.

| Stage | Scope | Deploy Type | What You Feel After Playtesting |
|---|---|---|---|
| **Phase 0** | **Quick UX Wins** (`UDB-11` top search bar, `TBF-03-SKIP` Opt B override badge + Reset) | Client-only | Faster brush search and clear visibility/reset for modified brush presets. |
| **Phase 1** | **Server-Paired Multiplayer & Layer Upgrade** (`S-04a` batched fast uploads, `S-03b` idle peer active-layer dot, `TBF-04` per-layer blend modes + Lock Transparent Pixels, `S-04b` peer-interleaved sync) | **1 coordinated GCP + Client rollout** | 50 rapid Undos upload in `<1 s`, see friends' active layers even between strokes, Photoshop/Procreate-style per-layer blend modes, smoother concurrent drawing. **Unlocks per-layer blend modes in the wire/DB before GPU work starts so Phases 2–5 stay 100% client-only.** |
| **Phase 2** | **Approach 1 — GPU Layer Compositing** (`TRL-07`) | Client-only | Hiding/unhiding layers, opacity changes, reordering, and per-layer blend modes become **instant (`0 ms`)**; drawing on Layer 1 never rebuilds Layers 2–8; deletes fragile visibility-placeholder hacks (`EW-03`, live split-band hacks). |
| **Phase 3** | **Approach 2 — GPU Zoom-Out Mip Pyramid** (`TRL-09-SKIP` Part A) | Client-only | Zooming out shrinks already-rendered sharp tiles on the GPU instead of re-drawing 15,000 strokes on CPU — eliminates stale zoom-out squares and pan voids. |
| **Phase 4** | **Approach 3 — Baked History Checkpoints + Incremental Review (`REV-01`)** | Client-only | 15,000+ stroke canvases feel as fast as brand-new canvases on Undo, pan, and deep zoom; fast Review (`40x–512x`) stamps new strokes incrementally instead of re-baking from stroke #1 or chunking in `500 ms` leaps. |
| **Phase 5** | **Approach 4 — GPU Brush Rasterization Shaders** (`TRL-09-SKIP` Part B) | Client-only | Even zooming straight into `50×–120×` on dense multi-bristle artwork renders in milliseconds instead of 4–7 s checkerboards (CPU path retained for Safe-GPU/exports). |
| **Later / Polish** | **Custom Home Screen Example Artwork** | Client-only | Owner-supplied artwork for the Home screen Party Games, Shared Canvas, and Solo Drawing cards. |

---

## 2. Active Backlog Items

### A. Quick Client UX Wins (Phase 0 — First Priority alongside Phase 1)

| ID | Status | Owner Decision / Plan | Playtest Sightings |
|---|---|---|---|
| **UDB-11** | **Implemented (local on `main`, pending coordinated GCP + Client rollout)** | Moved the Brush Presets search box + category filter to the **top** of the panel, eliminated dangling top-scroll captions/sliver hits, and kept **4 compact columns** with start-of-name labels (`5a1bfdbc7`, `8997f6584`). | Audit #3 (`2026-12-19`, `57:56–58:39`, 25 s Grass hunt) |
| **TBF-03-SKIP** | **Implemented — Option B (local on `main`, pending coordinated GCP + Client rollout)** | Preserved all 11 per-preset override fields (`Blend Mode`, `Opacity`, `Behind`, etc.) across preset switches, added a **visible on-tile `Mod` badge**, and added a visible **Reset** action synced cleanly across tools (`5a1bfdbc7`, `8997f6584`). | Audit #3 (`2026-12-19`, `06:48–06:55`, `57:56–58:39`) |

### B. Multiplayer, Sync & Layer Features (Phase 1 — Server + Client)

| ID | Status | Scope & Plain-English Goal | Playtest Sightings |
|---|---|---|---|
| **S-04a** | **Implemented (local on `main`, pending coordinated GCP + Client rollout)** | **Batched fast uploads (`Action::AppendBatch`, world wire v8):** Uploads queued strokes/undos in batches (up to `64` ops / `1 MiB`) with atomic server batch commit and single-op fallback quarantine so 50 rapid Undos upload in one round-trip (`5e96b13ef`, `3a5274d85`). | Audit #3 (`2026-12-19`, `00:40–00:45`, `31:51–32:04`, `51:00–54:00`) |
| **S-03b** | **Implemented (local on `main`, pending coordinated GCP + Client rollout)** | **Idle peer active-layer dot (`wire::Peer::active_layer`, world wire v8):** Broadcasts each collaborator's selected layer over WS/HTTP presence between strokes and renders solid (drawing), crisp hollow (idle-active), and dimmed hollow (away) layer dots across themes (`5e96b13ef`, `3a5274d85`, `e55cc55b6`). | Audit #3 (`2026-12-19`, `05:46–05:57`, `20:51`, `22:06–22:13`) |
| **TBF-04** | **Implemented (local on `main`, pending coordinated GCP + Client rollout)** | **Per-layer Blend Modes (`WorldLayer::blend_mode`, 16 modes) & Lock Transparent Pixels (`lock_alpha` / `preserve_alpha`):** Zero-artifact W3C premul compositing, 3-band `DynamicSplitCache` isolation, `HIC-12` engine/server/Paint Bucket alpha-lock enforcement, live preview clipping, grouped 16-mode Blend ComboBox, and Alpha Lock chip/badges (`5e96b13ef`, `3a5274d85`, `e55cc55b6`, `5ca1cc060`, `2253b05e0`). | Audit #3 (`2026-12-19`, `16:36–17:33`) |
| **S-04b** | **Implemented (local on `main`, pending coordinated GCP + Client rollout)** | **Incremental peer-interleaved sync re-indexing:** Fallible read-only pre-pass `WorldSceneIndex::reconcile_diverged` (`HIC-14`) + prefix-guarded `is_live_undo_or_hide` re-index peer-interleaved optimistic revision shifts without full local renderer rebuilds (`5ca1cc060`). | Audit #3 (`2026-12-19`, `04:21`, `13:33`, `49:13`) |

### C. Shared Canvas Graphics & GPU Progression (Phases 2–5 — Client-Only)

| ID | Phase | Plain-English Goal & Why It Matters | Playtest Sightings |
|---|---|---|---|
| **TRL-07** | **Phase 2 — Approach 1** | **Per-layer tile caching + GPU Layer Compositing:** Store each layer's tiles separately and stack/blend all 8 layers live on the GPU every frame (reusing patterns already proven in `photocraft-gpu`). Makes layer hide/unhide/opacity/reorder instant (`0 ms`), eliminates Layer 1 rebuild overhead, and removes fragile visibility-placeholder hacks. | Audit #3 (`2026-12-19`, `11:01–11:35`: >3 s hide delay, 5.5 s zoom-out whiteout, 2–3 s unhide whiteouts) |
| **TRL-09-A** | **Phase 3 — Approach 2** | **GPU Zoom-Out Mip Pyramid:** Downsample already-rendered fine tiles `2×` at a time on the GPU when zooming out instead of re-rasterizing 15,000 strokes from scratch at every coarse zoom level. Eliminates stale zoom-out squares and pan voids. | Audit #3 (`2026-12-19`, `03:50`, `15:40`, `44:17`, `47:47`, `57:35`) |
| **TRL-CHK** | **Phase 4 — Approach 3** | **Baked History Checkpoints + Incremental Review:** Periodically freeze older stroke history per layer into cached pixel snapshots so rebuilding a tile only replays the newest ~50 strokes instead of 15,000+, keeping heavy canvases and high-speed Review smooth even on CPU/Safe-GPU. | Audit #3 (`2026-12-19` at `15k` revs) + Owner `v0.24.1` Review replay (`2026-12-21`) |
| **TRL-09-B** | **Phase 5 — Approach 4** | **GPU Brush Rasterization Shaders:** Move brush-dab stamping for common brushes onto GPU shaders (keeping CPU fallback for Safe-GPU & exact exports) so `50×–120×` deep-zoom painting and dense `Rake 2` strokes complete in milliseconds. | Audit #3 (`2026-12-19`, `06:08`, `17:04`, `26:04`, `45:24`, `52:11`: 4–7 s deep-zoom checkerboards) |

### D. Future / Deferred Improvements & Owner-Supplied Assets

| ID | Status | Goal |
|---|---|---|
| **REV-01** | **Deferred to Phase 4 / Later** | **High-speed Review (`40x+`) batchy (`boom-boom-boom`) playback during rapid-fire hair strokes:** `ReviewState::advance` runs at fixed revisions/sec (`4 × speed`), and `tick_review_clock` banks up to `MAX_REVIEW_CATCHUP_MS = 500 ms` while waiting for slow CPU tile bakes (`komaphone_world.rs:335-354`), then dumps up to `80` revisions in one jump. Deferred until later / solved cleanly alongside Phase 4 incremental forward tile stamping & baked checkpoints (plus optional catch-up pacing polish). *(Sighting: owner `v0.24.1` Review replay video, `2026-12-21`.)* |
| **HOME-ART** | **Planned (Later)** | Replace placeholder/default preview graphics on the Home screen cards (**Party Games**, **Shared Canvas**, **Solo Drawing**) with owner-supplied custom artwork once provided. |

---

## 3. Monitored Only (Watch in `v0.24.2+` — Do Not Patch Yet)

| ID | Reason We're Monitoring Instead of Patching | Revisit Trigger |
|---|---|---|
| **TRL-03-EW** | Cancelling in-flight `KIND_STATIC` jobs on every stroke directly conflicts with `v0.22.3`'s `near_current` anti-starvation architecture. Now that `TRL-01` (cache poisoning) is fixed in `v0.24.2`, monitor first. | If stuck tiles recur on `v0.24.2+` during rapid strokes, revisit with a staleness threshold or resolve via Phases 2–4. |
| **TRL-03-SKIP** | Per-stroke brush work cap (`MAX_BRUSH_WORK_SAMPLES = 268M`) and retry-exhaustion backoff policy. | Only if a dense custom brush visibly drops/parks tiles on `v0.24.2+`. |
| **S-02b-SKIP** | `"Loading shared media…"` wording polish and `FetchMedia` vs upload worker interleaving (primary spam triggers already fixed by `S-02a` + `TRL-05` in `v0.24.2`). | Only if spurious media-loading toasts still appear on `v0.24.2+`. |
| **TRL-10** | Three pre-existing world-anchored marks (`17:08`, `18:00`, `20:04`) suspected to be old baked strokes/fills rather than a live renderer bug. | Inspect saved canvas archive only if fresh unexpected static marks appear on `v0.24.2+`. |

---

## 4. Closed / Intentionally Left As-Is (Owner Confirmed `2026-12-21`)

| ID | Owner Decision | Rationale |
|---|---|---|
| **TBF-06** | **Keep as-is** | Leave stock `Oil Bristle` brush preset unchanged. |
| **TBF-05-SKIP** | **Keep as-is** | Keep 0-lag Windows hardware `+` crosshair above `128 px` rather than adding software crosshair lag. |
| **TRL-04-SKIP** | **Keep as-is** | Keep instant progressive per-tile Undo (no multi-tile swap delay — delays make it hard to track rapid small Undos). |
| **UDB-06** | **Ignore / Closed** | No Shared Canvas → Advanced Editor bridge needed. |

# Komaphone Shared Canvas — Plain-English Roadmap & Tracked Backlog

*Last updated: 2026-12-29 (Run 2 Phase 4 — `TRL-CHK`, `REV-01`, `SKIP24-01`, `SKIP24-02`/`GPU-06`, `GPU-01` Opt A, and `WSCF-03` Opt A — shipped in Client Release `v0.25.9` / Candidate 29 along with `v0.25.7` Local Canvases and `v0.25.8` Candidate 26 easy wins; Run 3 `TRL-09-B` is next up)*

This document is the single living tracker for deferred playtest findings, owner product decisions, and upcoming Shared Canvas milestones. Instead of abandoning deferred items in old audit reports or piling more fragile fallback band-aids onto the flattened CPU tile cache, every future `/run-videos` audit logs new evidence against these entries so recurring pain rises to the top cleanly.

---

## 1. Recommended Execution Sequence

No permanent dual-renderer rollback switch is planned — each run ships as a standalone, gate-verified release (keeping archived Candidate ZIPs and `Start-Komaphone-Safe-GPU.exe` CPU fallback intact) with strong automated self-verification (pixel-exact CPU parity tests, 15k-stroke stress benchmarks, and headless `wgpu` visual captures) followed by a short **5–10 minute live sanity playtest** before starting the next run.

| Run / Stage | Scope | Status / Deploy Type | What You Feel After Playtesting |
|---|---|---|---|
| **Phases 0 + 1** | **Quick UX Wins + Server-Paired Multiplayer & Layer Upgrade** (`UDB-11`, `TBF-03-SKIP` Opt B, `S-04a`, `S-03b`, `TBF-04`, `S-04b`) | **Shipped (`v0.25.0` / Candidate 20)** — GCP + Client | Top Brush Presets search bar, `Mod` badge + Reset, batched fast uploads (`Action::AppendBatch`), idle peer layer dots, 16 per-layer blend modes + Alpha Lock, and smoother concurrent drawing. Protocol/schema groundwork is done so all GPU runs stay **100% client-only**. |
| **Run 1 (Phases 2 + 3)** | **Approach 1 — GPU Layer Compositing (`TRL-07`) + Approach 2 — GPU Zoom-Out Mip Pyramid (`TRL-09-A`)** + playtest hardening (`SKIP-01` `0 Hz` idle, `SKIP-02` 8-layer budgets, Group B `SKIP-04`/`EW-10`, `SKIP23-05` Safe-GPU modal, `EW-01..09`, `EW23-01..14`, `EW24-01..07`, `WS-TLS`; plus Candidate 26 audit foundation fixes `LS-01..LS-04`, `GPU-02`, `GPU-05`, `WSCF-01/02/04`) | **Shipped (`v0.25.5` / Candidate 25; hardened in `v0.25.8`, published in `v0.25.9`)** — Client-only | Hiding/unhiding layers, opacity, reordering, and all 16 per-layer blend modes become **instant (`0 ms`)**; drawing on Layer 1 never rebuilds Layers 2–8; zooming out shrinks already-rendered sharp tiles on the GPU; settled idle drops to `0 Hz`; 8-layer & 26-order spiral zoom stay clean; live `wss://` WebSockets connect cleanly without `rustls` `CryptoProvider` panics; `v0.25.8` eliminates mid-stroke/post-commit `16×16` coarse blobs, 1–4 frame stroke blink-outs, hair contrast strobing, cold-open white columns, and spurious `"999+ new"` solo badges. |
| **Run 2 (Phase 4)** | **Approach 3 — Baked History Checkpoints (`TRL-CHK`) + Incremental Review (`REV-01`) + Deep-Spiral/Index Scaling (`SKIP24-01`, `SKIP24-02` / `GPU-06`) + Folded Polish (`GPU-01` Opt A, `WSCF-03` Opt A)** | **Shipped (`v0.25.9` / Candidate 29)** — Client-only | 15,000+ stroke canvases and extreme nested spirals feel as fast as brand-new canvases on Undo, pan, stroke commit, and deep zoom: `TRL-CHK` delivers **13.9–16.6×** faster append & post-cutoff Undo (`4.19–5.37 ms` vs `69.4–73.5 ms` full replay, `0 LSB` per-layer & `<= 1 LSB` 16-blend parity), `SKIP24-02`/`GPU-06` brings `WorldState` commits/Undos to **`0.004–0.007 ms`** and `WorldSceneIndex` to **`0.09–0.14 ms`** (`0` untouched-layer clones, `0` `LiveTileBrushRing` async drops), `SKIP24-01` yields **1.83–2.26×** (`0 LSB`) speedup on enclosing deep spirals, `REV-01` runs **`40x` at 42.6–43.3× (`6.4 ms` p50, `<= 6` revs/step)** and **`512x` at 18.6–18.8× (`13.6–14.2 ms` p50)** with `0` whiteouts and `0` `.ktile` writes, `GPU-01` Opt A eliminates rapid `406× → 4×` depth-0 white cutouts while preserving strict deep-zoom `LOD < 88` spiral protection, and `WSCF-03` Opt A disambiguates duplicate canvas names across folders in the header pill and Gallery picker. |
| **Run 3 (Phase 5)** | **Approach 4 — GPU Brush Rasterization Shaders (`TRL-09-B`)** *(standalone last after Run 2 playtest — scope right-sized to whatever still feels slow)* | **Next Up (after Run 2 sanity playtest)** — Client-only | Even zooming straight into `50×–120×` on dense multi-bristle artwork renders in milliseconds instead of 4–7 s checkerboards (CPU path retained for Safe-GPU/exports). |
| **Later / Polish** | **Custom Home Screen Example Artwork (`HOME-ART`)** | Planned — Client-only | Owner-supplied artwork for the Home screen Party Games, Shared Canvas, and Solo Drawing cards. |

### Playtest & Self-Verification Gate Between Runs
- **Agent self-verification (mandatory before shipping each run):** pixel-exact parity tests against the CPU oracle across all 8 layers / 16 blend modes / Alpha Lock / Undo, synthetic 15k-stroke stress benchmark (checking frame times, VRAM caps, and zero tile leaks), headless `wgpu` visual captures, and isolated launcher smoke.
- **Owner sanity playtest (5–10 min between runs, no full 1-hour audit required unless something looks off):** open a heavy canvas, toggle layers/blend modes, zoom in/out fast, draw on Layer 1, mash Undo, and spot-check Review playback. Optional minimal GPU overlay (`FPS`, `frametime ms`, `VRAM MB`, `GPU %`, `CPU %` — frame-rate limiter OFF) is helpful when recording a sanity clip.

---

## 2. Active Backlog Items

### A. Quick Client UX Wins (Phase 0 — First Priority alongside Phase 1)

| ID | Status | Owner Decision / Plan | Playtest Sightings |
|---|---|---|---|
| **UDB-11** | **Shipped (`v0.25.0` / Candidate 20)** | Moved the Brush Presets search box + category filter to the **top** of the panel, eliminated dangling top-scroll captions/sliver hits, and kept **4 compact columns** with start-of-name labels (`5a1bfdbc7`, `8997f6584`). | Audit #3 (`2026-12-19`, `57:56–58:39`, 25 s Grass hunt) |
| **TBF-03-SKIP** | **Shipped (`v0.25.0` / Candidate 20 — Option B)** | Preserved all 11 per-preset override fields (`Blend Mode`, `Opacity`, `Behind`, etc.) across preset switches, added a **visible on-tile `Mod` badge**, and added a visible **Reset** action synced cleanly across tools (`5a1bfdbc7`, `8997f6584`). | Audit #3 (`2026-12-19`, `06:48–06:55`, `57:56–58:39`) |

### B. Multiplayer, Sync & Layer Features (Phase 1 — Server + Client)

| ID | Status | Scope & Plain-English Goal | Playtest Sightings |
|---|---|---|---|
| **S-04a** | **Shipped (`v0.25.0` / Candidate 20)** | **Batched fast uploads (`Action::AppendBatch`, world wire v8):** Uploads queued strokes/undos in batches (up to `64` ops / `1 MiB`) with atomic server batch commit and single-op fallback quarantine so 50 rapid Undos upload in one round-trip (`5e96b13ef`, `3a5274d85`). | Audit #3 (`2026-12-19`, `00:40–00:45`, `31:51–32:04`, `51:00–54:00`) |
| **S-03b** | **Shipped (`v0.25.0` / Candidate 20)** | **Idle peer active-layer dot (`wire::Peer::active_layer`, world wire v8):** Broadcasts each collaborator's selected layer over WS/HTTP presence between strokes and renders solid (drawing), crisp hollow (idle-active), and dimmed hollow (away) layer dots across themes (`5e96b13ef`, `3a5274d85`, `e55cc55b6`). | Audit #3 (`2026-12-19`, `05:46–05:57`, `20:51`, `22:06–22:13`) |
| **TBF-04** | **Shipped (`v0.25.0` / Candidate 20)** | **Per-layer Blend Modes (`WorldLayer::blend_mode`, 16 modes) & Lock Transparent Pixels (`lock_alpha` / `preserve_alpha`):** Zero-artifact W3C premul compositing, 3-band `DynamicSplitCache` isolation, `HIC-12` engine/server/Paint Bucket alpha-lock enforcement, live preview clipping, grouped 16-mode Blend ComboBox, and Alpha Lock chip/badges (`5e96b13ef`, `3a5274d85`, `e55cc55b6`, `5ca1cc060`, `2253b05e0`). | Audit #3 (`2026-12-19`, `16:36–17:33`) |
| **S-04b** | **Shipped (`v0.25.0` / Candidate 20)** | **Incremental peer-interleaved sync re-indexing:** Fallible read-only pre-pass `WorldSceneIndex::reconcile_diverged` (`HIC-14`) + prefix-guarded `is_live_undo_or_hide` re-index peer-interleaved optimistic revision shifts without full local renderer rebuilds (`5ca1cc060`). | Audit #3 (`2026-12-19`, `04:21`, `13:33`, `49:13`) |

### C. Shared Canvas Graphics & GPU Progression (3 Client-Only Runs)

| ID | Run / Phase | Plain-English Goal & Why It Matters | Playtest Sightings |
|---|---|---|---|
| **TRL-07** | **Run 1 (Phases 2 + 3) — Shipped (`v0.25.5`) & Hardened (`v0.25.8` / published `v0.25.9`)** | **Per-layer tile caching + GPU Layer Compositing:** Implemented per-layer `LayerTileKey` / `[DirtyLog; 8]` / `SceneDirtyDelta` / `KLTIL01\0` disk caching, `PerLayerTileAtlas` (`2080×2080×P`), 16-mode premul WGSL compositor (`Rgba16Float`/`Rgba8Unorm`), `SOURCE_ATOP_BLENDING` overlays, Frame-0 fill handoff, Safe-GPU `CpuTilePresenter` + mid-session `Fault::Lost` CPU fallback, and 4 per-frame 15k-stroke hotspots; deleted `DynamicSplitCache`, `WarmSplitBands`, `EW-03` placeholders, and `LiveFillOverlay`. Verified `0` CPU bakes / `0` GPU uploads on hide/opacity/16-blend/reorder (`0.39–0.54 ms` `cpu_p95`), `0` untouched-layer bakes on L1 drawing/undo, and `<= 1 LSB` 16-blend oracle parity. Hardened in `v0.25.8` (`38c984647`, published in `v0.25.9`) with `LS-01..LS-04`, `GPU-02`, and `GPU-05`. | Audit #3 (`2026-12-19`, `11:01–11:35`: >3 s hide delay, 5.5 s zoom-out whiteout, 2–3 s unhide whiteouts) & Candidate 26 audit (`2026-12-29`) |
| **TRL-09-A** | **Run 1 (Phases 2 + 3) — Shipped (`v0.25.5`) & Hardened (`v0.25.8` / published `v0.25.9`)** | **GPU Zoom-Out Mip Pyramid:** Implemented dyadic `2×2` GPU mip synthesis (`CompleteMip` depth `<= 3`, `O(depth)` upward propagation & empty-parent bridging, `gpu_satisfied` CPU coarse-bake skip) inside the unified `PerLayerTileAtlas`. Verified `168/168` `CompleteMip`, `0` CPU coarse bakes, `0` whiteouts/refining frames, `0.95 ms` `cpu_p95` zoom-out sweep, and **`7.03 ms` GPU mip vs `1,269.27 ms` CPU baseline (`180.5×` speedup)** on 15k strokes. Hardened in `v0.25.8` (`38c984647`, published in `v0.25.9`) against `CompleteMip`/`PartialMip` live-stroke handoff regressions (`LS-01..LS-04`). | Audit #3 (`2026-12-19`, `03:50`, `15:40`, `44:17`, `47:47`, `57:35`) & Candidate 26 audit (`2026-12-29`) |
| **TRL-CHK** | **Run 2 (Phase 4) — Shipped (`v0.25.9` / Candidate 29)** | **Baked History Checkpoints + Incremental Review (`REV-01`) + Deep-Spiral/Index Scaling (`SKIP24-01`, `SKIP24-02` / `GPU-06`):** Implemented bounded per-layer history checkpoints (`checkpoint.rs`, `a8ec35df6`, **13.9–16.6×** append & post-cutoff Undo speedup at 15k strokes, `0 LSB` per-layer & `<= 1 LSB` 16-blend parity, animated/pending-media guard), **`SKIP24-01`** cross-tile brush-space dab LRU cache + unsmoothed polyline chunk AABBs (`028f92b29`, `f076427b1`, **1.83–2.26×**, `0 LSB`), and **`SKIP24-02` / `GPU-06`** COW `CowMap` + chunked `CowEventLog` in `WorldState` (`1bf557142`, `51596bd47`), per-layer COW `WorldSceneIndex` (`f076427b1`), and multi-slot `LiveTileBrushRing` handoff with monotonic preview z-order (`4a8ef6757`, `eff7f545b`: `0.004–0.007 ms` `WorldState` & `0.09–0.14 ms` `WorldSceneIndex` commits/undos, `0` untouched-layer clones, `0` async drops, `0` tile/VRAM/checkpoint/dab-cache leaks across 20 canvas-switch + Review cycles). | Audit #3 (`2026-12-19` at `15k` revs), Owner `v0.24.1` Review replay (`2026-12-21`), Candidate 23 spiral stress audit (`2026-12-28`), & Candidate 26 playtest audit (`2026-12-29`: `GPU-06` 103–174 FPS commit spikes & 200→130 FPS rapid-undo slump) |
| **TRL-09-B** | **Run 3 (Phase 5) — Approach 4 (Next Up after Run 2 playtest)** | **GPU Brush Rasterization Shaders:** Move brush-dab stamping for common/heavy brushes onto GPU shaders (keeping CPU fallback for Safe-GPU & exact exports) so `50×–120×` deep-zoom painting and dense `Rake 2` strokes complete in milliseconds. Scope right-sized after Run 1 + Run 2 playtests. | Audit #3 (`2026-12-19`, `06:08`, `17:04`, `26:04`, `45:24`, `52:11`: 4–7 s deep-zoom checkerboards) |

### D. Future / Deferred Improvements & Owner-Supplied Assets

| ID | Status | Goal |
|---|---|---|
| **REV-01** | **Shipped (`v0.25.9` / Candidate 29)** | **High-speed Review (`40x+`) incremental forward stamping & smooth clock pacing (`a8ec35df6`, `4a8ef6757`):** Monotonic per-tile Review head stamping with disk-write suppression (`0` `.ktile` writes) and bounded `MAX_REVIEW_STEP_MS = 33 ms` pacing eliminates `500 ms` batchy jumps. Verified on 15k base + 2k hair-stroke burst: **`40x` 42.6–43.3×** (`6.41–6.42 ms` p50, `<= 6` revs/step, `99.1%` hits), **`128x` 31.1–31.3×**, **`256x` 24.7–24.8×**, **`512x` 18.6–18.8×** (`13.57–14.19 ms` p50, `96.6–96.7%` hits), `<= 1 LSB` GPU-vs-CPU parity, `66.02 / 264.06 MiB` VRAM peak, `0` whiteouts. *(Sighting: owner `v0.24.1` Review replay video, `2026-12-21`.)* |
| **GPU-01** | **Shipped (`v0.25.9` / Candidate 29 — Option A)** | **Last-resort depth-0 overview fallback on rapid zoom-out (`406× → 4×` white cutout, `aa5d56d24`):** Kept `MAX_LAYER_A_FALLBACK_LOD_DELTA = 4` as the primary pass and strictly enforced for all deep zoom (`target.lod < 88`, preserving `C23-01A`/`EW24-01` spiral protection), and added a depth-0 (`target.lod >= 88`) second-chance fallback against resident `pinned_overview` (`LOD 96/97`) tiles with `fully_covered = false` so urgent `ColdCoarse`/target bakes still run at top priority. *(Sighting: Candidate 26 playtest audit, `2026-12-29`, `14:32.22–14:32.25`.)* |
| **WSCF-03** | **Shipped (`v0.25.9` / Candidate 29 — Option A)** | **Disambiguate duplicate canvas names across folders (`6a81d076c`):** Shows a compact `folder / name` prefix in the active top header pill (`hud.rs`) ONLY when duplicate canvas names exist in the active catalog (preserving `1280×720` no-overlap width budgets), and displays muted folder subtitles in the Party/Solo Gallery `"Send to Shared Canvas"` target picker (`komaphone_gallery.rs`). *(Sighting: Candidate 26 playtest audit, `2026-12-29`, `11:21–12:00`.)* |
| **SKIP24-03** (`SKIP23-07`) | **Deferred (Monitor after Candidate 24/25)** | **Win32 pointer-history recovery (`GetMouseMovePointsEx` / `GetPointerInfoHistory`) in `crates/tablet/src/windows.rs`:** Recovers coalesced `WM_MOUSEMOVE` points if a UI stall occurs during fast strokes. Re-evaluate only if polygonal curves still appear now that `EW24-03..05` eliminated cold-tile UI draw stalls. *(Sighting: Candidate 22 & Candidate 23 spiral stress audits, `2026-12-26`/`2026-12-28`.)* |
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

## 4. Closed / Intentionally Left As-Is (Owner Confirmed `2026-12-21`, `2026-12-28`, `2026-12-29`)

| ID | Owner Decision | Rationale |
|---|---|---|
| **TBF-06** | **Keep as-is** | Leave stock `Oil Bristle` brush preset unchanged. |
| **TBF-05-SKIP** | **Keep as-is** | Keep 0-lag Windows hardware `+` crosshair above `128 px` rather than adding software crosshair lag. |
| **TRL-04-SKIP** (`SKIP24-04`) | **Keep as-is** | Keep instant progressive per-tile Undo (no multi-tile swap delay — delays make it hard to track rapid small Undos). |
| **UDB-06** | **Ignore / Closed** | No Shared Canvas → Advanced Editor bridge needed. |
| **SKIP24-05..07** | **Skipped for now (`2026-12-28`)** | Owner skipped optional small UX tweaks (`Layers (8)` 7-row compacting, `Brush Presets` 4-column caption wrapping, and quiet off-scale bulk-undo status pill) to ship Run 1 (`v0.25.5`) and move into Run 2. |
| **GPU-03** | **Keep as-is (`2026-12-29`, Option A)** | Keep single-LOD bilinear sampling (`mip_level_count: 1`) + `2×2` box mip across the `2.1435×` (`LOD 93 ↔ 92`) boundary for speed and low VRAM; not worth added shader/VRAM complexity. |
| **GPU-04** | **Keep as-is (`2026-12-29`, Option A)** | Keep eager lazy atlas growth (`4 → 16` pages, `264 MiB` cap, flat leak-free `827 MB` process VRAM plateau) with no `reset_scope` shrink so switches and zooms avoid re-grow copy stalls. |

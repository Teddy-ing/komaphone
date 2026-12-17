# Komaphone

Private drawing games and deep-zoom shared canvases with friends, useful Photoshop-style tools, and work that survives closing the app.

Komaphone is a Windows-first, mouse-first native desktop app written in Rust (`egui`/`eframe` and `wgpu` — no Electron, Tauri, or JavaScript UI). It is built on [PhotoCraft](https://github.com/storytold/photocraft) by the ArtCraft team and PhotoCraft contributors. This is an independent project, not an official ArtCraft product.

## Current status

- **Desktop client:** `v0.23.1` (Windows x64, Candidate 16 — published 2026-12-17) on [GitHub Releases](https://github.com/Teddy-ing/komaphone/releases).
- **Private hosted service:** `v0.22.1` running on GCP Compute Engine behind Caddy HTTPS at `https://komaphone.tedsoftware.org` (`SQLite` schema `8`, world wire `7`, party wire `3`, WebSocket `/v1/ws` sync with automatic HTTP polling fallback, and daily verified GCS backups). Client releases `v0.22.2`–`v0.23.1` are client-only and compatible with `v0.22.1`. The service is **private and invite-only** — there is no public signup, discovery feed, or matchmaking.
- **Updates:** Komaphone automatically checks `Teddy-ing/komaphone` GitHub Releases on startup (deferred while actively drawing or in a party lobby/reveal) and via **Check for updates** in the Home footer. It ignores draft and prerelease builds, never offers upstream PhotoCraft releases, and opens the verified release page so you can download a fresh ZIP (no in-place self-replacement of launcher-verified binaries).
- **Milestones & qualifications:** Baseline 1.4 milestones `K0`–`K6` are complete, `K6.5` hosted access is complete with recorded qualifications (verified on independent home broadband plus cellular hotspot connections), and all previously open `K7` product and operational gates were resolved on 2026-11-23 with explicit qualifications: other-household friend play on Candidate 6 is owner-reported (no agent-captured onboarding log packet), the remaining `K4-LAUNCH-01` affected-laptop relative-export/reopen subcheck and Candidate 7 laptop hardware retest are owner-waived, and post-Nov-13 billing invoices/credits/taxes plus natural January 2027 Let's Encrypt certificate renewal remain unverified until observed. All five UI/UX overhaul waves (`v0.23.0`–`v0.23.1`) are complete and shipped. See the [status ledger](docs/komaphone/status.md) for verified receipts and milestone history.

## What's included

- **Home Hub & adaptive drawing modes:** A toolbar-free Home Hub links to **Party Game**, **Shared Canvases**, **Solo Drawing**, **Gallery**, recent artwork, and a Quick-Join bar for invite codes or `komaphone://` links, with **Local Infinite Canvases**, **Import File**, **Check for updates**, and **Advanced Editor** in the footer. Switch between **Simple** (default) and **Studio** drawing modes, use the right-click radial **Quick Wheel** (hue ring, SV triangle, 8 favorite brush slots, recent colors, and size/opacity), and pick from 14 built-in themes with `1×–2×` HiDPI support.
- **Solo Drawing (offline-ready):** Mouse-first workspace with brushes, presets, Krita-inspired Color Smudge blenders, PhotoCraft's full **Layers** panel (drag reordering, blend modes, groups, masks, layer effects, and properties), permanent local `SQLite` drafts, automatic durable saves, crash recovery, and replay recording. Works without signing in or an internet connection.
- **Party Games (2–3 players):** Private invite-only rooms with a full-window lobby, auto-opening rounds, a compact party banner, optional host-set timers and pause, reconnect, host takeover, a waiting overlay, and a full-window reveal stage.
  - **Animation:** Parallel chains (default `2N` frames; 1–4 rotations), previous-frame side-by-side reference and adjustable onion skin, explicit copy-previous-frame, optional metadata-only handoff notes, full-chain playback, and per-frame drawing timelapse.
  - **Exquisite Corpse:** Three rounds (head, torso, legs) on `1024 px`-wide bands with only the preceding segment's bottom `24 px` shown as a locked joining strip, independently resizable per-player segment height (`128–2048 px`, assembled total `<= 6144 px`), sequential part-by-part reveal, and per-part replay.
- **Gallery, replay, exports & remix:** Responsive `160×160` thumbnail grid organized into **Saved**, **Completed**, **Temp**, and **Trash** (with restore and two-step permanent delete). Separate finished-animation playback and drawing timelapse replay. Non-destructive local **Remix** (preserving source credits without changing originals) and an inline **Place in Shared Canvas** picker. Managed basename-only exports write to your profile's `exports` folder with collision-safe numbering and **Show in folder** (animated GIF, PNG frame sequences, PNG, and portable editable archives/backups).
- **Shared Canvases & Local Infinite Canvases:**
  - Multiple named canvases with continuous deep zoom (106-bit coordinates, progressive tiling, automatic region creation) and independent, variable-size member lists (owner-only by default; no 4-person cap; separate from party rooms). Offline **Local Infinite Canvases** are also available without signing in.
  - Simultaneous and asynchronous collaboration with named ghost cursors, live stroke previews, WebSocket sync with HTTP polling fallback, and deterministic offline merge/recovery.
  - **8 shared layers** (`Layer 1`–`Layer 8`) using chronological **Truly Shared Paper** compositing per layer (erasing removes earlier ink from any author non-destructively), live-synced layer names, opacity, locking (enforced for all members), and stacking order, strictly local layer-hide toggles, and strictly author-local **Undo mine / Redo mine**.
  - Spatial workspace with **Brush**, **Pencil**, **Eraser**, **Blender** (Studio mode), **Fill** (viewport-bounded paint bucket), **Line** (solid/dashed/dotted, caps, arrowheads, `Shift` 45° snap, `Space` reposition), **Eyedropper**, and **Pan**, plus screen- or canvas-locked width, `Alt+Right-drag` brush resize, and a hideable right dock (**Layers**, **Colors**, **World**).
  - Bookmarks, **Guided Zoom Tours** (saved multi-stop routes with playback and frozen-revision GIF/PNG export), **Since you were away** catch-up highlights and playback (explicit per-viewer review progress), placed/remixed media, and standalone portable archive export/restore.
- **Advanced Editor:** Retains the full 68-tool upstream PhotoCraft editor workspace without removing underlying engine support.

**Deferred / out of scope:** classic prompt/draw/guess, public sharing or social feeds, competitive scoring, voice chat, mobile, production browser multiplayer, party games beyond 2–3 players, and AI image generation.

## Getting started (Windows)

**Requirements:** Windows 10/11 x64, a working graphics driver, and the [Microsoft Visual C++ v14 x64 Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/). No Rust toolchain is needed. Release ZIPs are currently unsigned.

1. Download `komaphone-v<version>-windows-x64.zip` (and optional `SHA256SUMS.txt` / `TRANSFER-SHA256SUMS`) from [GitHub Releases](https://github.com/Teddy-ing/komaphone/releases).
2. Extract the entire ZIP to a local folder, keeping its files together, and double-click **`Start-Komaphone.exe`**. If no window appears, close any running Komaphone process and try **`Start-Komaphone-Safe-GPU.exe`** (CPU rendering fallback).
3. **Solo Drawing** and **Local Infinite Canvases** work offline right away. For **Party Game** or **Shared Canvases**, click **Sign in with Google** (opens your system browser; no VPN, router setup, or manual certificate import is needed). On your first connection to the private service, enter the host's **First-time service invitation**. Separate room and canvas invitations control access.

The launcher verifies candidate file hashes, installs program files into a separate versioned folder, and registers per-user `komaphone://join/` links (`HKCU`) with single-instance forwarding (in-app invite fields also accept `komaphone://room/` links).

### Saved data and updating

Drawings, your profile, settings, managed exports, and `launcher-log.txt` are stored under:

```text
%LOCALAPPDATA%\Komaphone\k65-hosted
```

The `k65-hosted` folder name is intentionally preserved so updates keep your existing data. To update, close Komaphone, extract the new release ZIP into its own folder, and run its `Start-Komaphone.exe`. Do not overwrite individual files inside an older package or clone a live profile to another PC. Local saves protect against crashes, not disk loss — export portable archives/backups before relying on major upgrades.

## Development

The workspace targets Rust stable `1.95+` (edition `2024`), using `egui`/`eframe` and `wgpu`. Library layers `L0`–`L6` also check cleanly against `wasm32-unknown-unknown`. Machine names intentionally remain `photocraft-*` (desktop binary `photocraft`, sync service `photocraft-sync`).

### Build and run locally (Windows)

Install Rust stable `1.95+` and Microsoft C++ Build Tools (Desktop development with C++), then run the desktop app:

```sh
cargo run --release -p photocraft
```

To run the private sync service locally (plain HTTP is loopback-only; keep real data outside OneDrive and this checkout):

```powershell
cargo run -p photocraft-sync -- --bind 127.0.0.1:43127 --data-dir "$env:TEMP\komaphone-service"
```

### Komaphone components

| Path | Role |
|---|---|
| `crates/scene` (L1) | Deep-zoom scene model, world wire protocol, `KZ1\0` event codec, 106-bit coordinates |
| `crates/party` (L2) | Room/game state machines, Animation & Exquisite Corpse contracts, party wire protocol |
| `crates/sqlite` (L3) | Canonical SQLite durability, hardening, quota, and schema helpers |
| `crates/local-store` (L4) | Durable local drafts, replay logs, Gallery, and archive storage |
| `crates/room-client` (L4) | Async sync client, HTTP/WebSocket transport, outboxes, and auth fencing |
| `apps/komaphone-service` | Private sync service (`photocraft-sync`): room authority and durable world sync |
| `scripts/komaphone/k65-launcher` | Hash-verifying Windows launcher (`Start-Komaphone.exe` / `Start-Komaphone-Safe-GPU.exe`) |
| `scripts/komaphone/k65-deploy` | Authoritative GCP Compute Engine, Caddy HTTPS, and GCS backup deployment scripts |
| `.github/workflows/komaphone-release.yml` | Windows x64 draft GitHub Release workflow (separate from upstream `release.yml`) |

### Verification checks

Before finishing changes (see [AGENTS.md](AGENTS.md) and [engineering rules](docs/komaphone/engineering-rules.md)):

```sh
cargo xtask komaphone-guard
cargo xtask layers
cargo xtask wasm
cargo xtask parity
cargo xtask scorecard --check
cargo test -p photocraft-engine --test panic_hunt -- --ignored
```

Windows release ZIPs are built via `scripts/komaphone/package-k65-candidate.ps1`. Hosted deployment follows Baseline 1.4's recurring budget target of USD $20/month or less, with approximately $30/month acceptable (current forecast: $19.33/month light use and $24.73/month at 50 GiB egress, before tax and credits, including a provisional $1/month domain share). See the operational checklists in [engineering rules](docs/komaphone/engineering-rules.md) before modifying wire/schema versions, launcher scripts, or live GCP deployments.

## Documentation

- [Implementation status](docs/komaphone/status.md) — current release receipts, milestone ledger, and open qualifications (authoritative when earlier milestone notes are older)
- [Product specification](docs/komaphone/product-spec.md) — Baseline 1.4 and approved amendments
- [Engineering rules](docs/komaphone/engineering-rules.md) — `HIC-01`–`HIC-14` guardrails and operational checklists
- [Delivery plan](docs/komaphone/delivery-plan.md) — `K0`–`K7` milestones and acceptance gates
- [Komaphone architecture](docs/komaphone/architecture.md) — domain boundaries and sync/durability design
- [Hosting plan](docs/komaphone/hosting-plan.md), [GCP hosted setup](docs/komaphone/k65-hosted-setup.md), and [K7 operations](docs/komaphone/k7-operations.md) — cloud inventory, cost model, and backup/restore
- [Adjustments backlog](docs/komaphone/adjustments-backlog.md) — quality-of-life request queue
- [Deployment scripts README](scripts/komaphone/k65-deploy/README.md) and [local service guide](apps/komaphone-service/README.md) (early K2/K4 notes; check `status.md` for current schema/wire versions)
- [Upstream development guide](docs/development.md) and [upstream architecture](docs/architecture.md) — PhotoCraft workspace internals

<details>
<summary>Retained Advanced editor tools</summary>

The **Advanced Editor** workspace retains the upstream editor's full tool inventory. Komaphone's **Simple** and **Studio** workspaces present focused drawing subsets.

<h4>🧰 68 tools</h4>
Move · Artboard · Rectangular and Elliptical Marquee · Single Row Marquee · Single Column Marquee · Lasso · Polygonal Lasso · Magnetic Lasso · Object Selection · Quick Selection · Magic Wand · Crop · Perspective Crop · Slice · Slice Select · Frame · Eyedropper · Color Sampler · Ruler · Note · Count · Remove · Spot Healing Brush · Healing Brush · Patch · Content-Aware Move · Red Eye · Brush · Pencil · Mixer Brush · Color Replacement · Clone Stamp · Pattern Stamp · History Brush · Art History Brush · Eraser · Background Eraser · Magic Eraser · Gradient · Paint Bucket · Blur · Sharpen · Smudge · Dodge · Burn · Sponge · Pen · Freeform Pen · Curvature Pen · Add Anchor Point · Delete Anchor Point · Convert Point · Horizontal and Vertical Type · Horizontal and Vertical Type Mask · Path Selection · Direct Selection · Rectangle · Ellipse · Triangle · Polygon · Line · Custom Shape · Hand · Rotate View · Zoom

</details>

## Repository setup

- `origin`: https://github.com/Teddy-ing/komaphone.git
- `upstream`: https://github.com/storytold/photocraft.git
- Imported upstream commit: `d7d138b1e50b6e2363d613d711e1a45830d330b8`

## Attribution and license

Based on PhotoCraft by the ArtCraft team and PhotoCraft contributors. The imported source is dual-licensed under MIT OR Apache-2.0; retain [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE), [NOTICE](NOTICE), and [asset attribution](ATTRIBUTION.md).

ArtCraft brand images have been removed from this project's working tree; they are not covered by the source-code license. Historical upstream commits retain their original contents. See the retained [brand license](docs/brand/LICENSE-brand.txt).

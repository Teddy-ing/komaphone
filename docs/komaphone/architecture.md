# Komaphone technical plan

Status: K0–K5 implementation/acceptance is recorded in [status](status.md). The accepted [K5 local canvas prototype](k5-local-canvases.md) implements scene coordinates, retained strokes and local durability; its ledger records exact checks and limitations. Shared canvas components remain K6 work. Baseline 1.4, 2026-11-08. Read the [product baseline](product-spec.md) first; it owns behavior and scope. This document chooses mechanisms for Windows desktop, a small private service, Animation and Exquisite Corpse first, and multiple independently shared canvases with variable-size member lists, continuous deep zoom, tours, catch-up, and remix. The [hosting plan](hosting-plan.md) defines the selected GCP Compute Engine deployment and Google sign-in: foundations in K6, actual hosted friend access in K6.5, hardening in K7.

## 1. Preserve the editor; add product boundaries

Keep the Rust engine, finite layered documents, native egui/wgpu shell, and existing format compatibility. Add a focused workspace instead of removing advanced subsystems. Game assignments and shared-world ownership constrain command dispatch, including automation; hiding menu items alone is insufficient.

Existing code provides useful components, not the new product:

| Evidence | Reuse and limitation |
|---|---|
| [Document timeline](../../crates/doc/src/video.rs), [timeline commands](../../crates/engine/src/cmd/timeline_cmds.rs) | Frame/playhead and video surfaces can support playback. They do not implement game rotation or handoff privacy. |
| [Video commands](../../crates/engine/src/cmd/video_cmds.rs) | Existing animated GIF rendering is a candidate export path; verify timing, palette behavior, resource limits, and source preservation. |
| [Recovery store](../../crates/format/src/autosave.rs) | Reuse incremental document writing and completion reporting. Its temporary recovery lifecycle does not replace permanent game/gallery storage. |
| [Undo history](../../crates/ops/src/lib.rs) | Whole-document snapshots work for an isolated drawing. They must not rewind a shared world containing other authors' edits. |
| [Actions recording](../../crates/engine/src/actions_record.rs) | Existing command capture helps integration, but rewrites target IDs and coalesces edits. It is not the canonical collaboration/replay log. |
| [Geometry](../../crates/geom/src/lib.rs) | Current rectangles and tile coordinates use finite `i32` values. Sparse raster tiles do not create recursively finer drawing detail. |
| [UI services](../../crates/ui-egui/src/services.rs), [layer rules](../../xtask/src/layers.rs) | Keep platform effects injected and lower layers independent of UI libraries. Register any new crates before using them. |

## 2. Components and dependency direction

Use separate domain boundaries for finite drawings, games, and shared scenes. A drawing remains a normal editor document. A game references drawings, assignments, accepted submissions, notes, and reveal state. Each world is one named gallery canvas with its own owner/membership and hierarchy of drawing regions and author-owned layers; it is not one enormous editor document. Keep party limits (2-3 players) distinct from dynamic canvas membership. Do not reuse party MAX_PLAYERS, hardcode four canvas members, or encode the illustrative groups as special cases. Any profile can own canvases; no global primary user must be a member of every canvas.

| Component | Planned responsibility and placement |
|---|---|
| Party domain | Pure serializable room/game rules, rotation, assignment permissions, and transitions; L2 or lower, without engine/UI dependencies. |
| Scene/sync model | Region topology, identities, ownership, event validation, dependencies, and merge decisions; L2 or lower. |
| Storage adapters | Durable metadata, assets, checkpoints, migrations, and archives; L4, reusing L3 native format where appropriate. |
| Engine integration | Command modules under the existing `crates/engine/src/cmd/` convention; L5 resolves editor operations and enforces editing context. |
| Product shell | Lobby, constrained drawing workspace, reveal, gallery, world navigation, and serialized view state; L6. |
| Desktop application | L7 wires filesystem, credentials, transport, and background jobs through service interfaces. |
| Private service | Separate Rust application, using domain/storage components; room authority, access checks, durable sync, and presence relay. |

These are dependency responsibilities, not permission to create every crate immediately. Choose module boundaries during the first implementation spike and document actual paths. No lower layer may depend upward; a storage adapter does not invoke the engine to replay arbitrary commands.

The core remains WASM-checkable. Native filesystem/network implementations are target-gated or injected; browser multiplayer and browser recovery remain deferred. No JavaScript UI, Tauri, Electron, or webview shell is introduced.

## 3. Persistent records and identities

Use schema versions from the first written record. Minimum logical entities:

- `Profile` and `Device`: stable opaque IDs, display labels, pairing credentials, and persistent sequence allocation. Display names confer no permissions. Devices remain distinct writing actors even when linked to the same account.
- `AccountIdentity` and service session: verified Google issuer/subject mapped to a stable profile, with explicit legacy-profile linking proof and revocable session/device bindings. Email is not an identity key. Native browser login, account switching, credential storage and token validation follow the [hosting contract](hosting-plan.md#google-identity-linking-and-authorization). Version this boundary in K6 before sharing; do not infer ownership from client-supplied IDs or rewrite historical authorship.
- `Room` and `Game`: membership, frozen roster/order, mode/options, moderator, current phase, authoritative revision, deadlines/pause state, and transition history.
- `Assignment`: game, chain, round, player, editable drawing ID, permitted reference IDs, and submission state.
- `Submission`: assignment ID, immutable accepted revision, document/checkpoint/asset hashes, optional note reference, author, and acceptance revision.
- `Drawing`: editable document, durable revision, asset references, replay baseline and events; provenance identifies an import without inventing its history.
- `World`: stable canvas ID, display name, owner profile ID, membership revision, storage/schema version, and root scene references. Names may change or repeat without changing identity.
- `WorldMembership` and `WorldInvitation`: world/profile IDs, owner/editor role, authority epoch, and owner-controlled scoped invitation expiry/revocation/acceptance state. Profile membership is distinct from device-level layer writing identity.
- `Region` and `Layer`: owning world ID, stable IDs, parent/scale/local placement, writer ownership, ordering, content revisions, and referenced summaries/checkpoints.
- `GalleryEntry`: references originals and metadata; thumbnails and export files are regenerable derivatives.
- `RemixProvenance`: source artifact/revision, original authors, copy identity, and initial replay baseline. Keep credits even if the source is later unavailable.
- `Tour`: world ID, owned route revision, ordered stable camera targets, travel/hold durations, and export settings. An export job pins its route and world revisions plus required assets.
- `ReviewProgress`: viewer/world identity, last explicitly reviewed accepted revision, and resumable fixed review interval/playhead. Background sync acknowledgments are separate.

Represent membership as keyed records/collections, not a fixed-length array or Friend 1/2/3 fields. List/search members and stream sync in bounded pages/batches; distinguish enrolled members from active connections and presence. Operational admission limits may be configurable and based on measured resource capacity, but are not product group-size rules. Tests include generated member subsets, non-primary owners, and groups exceeding four; their sizes must not become schema ceilings.

K5-to-K6 migration boundary: the experimental local store uses one generated local owner identity and requires canvas/stroke owners to match it. Engine/UI author new strokes as that canvas owner, and local undo selects the latest canvas stroke. Those are valid single-user prototype assumptions, not multiplayer permissions. Before K6, separate the authenticated writer from canvas owner, allow membership-authorized non-owner canvases/actors, preserve actual author identity, make undo author-local, and separate viewer camera/history state. Version migrations must preserve local IDs/artwork and replace local owner checks with authorization rather than simply removing validation. K5 remains local after acceptance; sharing begins at K6.

A durable event envelope contains `schema_version`, `event_id`, `actor_id`, `device_id`, `device_sequence`, `aggregate_id`, `base_revision`, dependency IDs, operation kind, resolved payload/asset hashes, and monotonic relative replay time. Service acceptance adds an aggregate revision. Wall-clock dates use `chrono` for presentation/audit, never conflict ordering.

Persist sequence allocation with the local event. A restored/cloned installation receives a new device identity before writing. An existing event ID with identical content is a retry; the same ID or device sequence with different content is rejected and retained for diagnosis/recovery.

Asset objects are immutable and content-addressed. Validate hash and length before making them reachable. A transaction may reference only complete objects. Metadata commits and event acceptance are atomic; interrupted uploads remain unreferenced staging data until retried or safely cleaned up.

Every canvas operation carries its world ID through dispatch, storage, asset reachability, sync cursors, caches, presence, tours, and exports. Reject cross-world target/parent references. Review watermarks are keyed by viewer plus world; deduplication cannot confuse another world's operation with a retry. Content-addressed deduplication is an internal storage optimization, never permission to fetch an asset belonging only to another canvas.

## 4. Local durability and recovery

The user can draw without the service. Each completed edit enters a local durable transaction containing the event and the information needed to restore its result. Larger documents use checkpoints and immutable asset references rather than repeatedly copying all pixels.

The UI separately tracks unsaved input, confirmed local revision, pending synchronization, and last service-acknowledged revision. Enqueue success is not storage success. Submission acceptance is a further distinct state.

The storage spike must demonstrate transactional recovery, checksummed/bounded records, stable flush semantics, and atomic replacement on Windows. Choose the database/file library after that proof; do not build an untested custom database merely to avoid a dependency.

On launch, recover the last complete committed state and preserve an incomplete/corrupt tail for diagnosis. Never replace the last readable checkpoint with a failed update. Disk-full and quota failures keep the editor/draft recoverable and show an actionable save failure.

Game drafts have permanent IDs and are not deleted when upstream temporary autosave entries are discarded. Normal close flushes pending durable work where possible. Process-kill tests define the guarantee: every locally acknowledged edit survives; an unfinished or unacknowledged portion may not.

Checkpoints accelerate recovery but do not silently erase required drawing replay. Compaction preserves the canonical result and the retained replay stream. Unsynced events/assets are never pruned. Recoverable trash precedes permanent deletion; garbage collection follows references and retention rules.

## 5. Service authority, ordering, and interruptions

Choose service-mediated connections for the initial product. The service is the durable room authority and store-and-forward destination for worlds. It permits asynchronous handoff without either friend's desktop staying online. GCP Compute Engine hosts the initial private service on one small Linux VM with persistent disk, supervised restart, trusted HTTPS and off-VM backups. Direct P2P and automatic host migration remain deferred; VPN/NAT-traversal setup is not part of the hosted friend flow. Target total recurring USD $20/month or less, with approximately $30 acceptable; measure and document resource needs under the [hosting plan](hosting-plan.md#cost-envelope).

Each room/world has a serialized acceptance stream. Requests carry an idempotency key, expected revision when needed, actor identity, and explicit target. Validate membership, phase, ownership, bounds, dependencies, and assets before committing. Broadcast only after durable acceptance.

Retries return the original accepted result. Duplicate or reordered delivery cannot advance a round twice. A client detects missing revisions and requests a bounded delta or checkpoint; it never fills gaps with guesses. Incompatible protocol/schema versions receive a clear upgrade error.

The moderator is a role, not the server. On moderator disconnect, pause the game. Another connected participant may claim the role through a compare-and-set transition on the current room revision; competing claims produce one winner. The service restores the same committed room after restart.

Roster/order freeze at game start. Late arrivals wait. A disconnected player retains their assignment and draft; progression pauses by default. Explicit moderator skip/end produces a labeled incomplete result. Reconnect reuses stable identity and assignment, not a new player slot.

For timers, the service owns the deadline and pause state. A deadline freeze message identifies the phase epoch; each connected client freezes and reports its last locally durable revision and asset manifest, then submits them during a bounded transfer grace. The service cannot know an unsynced local revision in advance or retrospectively prove when offline input was drawn; timing is cooperative private-play behavior. Missing payloads become explicit missing submissions. Delayed messages from an old phase cannot alter a new assignment. Persist timer state and start paused after an uncertain restart rather than silently expiring work during downtime.

During service outage, existing local drawings and world edits continue; room advancement and authoritative submission acceptance wait. Local drafts survive rejected submissions. A service acknowledgment means persisted service state, not proof of a separately tested backup.

Canvas membership is independent of room membership and global pairing. Create canvases owner-only; owner invites selected editors, changes the name/member list, and manages recoverable whole-canvas deletion. Editors may leave; accepted art and credits remain. Being the owner does not bypass author-local layer editing rules. Apply current canvas membership checks to discovery/listing, titles/thumbnails, historical checkpoints/events, assets, edits, cursors, tours, and exports. Listing one canvas must not disclose another one's existence or members.

Serialize membership changes against content acceptance. Per-canvas invitations expire and can be revoked; removing an editor closes that canvas's live subscriptions and denies subsequent service reads/writes. Offline operations include the authority epoch under which they were authored. If that authority was revoked, preserve them as a local recovery variant; rejoining does not silently resubmit a rejected queue. Already downloaded copies cannot be remotely erased. Duplicate/archive import creates new IDs with the importing owner as the sole member and does not copy live credentials/invitations. In-place service disaster recovery is a separate administrative restore and must not be confused with importing a new canvas.

## 6. Assignment privacy and submission boundaries

Produce a participant-specific projection on the service. Clients receive only their editable assignment and currently allowed references. Do not download hidden originals and rely on masking them in the shell.

Animation supplies only the immediately previous submitted frame and its next-editor note. Onion skin and side-by-side images are read-only overlays. Copy previous frame creates new editable content with explicit provenance; it cannot mutate the accepted frame.

Exquisite Corpse supplies a derived bottom 24 px strip of the preceding segment, never its full image. The editable document contains only the current 1024 x 512 band. The overlay sits outside that band, so assembly concatenates three bands without duplicated reference rows.

Notes, author labels, cursors, and reference overlays are not document pixels. Ordinary image exports and replay exclude them. Reveal projections unlock the appropriate accepted artwork; notes remain separately requested metadata.

Apply the same scope checks to thumbnails, exports, automation inspection, command dispatch, and asset fetch endpoints. Advanced workspace operations cannot access other assignments. Previously permitted personal drafts/recovery files may already exist on a participant's device; preserve them without surfacing forbidden prior content in the party UI. No protocol can erase a player's prior knowledge. A service administrator can access stored content; this design does not claim end-to-end encryption.

Submission atomically binds the assignment to a locally durable final document revision, replay endpoint, and complete referenced assets. Accept it once. A later retry with a different revision returns an explicit conflict and preserves the local variant; it does not silently replace accepted art.

## 7. Drawing replay is separate from undo and animation

Record new Komaphone drawings from their first edit, before building the replay viewer. Capture canonical events before Actions portability/coalescing transforms lose exact targets. Events resolve brush parameters, random seeds, colors, selection/target context, assets, and operation version.

Strokes include ordered samples and relative timing for progressive playback. Erasing, fills, layer edits, transforms, and undo/redo are actual visible events. Imported images appear as a single insertion step; imported legacy documents begin at a saved baseline.

An operation without a stable replay implementation records a persisted result/checkpoint transition. It must still visibly appear in the correct sequence. Do not replay filesystem commands, arbitrary external effects, or depend on an asset's current local path.

Canonical checkpoints/patches retain exact accepted results when algorithm versions change. Playback may interpolate stroke progress, but its final result must match the recorded accepted pixels. Validate this for brush randomness, erasing, fills, transforms, imports, layer visibility, and undo/redo.

Undo history may be trimmed for interactive memory limits without deleting the independent retained replay. Reveal replays drawing creation; animation playback shows completed frames. Export keeps these two timelines distinct and excludes notes/presence.

Remix copies a permitted source revision into fresh project/object/layer IDs and editable ownership. Immutable blobs may be shared with reference tracking, but mutable state never is. Preserve animation frames/timing and attribution; explicit still-frame extraction is a separate choice. The imported result starts a new replay baseline with a provenance link, not a forged history. Validate source visibility and destination edit permission before copying, show the named destination/audience, preserve referenced assets when either original or copy is removed, and make retries of a world insertion idempotent. Destination members receive the explicitly copied content, not access to the source canvas or its private title/history/member list through provenance. World regions must render and retain animated remixes as well as still artwork.

## 8. Shared world and author-local editing

The initial world model uses bounded local drawing regions in a hierarchy. Region placement records a parent ID, a scale level/relationship, and local coordinates; a viewport transforms only a bounded neighborhood. Scene traversal is acyclic and depth-bounded. Do not repeatedly multiply unbounded floating-point transforms across the entire hierarchy.

Evaluate editable raster regions, retained stroke primitives, or a hybrid with progressively cached summaries during K5. This is an internal rendering decision, not a new vector-authoring UI. Match the specified continuous drawing experience: when the user pans/zooms and paints, automatically create/select appropriate local detail; magnifying existing pixels alone is not completion. Neighboring regions provide lateral expansion. Navigation and strokes cross internal boundaries without modal documents, visible boxes, clipping, or mandatory region-management steps. Select default stroke width from the current view scale and freeze that choice per stroke; offer canvas-thickness lock without changing the party brush semantics. Verify the rendering of both existing marks and newly drawn fine detail.

The K5 implementation chooses retained opaque strokes with bounded decimated previews. `photocraft-scene` is L1; the native canvas adapter lives in `photocraft-local-store`, with an asynchronous engine worker and `komaphone.canvas.*` commands. The separate experimental `canvases.sqlite3` has canvas/owner identities, a hierarchy of 100× levels through depth 12, exact fixed-point camera positions, per-canvas history/bookmarks and viewport-indexed payload reads. This is not the final shared-world format: K6 must version/migrate a canonical operation/replay stream and add author layers, membership, image/animation assets and synchronization. Read the [K5 implementation record](k5-local-canvases.md) for measured evidence, precision/rendering tradeoffs and explicit limits before changing this boundary.

Under **Truly Shared Paper** (2026-12-10) and the **Shared Canvas Creative Suite (`v0.22`, 2026-12-14)** (Party Games `Animation` / `Exquisite Corpse` remain unchanged), every shared canvas maintains **8 fixed layers** (`LAYER_COUNT = 8`, `LayerId = u8` in `0..8`, default `Layer 1`–`Layer 8`, with legacy objects defaulting to Layer `0`). Within each layer, all visible strokes, placed media, raster patches, summaries, and live previews from all members composite onto a shared transparent ink buffer in global chronological order using `ChronologicalKey` (`(created_rev, kind_rank, device, object_id)` with `0 = Summary`, `1 = Media`, `2 = Stroke`, `3 = Patch`, `4 = LivePreview`), and the 8 layers then composite bottom-to-top in shared `layer_order` with per-layer shared `opacity` onto opaque white paper `[1.0; 4]`. Each device actor still writes its own sequential operation stream and owns authorship of its strokes/media/patches (`device_id` + `author_id` remain preserved for permissions, attribution, and author-local undo), while `SummaryNode` aggregates a shared-paper `8×8` chronological summary (`children_summary: Option<SummaryEpoch>` and `total_pixel` with `[min_created_rev, max_created_rev]` intervals) that splits whenever any direct object from any device straddles its revision range. For smooth `< 16.6 ms` interactive drawing and blending on any lower layer beneath upper layers, the tile engine maintains a Below/Above `DynamicSplitCache` so only the active layer recomposites per pointer frame while static layers below and above reuse cached premultiplied surfaces.

**Schema `SHARED_SCHEMA_CREATIVE = 3`, `RasterPatch`, Wire v7, and SQLite Schema 8.** Shared canvas snapshots and operation logs bump from `SHARED_SCHEMA_BRUSH = 2` to `SHARED_SCHEMA_CREATIVE = 3` (with `#[serde(default)]` backward-compatible deserialization of v1/v2 data). Non-destructive raster creative operations commit as `Edit::AddPatch(RasterPatch)` and toggle author-locally via `Edit::SetPatchVisible { patch, visible }`:
- `PatchKind::Blend { asset, mask_asset }`: bounded premultiplied `RGBA8` color patch (`<= 4 MiB`, `1..=2048` px side) paired with an `8-bit` `Gray8` feathered mask (`<= 2 MiB`, matching pixel dimensions), composited via premultiplied replace-lerp (`dst * (1 - mask) + src * mask`) so blending into transparent pixels never creates dark alpha fringes and leaves lower layers untouched. Produced by the clean-room Krita-style **Color Smudge** engine in `photocraft-paint` (`crates/paint/src/smudge.rs`, operating in premultiplied RGBA `[f32; 4]` with `SmudgeMode::{Dulling, Smearing, Blur}` and exact 4-px apron tile-seam fidelity).
- `PatchKind::Fill { color, mask_asset }`: solid `Srgba` fill color paired with a bounded `Gray8` anti-aliased mask (`<= 2 MiB`, `1..=2048` px side), composited via standard `SrcOver` on the target layer. Produced by the viewport-bounded **Paint Bucket** (`komaphone.world.paintBucket`), which detects open viewport boundaries and returns `"Area isn't closed on screen"` with zero emitted operations.

World HTTP/WS wire protocol advances to `world_protocol::VERSION = 7` (rejecting wire v6 `/v1/canvas` requests with HTTP `426 Upgrade Required`, `code: "version"`, while party `/v1/rpc` v3 remains unaffected) and adds bounded chunked `UploadPatchChunk` staging (`<= 32 KiB` per chunk, SHA-256 + byte-length + PNG header/dimension/color-type validation + per-canvas blob ownership isolation so guessed hashes cannot be referenced across canvases). Service SQLite storage migrates automatically from Schema `7` to Schema `8`, creating a verified `<db>.before-schema8-<UTC>.sqlite3` rollback snapshot before adding `world_layers_state`, `world_object_layers`, `world_patches_idx`, `world_patch_staging`, and `world_canvas_blobs` while leaving all 17 existing shared content tables bit-for-bit intact.

**Personal vs. Shared Layer Semantics.** `ViewerState.hidden_layers` (local eye toggle) and `ViewerState.active_layer` are strictly personal client-side state: hiding a layer never emits a `WorldOp`, never leaks to peers, and never changes canonical PNG exports, thumbnails, or guided zoom tours. Conversely, `Edit::UpdateLayer` (name, opacity, `locked`) and `Edit::ReorderLayers` are shared durable operations validated with compare-and-set `expected_revision` (HTTP `409 conflict` on stale revision) and broadcast live over `/v1/ws` (`CanvasRevision`). Locking a layer blocks `AddStroke`, `CopyStroke` targeting that layer, `PlaceMedia`, `AddPatch`, and `Set*Visible` for **every** member (including the canvas owner) on both client and server (`409 layer_locked`, quarantining cleanly without infinite retry loops) until unlocked.

Local operations by a device actor form a sequential stream. Reconnect uploads pending patch/media blobs chunked and replays operations in author order. The service applies independent streams in a canonical serialized order and supplies aggregate `created_revision` values. Clients rebuild affected tiles/regions from checkpoint plus accepted events when necessary.

Shared topology/order/metadata operations carry revision preconditions. Conflicts preserve a recoverable proposed variant and expose a deterministic accepted result; they are not resolved by last wall-clock timestamp. Offline region creation uses fresh IDs and immutable parent references. Invalid/deleted parents require recovery/reparenting, not silent data loss.

Shared-paper erasing (`erase: true`) attenuates the active layer's shared transparent ink buffer non-destructively across all authors' earlier marks underneath. Personal undo (`Undo mine` / `Redo mine`) targets only the caller's own strokes, media, and raster patches across layers via `SetStrokeVisible` / `SetMediaVisible` / `SetPatchVisible` at their original `created_revision` (while respecting layer locks); toggling an eraser stroke or patch invisible immediately restores all authors' underlying marks when the scene recomposites chronologically. Flattening and destructive deletion of another author's events remain deferred.

Ghost cursors and unfinished stroke previews use a bounded ephemeral channel with expiry. They may be dropped or throttled; they never determine durable state. Confirmed strokes use the durable stream and deduplicate against their matching previews by stable `StrokeId`.

K6's ordered presence protocol uses a service-issued transient stream bound to the authenticated profile, device, canvas and membership epoch. Publication serials prevent a delayed request from replacing a newer sample; separate service observation serials prevent out-of-order HTTP replies from replacing a newer peer snapshot. Opening a different stream invalidates the old token, and service restart requires negotiation again. Visible peers expire after two seconds; only a newer accepted publication renews the thirty-second stream lease. Duplicate publications and reads do not prolong it. Legacy publications cannot replace an active ordered stream on the same device/canvas. The configured presence limit counts the union of visible peers and retained leases, and aggregate replies retain the two-MiB response bound.

After a durable stroke commit, a bounded FIFO set of completed stroke IDs (`MAX_COMPLETED = 128`) prevents delayed packets on that stream from restoring its preview without stalling presence or wiping active peer strokes prematurely. Server `Presence::committed` retains the peer's last preview until overwritten or expired while clients retain received peer previews in a bounded grace buffer (`5s` TTL) until the durable `StrokeId` lands locally. These transient records do not enter SQLite, archives, canonical hashes or replay. The client retains its independent durable outbox and retires every superseded preview request; losing a transient stream never acknowledges or discards an artwork operation.

Catch-up playback derives from accepted world revisions, not wall-clock dates or presence. Keep a per-viewer watermark advanced only by an explicit reviewed/mark-seen action; first visit establishes a labeled baseline. Freeze each review's end revision so later arrivals remain unseen, and persist its playhead across restarts. Include offline uploads when accepted, plus erases, deletions, remixes, and undo. Reconstruct the canonical scene from checkpoint/events in a read-only playback context; author filters affect highlights/navigation, not causal event application. Index affected region IDs/bounds for deep-location jumps, retaining historical placement for deleted content. Replay retention/compaction must preserve this functionality rather than silently skipping old changes.

## 9. Deep-zoom proof before full-world implementation

Gate the world feature on a small native prototype with no production networking dependency:

1. Draw the hut -> pipe -> tiny house -> further scene example across six nested drawing regions, each at roughly 100x greater local detail, then extend it further within declared limits. Six levels are the required test fixture, not a product cap.
2. Pan into new neighboring regions, create finer content there, save, close, and reopen with stable placement and recoverable edits.
3. Demonstrate cursor-centered zoom, parent/home navigation, bookmarks, and a cancellable single-target automatic zoom path.
4. Verify no precision jumps, seams caused by duplicated content, or accidental edits to the wrong scale; test extreme/invalid transforms and cyclic input.
5. Measure viewport frame time, loaded regions/tiles, memory, disk growth, and summary regeneration under a declared representative fixture and reference machine.
6. Prove rendering/loading work follows visible regions and cache budgets, not total world size; reject excessive depth or exhausted storage gracefully.
7. Create/name/rename/switch at least four local canvases, including duplicate names, then restart. Prove independent content, camera/bookmark/history state and crash recovery. Persist stable canvas/owner identity now; K6 adds enforced friend membership and networking.
8. At every nested test scale, draw immediately with ordinary mouse tools and predictable brush width, crossing region boundaries without a required detail-creation command. Inspect existing stroke fidelity; document source-resolution limits for imported bitmaps without claiming full Endless Paper renderer parity.

Record the coordinate/scale scheme, supported depth/range, benchmark fixture, limits, and migration consequences before freezing its storage format. If the prototype fails, revise the mechanism rather than labeling ordinary raster zoom as the requested capability.

World exports include a selected viewport/region PNG, a portable full-world archive, and required guided-tour GIF/PNG-sequence exports. No full-world flat image promise is made for open-ended extent/depth.

K6 extends K5 camera targets into persisted multi-stop tours. Store world/region IDs, bounded local positions/zoom, durations, and route order rather than screen pixel coordinates. A route remains within one canvas; reject foreign-world targets. Use a common camera-path evaluator for preview and offscreen export, with bounded prefetch/caches and per-frame rendering. A tour export pins the scene/route revisions and animation time origin for consistent frames despite concurrent edits; validate all referenced assets and current permission for server retrieval. Missing/deleted targets offer repair or explicit skip, never an unexplained jump. Cancellation or output failure leaves world/tour state intact. Sync authored routes with revision preconditions; keep viewer playheads local. Include tours and their references in archive/restore tests.

## 10. Private service, limits, and delivery proof

The initial transport/provider/library spike selects maintained Rust-compatible components after checking current primary documentation, licensing, Windows behavior, and required native/WASM boundaries. Compare the simplest authenticated service connection and storage setup; do not make P2P/NAT traversal a prerequisite.

Existing private-network pairing uses an unguessable invitation capability with expiry/revocation. Hosted access adds verified Google identity and private service admission; room/canvas invitations still grant only their scoped permissions. Never expose legacy enrollment as an unauthenticated public bypass. Store credentials outside repository files and ordinary logs, with native protected storage. Use authenticated encrypted transport outside localhost. Scope every asset request to membership/assignment authorization; hash knowledge alone is not access permission. Preserve local-only drawing and pending edits during login/service outages.

Set and test bounds on messages, image dimensions, frame counts, notes, event batches, decompression, archive paths, recursive depth, upload duration, and per-device/per-world storage. Rate-limit presence separately. Reject malformed data without panics and preserve already committed state.

Back up service metadata and referenced assets consistently; include schema/version manifests and restore verification. Portable archives carry originals, events/checkpoints, assets, and provenance. Imports validate paths/hashes and create recoverable copies instead of overwriting newer live state.

Acceptance evidence includes two real app instances completing both modes, 2-/3-player rotation, lost/reordered/duplicate messages, process kill after save acknowledgment, service restart, disk-full handling, privacy projections, replay final-image checks, offline merge convergence, and personal undo preserving another author's drawing. Run repository-required checks for affected crates and inspect UI screenshots.

Canvas-specific evidence additionally covers generated W9 membership matrices with arbitrary overlapping/disjoint groups and different owners; concurrent editors beyond four; larger paginated membership lists and measured load/backpressure; isolation of names, assets, presence, history, tours, and review state; revocation while connected/offline; stale invites/epochs; and recovery of rejected drafts without cross-canvas leakage. Example counts/people are fixtures only. Preserve 2-/3-player party tests unchanged.

K6 must prove the identity/linking migration and Linux service/TLS/persistence feasibility before freezing shared-canvas contracts. K6.5 must complete the [hosted acceptance cases](hosting-plan.md#k65-hosted-friend-access), including real Google login and both party modes on independent public internet connections under H4 (including the owner-approved home-broadband/cellular-hotspot arrangement) without VPN/manual certificates, asynchronous canvas handoff, reconnect, and fresh backup restoration. K7 retains fresh friend onboarding from another household, hardens and repeats that path; it is not the first external-network test. Keep K4's accepted LAN evidence and unresolved startup limitation distinct from hosted readiness.

All implementation and local service tests can proceed under the staged plan. GCP and the approximately $20-$30/month preference are selected; actual billing project/access and deployment remain concrete operational inputs. Prepare the resource inventory, current pre-credit cost estimate, secrets requirements and rollback before requesting any genuinely missing access/authorization. No infrastructure is launched by this planning update, and no planned component is claimed implemented.

# Implementation Plan

## Phase 0: Planning Gate

- Confirm product scope for file/folder clipboard entries.
- Review and approve `prd.md` and `design.md`.
- Only then run `task.py start` and begin code.

## Phase 1: Foundations

- [x] Add sync settings defaults and TypeScript mirror.
- [x] Add SQLite migrations for devices, sync state, op log, and cursors.
- [x] Add `sync` Rust module skeleton and repository tests using real migrations.
- [x] Add command/event constants and frontend command wrappers.

Validation:

- [x] `pnpm lint`
- [x] `pnpm tsc`
- [x] `cd src-tauri && cargo fmt`
- [x] `cd src-tauri && cargo clippy -- -D warnings`
- [x] `cd src-tauri && cargo test`

## Phase 2: Device Identity and Trust

- [x] Generate persistent local identity when sync is enabled.
- [x] Store identity under app data with permissions appropriate for macOS/Windows.
- [x] Implement trusted peer store and revoke behavior.
- [x] Add unit tests for device ID stability and trust-state transitions.

Validation:

- [x] `cd src-tauri && cargo test sync::device`

## Phase 3: Discovery

- [x] Add versioned discovery announcement model and peer address parser.
- [x] Add in-memory discovered-device registry with TTL refresh, expiry pruning, and self-ignore.
- [x] Add manual endpoint validation command and frontend wrapper.
- [x] Surface discovered-device list/count through Rust commands and TS mirrors.
- [x] Implement UDP announcement fallback behind sync enabled/discoverable settings.
- [x] Emit discovered-device update events from UDP discovery runtime updates.
- Implement mDNS/DNS-SD discovery where feasible.

Validation:

- [x] Unit tests for announcement parsing/version filtering, address validation, TTL expiry, and self-ignore.
- [x] Unit tests for UDP source-address normalization.
- [x] `pnpm lint`
- [x] `pnpm tsc`
- [x] `cd src-tauri && cargo fmt`
- [x] `cd src-tauri && cargo clippy -- -D warnings`
- [x] `cd src-tauri && cargo test`
- Manual two-device or two-instance LAN check.

## Phase 4: Pairing

- [x] Implement time-limited pairing sessions.
- [x] Implement pairing request/approve/reject commands.
- [x] Implement transcript-derived short verification code.
- [x] Commit trust only after both sides approve matching transcript.
- [x] Add rate limits and expiry cleanup.

Validation:

- [x] Pair success test.
- [x] MITM/transcript mismatch test at protocol level.
- [x] Expiry, duplicate request, and reject tests.

## Phase 5: Authenticated Transport and Protocol Envelope

- [x] Implement direct LAN TCP listener/connector.
- [x] Add authenticated session handshake using trusted device IDs.
- [x] Add version/capability negotiation.
- [x] Implement envelope encode/decode, unknown-message behavior, ack, and close.

Validation:

- [x] Loopback integration test for paired peers.
- [x] Reject unpaired peer test.
- [x] Protocol version negotiation test.

## Phase 6: Sync Engine

- [x] Capture local clipboard item creates into `sync_ops`.
- [x] Apply remote text/rich-text create/tombstone ops without refreshing `clipboard_items.updated_at`.
- [x] Deduplicate remote items by `content_hash` while preserving sync mapping.
- [x] Add cursor tracking and retry/idempotency.

Validation:

- [x] Repository tests for insert/apply/dedupe/tombstone.
- Pending: end-to-end loopback sync for text/html/rtf once transport carries post-handshake `sync.delta` frames.

## Phase 7: Blob Sync

- [x] Add image manifest, offer/request/chunk flow.
- [x] Store received images through `ImageStore`-compatible paths.
- [x] Skip existing blobs by digest.
- [x] Enforce size limits and cancellation.

Validation:

- [x] Image sync integration test at engine/resource layer.
- [x] Interrupted transfer resume/retry primitives via chunk offset requests and cancellation tests.
- Pending: online image sync loopback once transport carries post-handshake `sync.delta` / `blob.*` frames.

## Phase 8: Settings UI

- [x] Add Sync preference section.
- [x] Show enable toggle, device name, nearby devices, pairing prompts, paired devices, revoke actions, status.
- [x] Add zh-CN and en-US strings.
- [ ] Verify main desktop flows manually.

Validation:

- [x] `pnpm lint`
- [x] `pnpm tsc`
- [x] `cd src-tauri && cargo fmt`
- [x] `cd src-tauri && cargo test`
- [x] `cd src-tauri && cargo clippy -- -D warnings`
- [x] `git diff --check`
- [x] Tauri dev startup on isolated HOME with fresh migrations.
- [ ] Play through enable, discover, pair, revoke, and error states.

## Phase 9: Full Quality Gate

- `pnpm lint`
- `pnpm format`
- `cd src-tauri && cargo fmt`
- `cd src-tauri && cargo clippy -- -D warnings`
- `cd src-tauri && cargo test`
- Manual macOS + Windows pairing/sync smoke tests before release.

## Rollback Points

- Settings default disabled means incomplete sync code can ship inert only if commands are hidden and listener is not started.
- Migrations are additive; rollback is disabling sync and ignoring sync tables.
- Pairing/trust data can be revoked without deleting clipboard history.

# Commands and Events

## Command Registration

Every public Tauri command must be registered in `tauri::generate_handler!` in
`src-tauri/src/lib.rs`, re-exported by `src-tauri/src/commands/mod.rs`, mirrored
in `src/constants/commands.ts`, and wrapped once in `src/commands/index.ts`.

The frontend rule is strict: callers import wrappers from `@/commands`. They do
not call `invoke` directly or import `TAURI_COMMAND` outside `src/commands`.

Reference files:
- `src-tauri/src/lib.rs`
- `src-tauri/src/commands/mod.rs`
- `src/constants/commands.ts`
- `src/commands/index.ts`

## Command Boundary Responsibilities

Commands may:

- Validate external strings, paths, IDs, and enum inputs.
- Acquire `State<DatabaseState>`, `State<SettingsStore>`, resource stores, and
  `AppHandle`.
- Coordinate one-off side effects such as hiding a window before paste.
- Convert repository models into frontend-ready response models.
- Emit events after successful persistence.

Commands should not:

- Open new database connections.
- Reimplement repository filtering or persistence rules inline.
- Let native non-`Send` handles cross an `await`.
- Return raw file names when the frontend needs an absolute path. See
  `get_clipboard_image_path`, `get_clipboard_app_icon_path`, and list item
  enrichment.

Good local examples:
- `commands::clipboard::paste_clipboard_item` handles the writeback, hide/resign
  timing, paste simulation, and reuse update.
- `commands::settings::update_settings` applies `SettingsStore::update`, then
  re-registers shortcuts and tray behavior when relevant sections changed.
- `commands::window::open_preference_with_highlight` delegates to the Rust
  pending-slot mechanism instead of asking React to emit into a rebuilding
  window.

## Event Naming and Payloads

Event names use `domain://action`. Keep Rust constants close to emit sites and
mirror them in `src/constants/events.ts`.

Current high-value events:

| Event | Rust Emitters | Frontend Consumers |
| --- | --- | --- |
| `clipboard://updated` | `clipboard/watcher.rs`, `commands/clipboard.rs`, `commands/storage.rs`, `backup/mod.rs` | Clipboard list refresh and deferred reload logic |
| `clipboard-groups://updated` | `commands/clipboard.rs` | Group lists and empty state labels |
| `settings://updated` | `commands/settings.rs`, `commands/storage.rs`, `backup/mod.rs` | `src/stores/settings.ts` mirror |
| `window://visibility` | `window/mod.rs` | Clipboard focus/search and dormant refresh gates |
| `window://lifecycle` and `window://before-destroy` | `window/lifecycle/mod.rs` | Window lifecycle mirror and destroy protection |
| `keyboard://nav` | `keyboard/windows.rs` | `useKeyboardEvent` on Windows clipboard window |
| `backup://received` | `backup/mod.rs` | Preference backup import flow |

When adding an event, define the payload shape in Rust and in TypeScript near
the consumer. Prefer small payloads that let the frontend fetch the latest state
with an existing command when payloads would otherwise grow large.

## Error Surface

`src/commands/index.ts` normalizes rejected values into `AppError`, logs through
`@/utils/log`, shows a localized command error toast, and rethrows. Callers
should catch only when they need local control flow, not to show another generic
error toast.

Rust command errors should be user-readable at the message level. Avoid action
prefixes like "save settings failed"; the frontend toast already supplies the
action label from `src/locales/*/commands.json`.

## Contract Checklist

When adding or renaming a command:

- Register it in `src-tauri/src/lib.rs`.
- Export it from `src-tauri/src/commands/mod.rs`.
- Add `TAURI_COMMAND` in `src/constants/commands.ts`.
- Add one wrapper in `src/commands/index.ts` with a command label key.
- Add `commands:labels.*` entries in both `src/locales/zh-CN/commands.json` and
  `src/locales/en-US/commands.json`.
- Update TypeScript types when Rust returns a new shape.

When adding an event:

- Add a Rust constant near the emitter.
- Add `TAURI_EVENT` in `src/constants/events.ts`.
- Define a typed payload at the consuming module.
- Decide whether hidden or dormant windows should process it immediately or
  defer work until `window://visibility`.

## Scenario: LAN Sync Foundations

### 1. Scope / Trigger

- Trigger: adding or changing LAN sync device discovery, pairing, sync status,
  settings, protocol envelopes, or sync storage. This spans Rust runtime state,
  SQLite migrations, Tauri commands/events, TypeScript wrappers, and the
  Preferences UI.

### 2. Signatures

- Rust commands:
  - `get_sync_status() -> SyncStatus`
  - `list_discovered_devices() -> Vec<DiscoveredDevice>`
  - `probe_sync_endpoint(endpoint: String) -> ManualEndpointProbe`
  - `list_paired_devices() -> Vec<SyncDevice>`
  - `start_pairing_mode() -> PairingSession`
  - `request_device_pairing(device_id: String) -> PairingSession`
  - `approve_device_pairing(decision: PairingDecision) -> PairingSession`
  - `reject_device_pairing(decision: PairingDecision) -> PairingSession`
  - `revoke_paired_device(device_id: String) -> ()`
  - `update_sync_settings(patch: serde_json::Value) -> Settings`
  - `trigger_sync_now() -> SyncStatus`
- Events:
  - `sync://discovered-devices-updated`
  - `sync://pairing-requested`
  - `sync://pairing-updated`
  - `sync://devices-updated`
  - `sync://status-updated`
- Settings shape: `settings.sync.{enabled,deviceName,discoverable,syncText,
  syncImages,syncFiles,syncSensitive}`. Defaults keep sync disabled,
  undiscoverable, text/images enabled, files/sensitive disabled.
- Sync tables: `sync_devices`, `sync_item_state`, `sync_ops`,
  `sync_peer_cursors`; add them through a new migration only.

### 3. Contracts

- Sync is inert by default. Fresh installs must not advertise, listen, pair, or
  transmit until `settings.sync.enabled` is true.
- Rust owns identity generation, discovery, pairing state, trust storage,
  network listeners, sync op creation, and cursor advancement. React renders
  command results and sends user intent through wrappers in `src/commands`.
- Device trust is bound to persistent cryptographic identity, not name, host, IP,
  port, or a frontend-only flag.
- Discovery payloads are metadata only. Clipboard payloads or blobs are sent
  only after trusted authenticated session admission.
- `clipboard_items.updated_at` remains recent-use time. Sync cursors and remote
  receipt state use `sync_ops`, `sync_item_state`, and `sync_peer_cursors`.
- Application sync envelopes are transport-neutral; direct TCP, future relay,
  and future server WebSocket transports must carry the same message semantics.

### 4. Validation & Error Matrix

- Pairing command while sync is disabled -> user-readable command error.
- Empty `device_id` or pairing `session_id` -> command validation error before
  touching storage.
- `settings.sync.syncFiles = true` -> settings validation error until explicit
  file transfer is implemented.
- Unpaired or revoked peer in direct transport handshake -> reject before
  sending sync deltas or blobs.
- Remote create for an unsupported kind or sensitive item when disabled -> skip
  apply and do not advance behavior through `clipboard_items.updated_at`.
- A previously applied migration file changed in a local dev database -> sqlx
  startup failure; use a fresh isolated dev data root for manual validation
  instead of rewriting shipped migrations.

### 5. Good/Base/Bad Cases

- Good: user enables sync, starts time-limited pairing, compares a short code,
  both sides approve, trust is stored in `sync_devices`, and status/device events
  make Preferences refresh from commands.
- Base: sync disabled on a fresh install; Preferences can show disabled status
  and no local identity without starting discovery or transport listeners.
- Bad: React imports `invoke`, listens to raw `"sync://..."` strings, stores
  discovered devices in a global UI database, or sends sync deltas based on
  mutable IP addresses.

### 6. Tests Required

- Settings defaults and validation: sync disabled by default, `syncFiles` is
  rejected, missing fields deserialize to defaults.
- Repository tests with real migrations: trusted-device list/revoke, op sequence
  allocation, cursor monotonicity, remote create/tombstone idempotency.
- Discovery tests: version filtering, address parsing, TTL expiry, self-ignore,
  UDP source-address normalization.
- Pairing tests: expiry, duplicate/rate limit, transcript mismatch, reject, and
  trust commit only after both approvals.
- Transport/protocol tests: trusted loopback accepted, untrusted peer rejected,
  protocol version negotiation, envelope round trips.
- Frontend checks: `pnpm lint`, `pnpm tsc`, and Preferences manual flow for
  enable, discover, pair, revoke, disabled/error states.

### 7. Wrong vs Correct

#### Wrong

```tsx
await invoke("request_device_pairing", { deviceId });
listen("sync://devices-updated", refresh);
```

```rust
// Wrong cursor: this refreshes recent-use ordering and conflates sync receipt.
UPDATE clipboard_items SET updated_at = ? WHERE id = ?;
```

#### Correct

```tsx
const session = await requestDevicePairing(device.deviceId);
useTauriListen<PairingSession>(TAURI_EVENT.SYNC_PAIRING_UPDATED, handleEvent);
```

```rust
// Correct cursor: sync state is independent from clipboard recent-use time.
store::advance_peer_received_cursor(pool, peer_device_id, seq).await?;
```

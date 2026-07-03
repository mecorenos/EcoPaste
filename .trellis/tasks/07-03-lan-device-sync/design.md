# LAN Sync Design

## Design Goals

- Local-first by default: no account or server required for LAN sync.
- Secure pairing: explicit consent, cryptographic device identity, encrypted sessions, revocation.
- Friendly desktop UX: nearby devices, one click to request pairing, compare a short code, approve on both devices.
- Protocol longevity: direct LAN, relay, and server-assisted sync share the same sync envelope.
- Rust ownership: discovery, pairing, networking, storage, encryption, and sync reconciliation live in `src-tauri/src/`.

## Proposed Module Boundaries

```text
src-tauri/src/sync/
  mod.rs
  device.rs       # local identity, trusted peers, device metadata
  discovery.rs    # mDNS/DNS-SD, UDP broadcast, manual endpoint probe
  pairing.rs      # pairing sessions, code verification, trust commit
  transport.rs    # direct TCP now; relay/server connectors later
  protocol.rs     # envelope, message types, version/capability negotiation
  engine.rs       # cursors, op log, pull/push scheduling, conflict rules
  blobs.rs        # image/resource chunk exchange
  store.rs        # SQLite repository helpers for sync tables
  settings.rs     # sync settings validation/helpers if separated from model.rs
```

Commands remain thin under `src-tauri/src/commands/sync.rs`; frontend wrappers mirror commands in `src/constants/commands.ts` and `src/commands/index.ts`.

## Discovery

Discovery advertises only metadata needed to show a candidate device and connect to it:

```json
{
  "service": "ecopaste.sync",
  "protocolVersion": "1.0",
  "deviceId": "base32(blake3(identity_pubkey))",
  "instanceId": "random-per-startup",
  "deviceName": "Amy's MacBook",
  "platform": "macos",
  "appVersion": "1.0.0",
  "addresses": ["tcp://192.168.1.24:0"],
  "features": ["pairing-v1", "sync-v1", "blob-v1"]
}
```

Discovery paths:

- Primary: mDNS/DNS-SD service `_ecopaste-sync._tcp.local.` on macOS and Windows where available.
- Secondary: UDP broadcast / multicast announcement on an EcoPaste port range.
- Fallback: manual code or manual IP/host endpoint probe from the settings UI.

The announced port may be dynamic. The app should persist preferred port only as a hint and retry another port when unavailable. Discovery must ignore self announcements using `deviceId` plus `instanceId`.

## Device Identity

On first enabling sync, EcoPaste generates a persistent local identity:

- `device_id = base32(blake3(identity_public_key))`
- identity key stored in app data with OS file permissions and never synced.
- trusted peer rows store peer `device_id`, display name, public key/certificate fingerprint, trust state, capabilities, and timestamps.

The device ID must not change when display name, IP, hostname, or port changes. If the identity key is lost, the device appears as a new device and must pair again.

## Pairing UX

Recommended LAN MVP flow:

1. User enables sync on both devices.
2. Device A opens Settings > Sync and sees Device B as "nearby".
3. Device A clicks pair.
4. Device B shows a native/in-app pairing prompt with Device A name, platform, and a short verification code.
5. Device A shows the same short verification code.
6. Both users click approve if the codes match.
7. Both devices store each other's public identity and initial sync membership.

The short code should be derived from the pairing transcript, both static identities, both ephemeral keys, and nonces, e.g. `SAS = decimal(HKDF(transcript_hash, "ecopaste pairing sas"))[0..6]`. A man-in-the-middle produces different codes.

Security controls:

- Pairing mode is explicit and time-limited.
- Pairing requests expire quickly, e.g. 2 minutes.
- Requests are rate-limited by source address and candidate device ID.
- Approving commits trust only if both sides complete the authenticated transcript.
- Rejected, expired, and duplicate sessions are logged internally without exposing noisy UI.

Future pairing extensions:

- `ecopaste://pair` invite URI containing device ID, rendezvous endpoint, supported protocol versions, and one-time pairing session ID.
- QR code rendering for future mobile or cross-network flows.
- SPAKE2+/balanced PAKE mode where a human-sized one-time code authenticates the key exchange over an untrusted server rendezvous.

## Authenticated Sessions

After pairing, every sync session uses authenticated encryption:

- Direct LAN: TLS 1.3 with self-signed/pinned peer certificate or Noise-style static-key authentication.
- The application verifies the remote public identity against trusted peers before sending sync messages.
- A session-level handshake exchanges `Hello` messages with protocol version, app version, device name, capabilities, highest supported sync schema, and transport kind.
- Unpaired peers can only access discovery and pairing endpoints while pairing mode is open.

Sessions include replay protection:

- monotonically increasing local op sequence per device.
- per-peer receive cursor.
- message IDs for idempotent acknowledgement.
- nonce/epoch scoped to each authenticated session.

## Transport Abstraction

Application-level sync messages should not care how bytes move.

```rust
trait SyncTransport {
    async fn connect(&self, peer: &PeerAddress) -> Result<Box<dyn SyncStream>>;
}

enum PeerAddress {
    DirectTcp { host: String, port: u16 },
    Relay { relay_url: String, peer_device_id: String },
    ServerWebSocket { url: String, account_or_cluster_id: String },
}
```

LAN MVP implements direct TCP only. Relay/server transports later provide streams that carry the same encrypted session protocol.

## Protocol Envelope

All post-authentication messages use a versioned envelope:

```json
{
  "version": 1,
  "type": "sync.delta",
  "messageId": "uuid-v7-or-ulid",
  "senderDeviceId": "D...",
  "streamId": "optional",
  "createdAt": "2026-07-03T10:00:00Z",
  "payloadEncoding": "json",
  "payload": {}
}
```

Message families:

- `hello`: version and capability negotiation.
- `sync.manifest`: peer's known cursor and wanted content kinds.
- `sync.delta`: clipboard item create/update/tombstone metadata.
- `sync.ack`: applied op cursor and per-message acknowledgement.
- `blob.offer`: available image/resource blob with digest, size, MIME, and chunk size.
- `blob.request`: request missing blob ranges/chunks.
- `blob.chunk`: encrypted chunk payload.
- `device.update`: trusted display name/capability updates.
- `control.close`: graceful close with reason.

Unknown message types must be ignored or rejected according to negotiated capabilities. This keeps future server fan-out or new entity sync additive.

## Data Model

Use new migrations; do not edit `0001_init.sql`.

Suggested tables:

```sql
CREATE TABLE sync_devices (
  device_id TEXT PRIMARY KEY,
  display_name TEXT NOT NULL,
  platform TEXT NOT NULL,
  public_key TEXT NOT NULL,
  trust_state TEXT NOT NULL,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE sync_item_state (
  sync_item_id TEXT PRIMARY KEY,
  local_item_id TEXT UNIQUE REFERENCES clipboard_items(id) ON DELETE SET NULL,
  origin_device_id TEXT NOT NULL,
  origin_seq INTEGER NOT NULL,
  revision TEXT NOT NULL,
  deleted_at TEXT,
  sync_created_at TEXT NOT NULL,
  sync_updated_at TEXT NOT NULL
);

CREATE TABLE sync_ops (
  device_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  op_id TEXT NOT NULL UNIQUE,
  entity_type TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  op_kind TEXT NOT NULL,
  payload TEXT NOT NULL,
  payload_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (device_id, seq)
);

CREATE TABLE sync_peer_cursors (
  peer_device_id TEXT PRIMARY KEY REFERENCES sync_devices(device_id) ON DELETE CASCADE,
  last_sent_seq INTEGER NOT NULL DEFAULT 0,
  last_received_seq INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL
);
```

`clipboard_items.updated_at` remains recent-use time. Sync uses `sync_item_state.sync_updated_at` and `sync_ops.seq`.

## Clipboard Item Sync Semantics

Text / HTML / RTF:

- Sync `kind`, `sub_kind`, `content`, `search_text`, `summary`, `size`, sensitive flag, favorite/pinned/group/note only if product scope enables metadata sync.
- Remote inserts should go through a sync-aware repository path, not OS clipboard watcher ingestion.
- Deduplicate by content hash but preserve sync mapping so a remote op can be acknowledged idempotently.

Images:

- Sync metadata first with image digest, width, height, size.
- Transfer original image resource through blob messages.
- Store through `ImageStore`-compatible hash/shard path so existing preview/writeback code can reuse resources.
- Image create deltas carry an optional blob manifest. If the receiver does not already have a digest-compatible image resource, it requests `blob.chunk` ranges and does not advance the peer receive cursor for that create op until the blob is stored and the create can be applied.
- Blob chunks are bounded by negotiated size limits and can be cancelled; received PNG bytes are accepted only when digest, size, media type, dimensions, and `<digest>.png` file name match the manifest.

Deletes:

- Use tombstone ops for synced records.
- Local deletion removes the local row and records tombstone in sync state/op log.
- Retention cleanup may compact tombstones only after all trusted peers have acknowledged or after a conservative expiry.

Conflicts:

- Clipboard captures are append-heavy, so content conflicts mostly appear on metadata fields.
- For identical `content_hash`, map to one local item and merge metadata conservatively.
- For metadata conflicts, prefer last-writer-wins using hybrid logical clock or `(timestamp, device_id)` tie-breaker; keep content immutable after create.

Sensitive content:

- Existing secret detection and `Sensitive` settings remain authoritative.
- Default: do not sync `is_sensitive = true` items.
- Future setting can allow "sync sensitive items" with clear warning and per-device encrypted transport requirement.

File/folder entries:

- Open decision. Recommended MVP: exclude `kind = files` from sync until a file-transfer design exists.
- If included later, actual file bytes should use explicit transfer semantics, not silently copy local paths to another device.

## Settings

Add `settings.sync` with defaults disabled:

```rust
pub struct Sync {
    pub enabled: bool,
    pub device_name: String,
    pub discoverable: bool,
    pub sync_text: bool,
    pub sync_images: bool,
    pub sync_files: bool,
    pub sync_sensitive: bool,
}
```

Defaults:

- `enabled = false`
- `discoverable = false` until the user opens pairing or enables nearby discovery
- `sync_text = true`
- `sync_images = true`
- `sync_files = false`
- `sync_sensitive = false`

Settings changes emit `settings://updated`; sync-specific runtime status emits `sync://updated` or narrower events such as `sync://devices-updated`.

## Commands and Events

Commands:

- `get_sync_status`
- `list_discovered_devices`
- `list_paired_devices`
- `start_pairing_mode`
- `request_device_pairing`
- `approve_device_pairing`
- `reject_device_pairing`
- `revoke_paired_device`
- `update_sync_settings`
- `trigger_sync_now`

Events:

- `sync://discovered-devices-updated`
- `sync://pairing-requested`
- `sync://pairing-updated`
- `sync://devices-updated`
- `sync://status-updated`
- `sync://item-applied` if list refresh needs targeted updates, otherwise reuse `clipboard://updated`.

## Future Server-Assisted Sync

The server should provide:

- account or cluster membership after local device trust exists.
- rendezvous: exchange encrypted connection hints.
- relay: opaque byte stream between already-authenticated devices.
- fan-out: store-and-forward encrypted envelopes for offline peers.

The server should not:

- decrypt clipboard payloads.
- become the source of device trust.
- require a different sync item identity or conflict model.

Reserved protocol concepts:

- `cluster_id`
- `transport_kind`
- `server_envelope_id`
- `device_membership_epoch`
- `wrapped_payload_key`
- per-device payload key wrapping for offline delivery.

## Rollout and Compatibility

- Add migrations for sync tables.
- Keep all sync settings default-disabled.
- Treat missing sync tables/settings as disabled for old users after upgrade.
- Hide UI behind the disabled setting until identity initialization succeeds.
- Gate experimental transport code behind Rust modules and settings, not frontend-only flags.

## Risks

- Firewalls may block inbound direct TCP; manual endpoint and future relay are needed.
- mDNS behavior differs on Windows installations; keep UDP broadcast and manual probe.
- Syncing file paths can leak local filesystem layout; exclude by default.
- Silent sync of sensitive clipboard items would violate user expectations; disabled by default.
- Large images can consume bandwidth/storage; use blob digest checks, chunking, and per-device limits.

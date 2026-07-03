# LAN multi-device seamless sync

## Goal

EcoPaste should support seamless clipboard history synchronization between trusted macOS and Windows devices on the same LAN, while keeping the product local-first and safe by default. The pairing and transport design must also leave a stable path for future server-assisted cross-network sync without replacing the local protocol or stored sync model.

## Background

EcoPaste is currently local-only. README explicitly promises local clipboard data, resources, and settings. The codebase stores durable clipboard history in SQLite, stores settings in Rust-owned JSON, and keeps image resources under `resources/clipboard-images`. There is no existing sync, device, pairing, or network module.

External product research shows converging patterns:

- LocalSend uses a serverless local REST protocol with multicast discovery and HTTP scan fallback; HTTPS device fingerprints are used to remember devices.
- Syncthing uses persistent certificate-derived device IDs, periodic local discovery announcements, direct addresses, relay addresses, and a protocol where TLS identity is the trust anchor.
- PairDrop combines local peer discovery with persistent device pairing via short code or QR code, and uses server-assisted rooms / TURN when devices are outside the local network.
- Magic Wormhole demonstrates that human-sized one-time codes can authenticate key exchange with PAKE and keep end-to-end encryption even when a rendezvous or relay server helps connect devices.

See `research/market-and-protocols.md` for source links and extracted design implications.

## Requirements

- R1: Sync must be opt-in. Fresh installs must not advertise, accept pairing, or transmit clipboard data until the user enables sync.
- R2: Supported platforms are macOS and Windows only. The design must not require Linux-specific behavior or promise Linux support.
- R3: Device discovery must work on ordinary LANs and degrade gracefully when multicast, mDNS, UDP broadcast, local firewall rules, or fixed ports fail.
- R4: Pairing must require explicit user consent on both devices and must bind trust to a persistent cryptographic device identity, not to mutable names, IP addresses, hostnames, or ports.
- R5: The default pairing UX must be easy for two desktop devices: discover nearby devices, choose one, compare a short verification code, and approve on both sides. QR / invite URI can be supported as an additional path for future mobile or cross-network flows.
- R6: Paired devices must use authenticated encrypted transport for every later sync connection. Unpaired devices may be discoverable only as metadata and must not receive clipboard payloads.
- R7: Revoking a device must stop new authenticated sessions and remove it from future sync membership without deleting local history by default.
- R8: Sync must not refresh `clipboard_items.updated_at` unless the content is actually reused or deduplicated locally. Sync metadata, acknowledgements, conflict state, and remote receipt state must use separate fields or tables.
- R9: The protocol must separate discovery, pairing, authenticated session setup, sync messages, and large-object transfer so that a future server or relay can reuse the same application-level sync envelopes.
- R10: The first LAN release should prioritize recent clipboard history sync for text, HTML, RTF, and images. File/folder clipboard entries are an open product decision because local paths are often invalid or sensitive on another device.
- R11: Sensitive items must respect existing sensitive-content settings. Secret-like content should not be synced unless the user explicitly enables sensitive sync.
- R12: The design must support future server-assisted sync across networks with end-to-end encrypted payloads, server-side device rendezvous, relay, and multi-device fan-out as transport extensions rather than a new sync protocol.
- R13: Sync state must survive app restart and data-directory switching. It must follow the repository's stable-release migration policy by adding migrations instead of rewriting existing migrations.
- R14: The UI must expose sync status, discovered devices, paired devices, pairing prompts, revoke controls, and per-device health in settings. Frontend state remains a mirror; Rust owns network, trust, storage, and sync decisions.

## Acceptance Criteria

- [ ] PRD, design, and implementation plan describe discovery, pairing, authentication, connection, data model, transport extensibility, and rollout strategy.
- [ ] Design includes a pairing flow with explicit user approval on both devices, short-code verification, persistent device IDs, trust storage, replay protection, expiry, and revocation.
- [ ] Design includes at least two LAN discovery paths plus a manual fallback.
- [ ] Design defines an application-level sync envelope that can run over direct LAN TCP now and over future relay/server transport without changing message semantics.
- [ ] Design explains how text, rich text, images, resources, tombstones, dedupe, conflict handling, and sensitive content are handled.
- [ ] Design explicitly avoids using `clipboard_items.updated_at` as a sync cursor.
- [ ] Design identifies required Rust modules, Tauri commands/events, frontend settings surfaces, SQLite migrations, and tests.
- [ ] Open product decisions are listed and limited to genuinely user-owned scope choices.

## Out of Scope

- Implementing code in this planning phase.
- Linux support.
- Shipping a hosted server, account system, or paid cloud sync in the LAN MVP.
- Syncing all settings between devices in the first release.
- Sharing devices by mutable IP address or a shared password alone.

## Decisions

- D1: The first LAN sync release excludes file/folder clipboard entries. It syncs text, HTML, RTF, and images only. File/folder sync should be designed later as explicit file transfer rather than silently transmitting local paths or file bytes.

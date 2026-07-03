# Market and Protocol Research

## Sources

- LocalSend Protocol v2.1: https://github.com/localsend/protocol
- Syncthing Local Discovery Protocol v4: https://docs.syncthing.net/specs/localdisco-v4.html
- Syncthing Block Exchange Protocol v1: https://docs.syncthing.net/specs/bep-v1.html
- Syncthing Relay Protocol v1: https://docs.syncthing.net/specs/relay-v1.html
- PairDrop README: https://github.com/schlagmichdoch/PairDrop
- Magic Wormhole documentation: https://magic-wormhole.readthedocs.io/en/latest/welcome.html
- SPAKE2+ RFC 9383: https://www.rfc-editor.org/rfc/rfc9383.html

## Observations

### LocalSend

LocalSend is useful as the closest "LAN first, no external server" product pattern.

- The protocol goal is a simple REST protocol without external servers.
- It explicitly does not assume one discovery method works everywhere.
- Discovery uses UDP multicast by default and HTTP registration / local IP scanning as fallback.
- Device announcements include alias, version, device model/type, fingerprint, port, protocol, and feature flags.
- HTTPS fingerprints are used to remember devices; HTTP mode falls back to a generated random fingerprint.
- Transfer is split into metadata preparation and binary upload/download APIs.

Implications for EcoPaste:

- Use multiple discovery mechanisms.
- Keep discovery payload non-sensitive and versioned.
- Store a stable cryptographic fingerprint for remembered peers.
- Split metadata sync from blob/resource transfer.

### Syncthing

Syncthing is useful for long-lived trusted device identity and sync protocol layering.

- Local discovery is periodic announcement-only over UDP broadcast/multicast.
- Device ID is derived from a device X.509 certificate.
- Announcements include addresses, and those addresses can include direct or relay schemes.
- The block exchange protocol runs over reliable transport with TLS 1.3 or later.
- Authentication is based on presented TLS certificates; the reference implementation uses preshared certificate fingerprints as device IDs.
- Relay is a generic byte relay for devices that cannot directly connect, while the end protocol remains opaque to the relay.

Implications for EcoPaste:

- Treat device identity as a long-lived cryptographic identity.
- Use the same application protocol over direct and relay addresses.
- Keep relay/server unable to inspect clipboard payloads.
- Avoid designing sync around IP address stability.

### PairDrop

PairDrop is useful for simple user-facing pairing and server-assisted fallback.

- Local transfer works peer-to-peer on the same network.
- Internet transfers use temporary public rooms.
- Persistent pairing can be established via a 6-digit code or QR code.
- Paired devices can find each other via shared secrets independently of their local network.
- Devices outside local networks can use TURN when direct connectivity fails.

Implications for EcoPaste:

- Short code and QR/invite are understandable pairing primitives.
- Persistent pairing should outlive LAN presence.
- A future server can provide rendezvous and relay without owning plaintext data.

### Magic Wormhole and SPAKE2+

Magic Wormhole is useful for safe short-code bootstrapping over an untrusted rendezvous path.

- It uses human-sized codes with PAKE to derive strong shared keys.
- It can use direct local transport or a relay depending on network conditions.
- The relay carries encrypted traffic and does not become a trusted content holder.
- SPAKE2+ defines a password-authenticated exchange that derives a strong shared key without disclosing the password.

Implications for EcoPaste:

- A short code should authenticate a key exchange, not be used as a bearer token.
- Pairing sessions must be one-time, rate-limited, and expiry-bound.
- Future server pairing can reuse the same code-authenticated exchange.

## Recommended Direction

EcoPaste should combine:

- LocalSend-style multi-path LAN discovery.
- Syncthing-style persistent cryptographic device IDs and relay-ready address schemes.
- PairDrop-style approachable pairing UX.
- Magic Wormhole-style short-code authenticated key establishment for future server-assisted pairing.

The MVP can use direct LAN transport and short-code verification. The protocol should still reserve a PAKE-based pairing method and transport abstraction so a cloud rendezvous service later does not require reworking storage, device trust, or sync envelopes.

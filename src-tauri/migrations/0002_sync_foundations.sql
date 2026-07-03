CREATE TABLE sync_devices (
    device_id     TEXT    PRIMARY KEY,
    display_name  TEXT    NOT NULL,
    platform      TEXT    NOT NULL,
    public_key    TEXT    NOT NULL,
    trust_state   TEXT    NOT NULL,
    last_seen_at  TEXT,
    created_at    TEXT    NOT NULL,
    updated_at    TEXT    NOT NULL
);

CREATE TABLE sync_item_state (
    sync_item_id    TEXT    PRIMARY KEY,
    local_item_id   TEXT    UNIQUE REFERENCES clipboard_items(id) ON DELETE SET NULL,
    origin_device_id TEXT   NOT NULL,
    origin_seq      INTEGER NOT NULL,
    revision        TEXT    NOT NULL,
    deleted_at      TEXT,
    sync_created_at TEXT    NOT NULL,
    sync_updated_at TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    updated_at      TEXT    NOT NULL
);

CREATE UNIQUE INDEX idx_sync_item_state_origin ON sync_item_state (origin_device_id, origin_seq);
CREATE INDEX idx_sync_item_state_local_item_id ON sync_item_state (local_item_id);

CREATE TABLE sync_ops (
    device_id    TEXT    NOT NULL,
    seq          INTEGER NOT NULL,
    op_id        TEXT    NOT NULL UNIQUE,
    entity_type  TEXT    NOT NULL,
    entity_id    TEXT    NOT NULL,
    op_kind      TEXT    NOT NULL,
    payload      TEXT    NOT NULL,
    payload_hash TEXT    NOT NULL,
    created_at   TEXT    NOT NULL,
    updated_at   TEXT    NOT NULL,
    PRIMARY KEY (device_id, seq)
);

CREATE INDEX idx_sync_ops_entity ON sync_ops (entity_type, entity_id);

CREATE TABLE sync_peer_cursors (
    peer_device_id    TEXT    PRIMARY KEY REFERENCES sync_devices(device_id) ON DELETE CASCADE,
    last_sent_seq     INTEGER NOT NULL DEFAULT 0,
    last_received_seq INTEGER NOT NULL DEFAULT 0,
    created_at        TEXT    NOT NULL,
    updated_at        TEXT    NOT NULL
);

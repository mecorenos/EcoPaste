//! Sync engine primitives for clipboard item deltas.
//!
//! The engine owns application-level sync semantics. It records local clipboard
//! creates into the op log and applies remote deltas without using
//! `clipboard_items.updated_at` as a cursor or recency signal.

use anyhow::anyhow;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::clipboard::ImageStore;
use crate::core::{AppError, Result};
use crate::db::items::{content_hash, delete_item, find_item_by_content_hash, insert_item};
use crate::db::models::{ClipboardItem, ClipboardKind, ClipboardSubKind, Platform};
use crate::settings::SyncSettings;
use crate::sync::blobs::{self, ImageBlobManifest};
use crate::sync::store::{
    self, SyncEntityType, SyncItemStateInput, SyncOp, SyncOpInput, SyncOpKind,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardItemCreatePayload {
    pub sync_item_id: String,
    pub origin_device_id: String,
    pub origin_seq: i64,
    pub revision: String,
    pub kind: ClipboardKind,
    pub sub_kind: Option<ClipboardSubKind>,
    pub content: String,
    pub content_hash: String,
    pub search_text: Option<String>,
    pub summary: Option<String>,
    pub size: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub is_sensitive: bool,
    pub platform: Platform,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<ImageBlobManifest>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardItemTombstonePayload {
    pub sync_item_id: String,
    pub origin_device_id: String,
    pub origin_seq: i64,
    pub deleted_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct RemoteSyncOpInput {
    pub peer_device_id: String,
    pub seq: i64,
    pub op_id: String,
    pub op_kind: SyncOpKind,
    pub payload: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRecordOutcome {
    Recorded(SyncOp),
    Skipped,
    AlreadyMapped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteApplyOutcome {
    Created { local_item_id: String },
    Deduplicated { local_item_id: String },
    MissingBlob { manifest: ImageBlobManifest },
    Deleted { local_item_id: Option<String> },
    AlreadyApplied,
    Skipped,
}

/// Record a local clipboard create as a durable sync op when settings allow it.
pub async fn record_local_clipboard_create(
    pool: &SqlitePool,
    local_device_id: &str,
    item: &ClipboardItem,
    settings: &SyncSettings,
) -> Result<LocalRecordOutcome> {
    record_local_clipboard_create_with_blobs(pool, local_device_id, item, settings, None).await
}

/// Record a local clipboard create and include image blob metadata when available.
pub async fn record_local_clipboard_create_with_blobs(
    pool: &SqlitePool,
    local_device_id: &str,
    item: &ClipboardItem,
    settings: &SyncSettings,
    image_store: Option<&ImageStore>,
) -> Result<LocalRecordOutcome> {
    if !should_sync_item(item, settings, image_store.is_some()) {
        return Ok(LocalRecordOutcome::Skipped);
    }

    if store::find_sync_item_state_by_local_id(pool, &item.id)
        .await?
        .is_some()
    {
        return Ok(LocalRecordOutcome::AlreadyMapped);
    }

    let seq = store::next_local_seq(pool, local_device_id).await?;
    let sync_item_id = Uuid::new_v4().to_string();
    let payload = create_payload(item, local_device_id, seq, &sync_item_id, image_store)?;
    let payload_json = serde_json::to_string(&payload)
        .map_err(|err| AppError::Other(anyhow!("sync delta payload is invalid: {err}")))?;
    let payload_hash = store::payload_hash(&payload_json);
    let op = store::insert_sync_op(
        pool,
        &SyncOpInput {
            device_id: local_device_id.to_owned(),
            seq,
            op_id: Uuid::new_v4().to_string(),
            entity_type: SyncEntityType::ClipboardItem,
            entity_id: sync_item_id.clone(),
            op_kind: SyncOpKind::Create,
            payload: payload_json,
            payload_hash,
        },
    )
    .await?;

    store::upsert_sync_item_state(
        pool,
        &SyncItemStateInput {
            sync_item_id,
            local_item_id: Some(item.id.clone()),
            origin_device_id: local_device_id.to_owned(),
            origin_seq: seq,
            revision: payload.revision,
            deleted_at: None,
            sync_created_at: item.created_at,
            sync_updated_at: item.updated_at,
        },
    )
    .await?;

    Ok(LocalRecordOutcome::Recorded(op))
}

/// Apply a remote clipboard delta and advance the peer receive cursor.
pub async fn apply_remote_op(
    pool: &SqlitePool,
    settings: &SyncSettings,
    input: &RemoteSyncOpInput,
) -> Result<RemoteApplyOutcome> {
    apply_remote_op_with_blobs(pool, settings, input, None).await
}

/// Apply a remote clipboard delta, using `image_store` to gate image rows until
/// their blob bytes are present in the existing image resource store.
pub async fn apply_remote_op_with_blobs(
    pool: &SqlitePool,
    settings: &SyncSettings,
    input: &RemoteSyncOpInput,
    image_store: Option<&ImageStore>,
) -> Result<RemoteApplyOutcome> {
    let outcome = match input.op_kind {
        SyncOpKind::Create => apply_remote_create(pool, settings, input, image_store).await?,
        SyncOpKind::Tombstone => apply_remote_tombstone(pool, input).await?,
    };

    if !matches!(outcome, RemoteApplyOutcome::MissingBlob { .. }) {
        store::advance_peer_received_cursor(pool, &input.peer_device_id, input.seq).await?;
    }

    Ok(outcome)
}

fn create_payload(
    item: &ClipboardItem,
    local_device_id: &str,
    seq: i64,
    sync_item_id: &str,
    image_store: Option<&ImageStore>,
) -> Result<ClipboardItemCreatePayload> {
    let blob = match (item.kind, image_store) {
        (ClipboardKind::Image, Some(store)) => blobs::image_manifest_for_item(store, item)?,
        _ => None,
    };

    Ok(ClipboardItemCreatePayload {
        sync_item_id: sync_item_id.to_owned(),
        origin_device_id: local_device_id.to_owned(),
        origin_seq: seq,
        revision: item.content_hash.clone(),
        kind: item.kind,
        sub_kind: item.sub_kind,
        content: item.content.clone(),
        content_hash: item.content_hash.clone(),
        search_text: item.search_text.clone(),
        summary: item.summary.clone(),
        size: item.size,
        width: item.width,
        height: item.height,
        is_sensitive: item.is_sensitive,
        platform: item.platform,
        created_at: item.created_at,
        blob,
    })
}

async fn apply_remote_create(
    pool: &SqlitePool,
    settings: &SyncSettings,
    input: &RemoteSyncOpInput,
    image_store: Option<&ImageStore>,
) -> Result<RemoteApplyOutcome> {
    if store::find_sync_item_state_by_origin(pool, &input.peer_device_id, input.seq)
        .await?
        .is_some()
    {
        return Ok(RemoteApplyOutcome::AlreadyApplied);
    }

    let payload: ClipboardItemCreatePayload = serde_json::from_str(&input.payload)
        .map_err(|err| AppError::Other(anyhow!("sync create payload is invalid: {err}")))?;
    validate_create_payload(&payload, input)?;

    insert_received_op(
        pool,
        input,
        SyncEntityType::ClipboardItem,
        &payload.sync_item_id,
    )
    .await?;

    if !should_apply_payload(&payload, settings) {
        return Ok(RemoteApplyOutcome::Skipped);
    }

    if let Some(outcome) = missing_image_blob_outcome(&payload, image_store)? {
        return Ok(outcome);
    }

    if let Some(existing_state) =
        store::find_sync_item_state_by_sync_id(pool, &payload.sync_item_id).await?
    {
        if existing_state.deleted_at.is_some() {
            return Ok(RemoteApplyOutcome::AlreadyApplied);
        }

        if let Some(local_item_id) = existing_state.local_item_id {
            return Ok(RemoteApplyOutcome::Deduplicated { local_item_id });
        }
    }

    if let Some(existing_item) = find_item_by_content_hash(pool, &payload.content_hash).await? {
        store::upsert_sync_item_state(pool, &state_input(&payload, Some(existing_item.id.clone())))
            .await?;
        return Ok(RemoteApplyOutcome::Deduplicated {
            local_item_id: existing_item.id,
        });
    }

    let item = item_from_payload(&payload);
    insert_item(pool, &item).await?;
    store::upsert_sync_item_state(pool, &state_input(&payload, Some(item.id.clone()))).await?;

    Ok(RemoteApplyOutcome::Created {
        local_item_id: item.id,
    })
}

async fn apply_remote_tombstone(
    pool: &SqlitePool,
    input: &RemoteSyncOpInput,
) -> Result<RemoteApplyOutcome> {
    let payload: ClipboardItemTombstonePayload = serde_json::from_str(&input.payload)
        .map_err(|err| AppError::Other(anyhow!("sync tombstone payload is invalid: {err}")))?;

    insert_received_op(
        pool,
        input,
        SyncEntityType::ClipboardItem,
        &payload.sync_item_id,
    )
    .await?;

    let state = match store::find_sync_item_state_by_sync_id(pool, &payload.sync_item_id).await? {
        Some(state) => state,
        None => {
            let state = store::upsert_sync_item_state(
                pool,
                &SyncItemStateInput {
                    sync_item_id: payload.sync_item_id.clone(),
                    local_item_id: None,
                    origin_device_id: payload.origin_device_id.clone(),
                    origin_seq: payload.origin_seq,
                    revision: "deleted".to_owned(),
                    deleted_at: Some(payload.deleted_at),
                    sync_created_at: payload.deleted_at,
                    sync_updated_at: payload.deleted_at,
                },
            )
            .await?;
            return Ok(RemoteApplyOutcome::Deleted {
                local_item_id: state.local_item_id,
            });
        }
    };

    if state.deleted_at.is_some() {
        return Ok(RemoteApplyOutcome::AlreadyApplied);
    }

    let local_item_id = state.local_item_id.clone();
    if let Some(id) = local_item_id.as_deref() {
        delete_item(pool, id).await?;
    }
    store::mark_sync_item_deleted(pool, &payload.sync_item_id, payload.deleted_at).await?;

    Ok(RemoteApplyOutcome::Deleted { local_item_id })
}

async fn insert_received_op(
    pool: &SqlitePool,
    input: &RemoteSyncOpInput,
    entity_type: SyncEntityType,
    entity_id: &str,
) -> Result<SyncOp> {
    store::insert_sync_op(
        pool,
        &SyncOpInput {
            device_id: input.peer_device_id.clone(),
            seq: input.seq,
            op_id: input.op_id.clone(),
            entity_type,
            entity_id: entity_id.to_owned(),
            op_kind: input.op_kind,
            payload: input.payload.clone(),
            payload_hash: store::payload_hash(&input.payload),
        },
    )
    .await
}

fn state_input(
    payload: &ClipboardItemCreatePayload,
    local_item_id: Option<String>,
) -> SyncItemStateInput {
    SyncItemStateInput {
        sync_item_id: payload.sync_item_id.clone(),
        local_item_id,
        origin_device_id: payload.origin_device_id.clone(),
        origin_seq: payload.origin_seq,
        revision: payload.revision.clone(),
        deleted_at: None,
        sync_created_at: payload.created_at,
        sync_updated_at: payload.created_at,
    }
}

fn item_from_payload(payload: &ClipboardItemCreatePayload) -> ClipboardItem {
    ClipboardItem {
        id: Uuid::new_v4().to_string(),
        kind: payload.kind,
        sub_kind: payload.sub_kind,
        group_id: None,
        source_app_id: None,
        content: payload.content.clone(),
        content_hash: payload.content_hash.clone(),
        search_text: payload.search_text.clone(),
        summary: payload.summary.clone(),
        file_types: None,
        size: payload.size,
        width: payload.width,
        height: payload.height,
        use_count: 1,
        is_favorite: false,
        is_pinned: false,
        is_sensitive: payload.is_sensitive,
        platform: payload.platform,
        note: None,
        created_at: payload.created_at,
        updated_at: payload.created_at,
        source_app_name: None,
        source_app_icon_file: None,
        source_app_icon_path: None,
        image_thumbnail_path: None,
        file_entries: None,
        files_preview_kind: None,
        available_actions: Vec::new(),
        color_preview: None,
        display_created_at: String::new(),
    }
}

fn validate_create_payload(
    payload: &ClipboardItemCreatePayload,
    input: &RemoteSyncOpInput,
) -> Result<()> {
    if payload.origin_device_id != input.peer_device_id || payload.origin_seq != input.seq {
        return Err(AppError::Other(anyhow!(
            "sync create payload origin does not match the envelope"
        )));
    }

    let expected_hash = content_hash(payload.kind, &payload.content);
    if payload.content_hash != expected_hash {
        return Err(AppError::Other(anyhow!(
            "sync create payload content hash is invalid"
        )));
    }

    if payload.kind == ClipboardKind::Image {
        let Some(manifest) = payload.blob.as_ref() else {
            return Err(AppError::Other(anyhow!(
                "sync image create payload is missing a blob manifest"
            )));
        };
        blobs::validate_manifest(manifest, blobs::BlobTransferLimits::default())?;
        if payload.content != manifest.file_name {
            return Err(AppError::Other(anyhow!(
                "sync image payload content does not match the blob manifest"
            )));
        }
    }

    Ok(())
}

fn missing_image_blob_outcome(
    payload: &ClipboardItemCreatePayload,
    image_store: Option<&ImageStore>,
) -> Result<Option<RemoteApplyOutcome>> {
    if payload.kind != ClipboardKind::Image {
        return Ok(None);
    }

    let Some(manifest) = payload.blob.as_ref() else {
        return Err(AppError::Other(anyhow!(
            "sync image create payload is missing a blob manifest"
        )));
    };
    let Some(store) = image_store else {
        return Ok(Some(RemoteApplyOutcome::MissingBlob {
            manifest: manifest.clone(),
        }));
    };

    let offer = blobs::blob_offer(&payload.sync_item_id, manifest.clone());
    if blobs::next_blob_request(store, &offer, blobs::BlobTransferLimits::default())?.is_some() {
        return Ok(Some(RemoteApplyOutcome::MissingBlob {
            manifest: manifest.clone(),
        }));
    }

    Ok(None)
}

fn should_sync_item(
    item: &ClipboardItem,
    settings: &SyncSettings,
    image_store_available: bool,
) -> bool {
    if item.is_sensitive && !settings.sync_sensitive {
        return false;
    }

    match item.kind {
        ClipboardKind::Text => settings.sync_text,
        ClipboardKind::Image => settings.sync_images && image_store_available,
        ClipboardKind::Files => false,
    }
}

fn should_apply_payload(payload: &ClipboardItemCreatePayload, settings: &SyncSettings) -> bool {
    if payload.is_sensitive && !settings.sync_sensitive {
        return false;
    }

    match payload.kind {
        ClipboardKind::Text => settings.sync_text,
        ClipboardKind::Image => settings.sync_images,
        ClipboardKind::Files => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::items::{find_item_by_content_hash, find_item_by_id, insert_item};
    use crate::db::test_support::memory_pool;
    use crate::sync::store::{SyncDeviceInput, TrustState};

    fn ts(value: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(value, 0).unwrap()
    }

    fn settings() -> SyncSettings {
        SyncSettings {
            enabled: true,
            ..SyncSettings::default()
        }
    }

    fn sample_item(id: &str, content: &str) -> ClipboardItem {
        ClipboardItem {
            id: id.to_owned(),
            kind: ClipboardKind::Text,
            sub_kind: None,
            group_id: None,
            source_app_id: None,
            content: content.to_owned(),
            content_hash: content_hash(ClipboardKind::Text, content),
            search_text: Some(content.to_owned()),
            summary: Some(content.to_owned()),
            file_types: None,
            size: Some(content.len() as i64),
            width: None,
            height: None,
            use_count: 1,
            is_favorite: false,
            is_pinned: false,
            is_sensitive: false,
            platform: Platform::Macos,
            note: None,
            created_at: ts(1_700_000_000),
            updated_at: ts(1_700_000_000),
            source_app_name: None,
            source_app_icon_file: None,
            source_app_icon_path: None,
            image_thumbnail_path: None,
            file_entries: None,
            files_preview_kind: None,
            available_actions: Vec::new(),
            color_preview: None,
            display_created_at: String::new(),
        }
    }

    async fn trust_peer(pool: &SqlitePool) {
        store::upsert_device(
            pool,
            &SyncDeviceInput {
                device_id: "peer-device".to_owned(),
                display_name: "Peer".to_owned(),
                platform: Platform::Windows,
                public_key: "peer-public-key".to_owned(),
                trust_state: TrustState::Trusted,
                last_seen_at: Some(Utc::now()),
            },
        )
        .await
        .unwrap();
    }

    fn remote_create(seq: i64, sync_item_id: &str, content: &str) -> RemoteSyncOpInput {
        let payload = ClipboardItemCreatePayload {
            sync_item_id: sync_item_id.to_owned(),
            origin_device_id: "peer-device".to_owned(),
            origin_seq: seq,
            revision: content_hash(ClipboardKind::Text, content),
            kind: ClipboardKind::Text,
            sub_kind: None,
            content: content.to_owned(),
            content_hash: content_hash(ClipboardKind::Text, content),
            search_text: Some(content.to_owned()),
            summary: Some(content.to_owned()),
            size: Some(content.len() as i64),
            width: None,
            height: None,
            is_sensitive: false,
            platform: Platform::Windows,
            created_at: ts(1_700_000_100 + seq),
            blob: None,
        };

        RemoteSyncOpInput {
            peer_device_id: "peer-device".to_owned(),
            seq,
            op_id: format!("remote-op-{seq}"),
            op_kind: SyncOpKind::Create,
            payload: serde_json::to_string(&payload).unwrap(),
        }
    }

    fn remote_tombstone(seq: i64, sync_item_id: &str, origin_seq: i64) -> RemoteSyncOpInput {
        let payload = ClipboardItemTombstonePayload {
            sync_item_id: sync_item_id.to_owned(),
            origin_device_id: "peer-device".to_owned(),
            origin_seq,
            deleted_at: ts(1_700_001_000 + seq),
        };

        RemoteSyncOpInput {
            peer_device_id: "peer-device".to_owned(),
            seq,
            op_id: format!("remote-op-{seq}"),
            op_kind: SyncOpKind::Tombstone,
            payload: serde_json::to_string(&payload).unwrap(),
        }
    }

    #[tokio::test]
    async fn local_create_records_incrementing_ops_and_mapping() {
        let pool = memory_pool().await;
        let first = sample_item("local-a", "alpha");
        let second = sample_item("local-b", "beta");
        insert_item(&pool, &first).await.unwrap();
        insert_item(&pool, &second).await.unwrap();

        let first_outcome =
            record_local_clipboard_create(&pool, "local-device", &first, &settings())
                .await
                .unwrap();
        let second_outcome =
            record_local_clipboard_create(&pool, "local-device", &second, &settings())
                .await
                .unwrap();

        let LocalRecordOutcome::Recorded(first_op) = first_outcome else {
            panic!("first local create should be recorded");
        };
        let LocalRecordOutcome::Recorded(second_op) = second_outcome else {
            panic!("second local create should be recorded");
        };
        assert_eq!(first_op.seq, 1);
        assert_eq!(second_op.seq, 2);
        assert!(store::find_sync_item_state_by_local_id(&pool, "local-a")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn remote_create_is_idempotent() {
        let pool = memory_pool().await;
        trust_peer(&pool).await;
        let input = remote_create(1, "sync-alpha", "alpha");

        let first = apply_remote_op(&pool, &settings(), &input).await.unwrap();
        let second = apply_remote_op(&pool, &settings(), &input).await.unwrap();

        assert!(matches!(first, RemoteApplyOutcome::Created { .. }));
        assert_eq!(second, RemoteApplyOutcome::AlreadyApplied);
        assert_eq!(
            store::advance_peer_received_cursor(&pool, "peer-device", 1)
                .await
                .unwrap()
                .last_received_seq,
            1
        );
    }

    #[tokio::test]
    async fn remote_create_dedupes_by_content_hash_without_reuse_bump() {
        let pool = memory_pool().await;
        trust_peer(&pool).await;
        let existing = sample_item("existing", "same-content");
        let original_updated_at = existing.updated_at;
        insert_item(&pool, &existing).await.unwrap();

        let outcome = apply_remote_op(
            &pool,
            &settings(),
            &remote_create(1, "sync-same", "same-content"),
        )
        .await
        .unwrap();

        assert_eq!(
            outcome,
            RemoteApplyOutcome::Deduplicated {
                local_item_id: "existing".to_owned()
            }
        );
        let stored = find_item_by_id(&pool, "existing").await.unwrap().unwrap();
        assert_eq!(stored.use_count, 1);
        assert_eq!(stored.updated_at, original_updated_at);
        assert_eq!(
            store::find_sync_item_state_by_sync_id(&pool, "sync-same")
                .await
                .unwrap()
                .unwrap()
                .local_item_id
                .as_deref(),
            Some("existing")
        );
    }

    #[tokio::test]
    async fn remote_tombstone_removes_local_item_but_keeps_sync_mapping() {
        let pool = memory_pool().await;
        trust_peer(&pool).await;
        let create = remote_create(1, "sync-delete", "delete me");
        let created = apply_remote_op(&pool, &settings(), &create).await.unwrap();
        let RemoteApplyOutcome::Created { local_item_id } = created else {
            panic!("remote create should insert a local item");
        };

        let outcome = apply_remote_op(&pool, &settings(), &remote_tombstone(2, "sync-delete", 1))
            .await
            .unwrap();

        assert_eq!(
            outcome,
            RemoteApplyOutcome::Deleted {
                local_item_id: Some(local_item_id.clone())
            }
        );
        assert!(find_item_by_id(&pool, &local_item_id)
            .await
            .unwrap()
            .is_none());
        let state = store::find_sync_item_state_by_sync_id(&pool, "sync-delete")
            .await
            .unwrap()
            .unwrap();
        assert!(state.deleted_at.is_some());
        assert!(state.local_item_id.is_none());
    }

    #[tokio::test]
    async fn image_create_waits_for_blob_then_applies() {
        let source_pool = memory_pool().await;
        let target_pool = memory_pool().await;
        let (_source_dir, source_store) = temp_image_store();
        let (_target_dir, target_store) = temp_image_store();
        let settings = settings();
        let image_item = sample_image_item(&source_store);
        insert_item(&source_pool, &image_item).await.unwrap();
        store::upsert_device(
            &target_pool,
            &SyncDeviceInput {
                device_id: "source-device".to_owned(),
                display_name: "Source".to_owned(),
                platform: Platform::Macos,
                public_key: "source-public-key".to_owned(),
                trust_state: TrustState::Trusted,
                last_seen_at: Some(Utc::now()),
            },
        )
        .await
        .unwrap();

        let outcome = record_local_clipboard_create_with_blobs(
            &source_pool,
            "source-device",
            &image_item,
            &settings,
            Some(&source_store),
        )
        .await
        .unwrap();
        let LocalRecordOutcome::Recorded(op) = outcome else {
            panic!("image create should be recorded");
        };
        let remote = RemoteSyncOpInput {
            peer_device_id: "source-device".to_owned(),
            seq: op.seq,
            op_id: op.op_id,
            op_kind: op.op_kind,
            payload: op.payload,
        };

        let missing =
            apply_remote_op_with_blobs(&target_pool, &settings, &remote, Some(&target_store))
                .await
                .unwrap();
        let RemoteApplyOutcome::MissingBlob { manifest } = missing else {
            panic!("image create should wait for blob bytes");
        };
        assert!(
            find_item_by_content_hash(&target_pool, &image_item.content_hash)
                .await
                .unwrap()
                .is_none()
        );

        let mut transfer_manifest = manifest.clone();
        transfer_manifest.chunk_size = 17;
        transfer_blob(&source_store, &target_store, &transfer_manifest);
        let applied =
            apply_remote_op_with_blobs(&target_pool, &settings, &remote, Some(&target_store))
                .await
                .unwrap();

        assert!(matches!(applied, RemoteApplyOutcome::Created { .. }));
        assert!(target_store.has_origin(&manifest.file_name));
        let stored = find_item_by_content_hash(&target_pool, &image_item.content_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.kind, ClipboardKind::Image);
        assert_eq!(stored.content, manifest.file_name);
    }

    fn temp_image_store() -> (TempDir, ImageStore) {
        let dir = TempDir::new();
        let store = ImageStore::for_test(dir.path().join("resources").join("clipboard-images"));
        (dir, store)
    }

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        use std::io::Cursor;
        let buf = image::RgbaImage::from_pixel(w, h, image::Rgba([24, 48, 96, 255]));
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buf)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn sample_image_item(store: &ImageStore) -> ClipboardItem {
        let bytes = sample_png(24, 16);
        let stored = store
            .store(&crate::clipboard::ImagePayload {
                bytes,
                width: 24,
                height: 16,
            })
            .unwrap();

        ClipboardItem {
            id: "local-image".to_owned(),
            kind: ClipboardKind::Image,
            sub_kind: None,
            group_id: None,
            source_app_id: None,
            content: stored.file_name.clone(),
            content_hash: content_hash(ClipboardKind::Image, &stored.file_name),
            search_text: None,
            summary: None,
            file_types: None,
            size: Some(stored.size),
            width: Some(stored.width),
            height: Some(stored.height),
            use_count: 1,
            is_favorite: false,
            is_pinned: false,
            is_sensitive: false,
            platform: Platform::Macos,
            note: None,
            created_at: ts(1_700_000_000),
            updated_at: ts(1_700_000_000),
            source_app_name: None,
            source_app_icon_file: None,
            source_app_icon_path: None,
            image_thumbnail_path: None,
            file_entries: None,
            files_preview_kind: None,
            available_actions: Vec::new(),
            color_preview: None,
            display_created_at: String::new(),
        }
    }

    fn transfer_blob(
        source_store: &ImageStore,
        target_store: &ImageStore,
        manifest: &ImageBlobManifest,
    ) {
        let limits = blobs::BlobTransferLimits {
            max_blob_bytes: blobs::MAX_IMAGE_BLOB_BYTES,
            max_chunk_bytes: 17,
        };
        let cancel = blobs::BlobCancelToken::default();
        let offer = blobs::blob_offer("sync-image", manifest.clone());
        let mut assembler = blobs::BlobAssembler::new(manifest.clone(), limits).unwrap();

        assert!(blobs::next_blob_request(target_store, &offer, limits)
            .unwrap()
            .is_some());
        while let Some(request) = assembler.next_request(&offer.transfer_id, limits) {
            let chunk = blobs::build_chunk(source_store, &request, limits, &cancel).unwrap();
            assembler.push_chunk(&chunk, limits, &cancel).unwrap();
        }
        assembler.finish(target_store, limits, &cancel).unwrap();
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("ecopaste-sync-engine-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }
}

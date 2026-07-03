use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqlitePool, Type};
use uuid::Uuid;

use crate::core::Result;
use crate::db::models::Platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub enum TrustState {
    Pending,
    Trusted,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SyncDevice {
    pub device_id: String,
    pub display_name: String,
    pub platform: Platform,
    pub public_key: String,
    pub trust_state: TrustState,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct SyncDeviceInput {
    pub device_id: String,
    pub display_name: String,
    pub platform: Platform,
    pub public_key: String,
    pub trust_state: TrustState,
    pub last_seen_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SyncPeerCursor {
    pub peer_device_id: String,
    pub last_sent_seq: i64,
    pub last_received_seq: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub enum SyncEntityType {
    ClipboardItem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub enum SyncOpKind {
    Create,
    Tombstone,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SyncItemState {
    pub sync_item_id: String,
    pub local_item_id: Option<String>,
    pub origin_device_id: String,
    pub origin_seq: i64,
    pub revision: String,
    pub deleted_at: Option<DateTime<Utc>>,
    pub sync_created_at: DateTime<Utc>,
    pub sync_updated_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct SyncItemStateInput {
    pub sync_item_id: String,
    pub local_item_id: Option<String>,
    pub origin_device_id: String,
    pub origin_seq: i64,
    pub revision: String,
    pub deleted_at: Option<DateTime<Utc>>,
    pub sync_created_at: DateTime<Utc>,
    pub sync_updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SyncOp {
    pub device_id: String,
    pub seq: i64,
    pub op_id: String,
    pub entity_type: SyncEntityType,
    pub entity_id: String,
    pub op_kind: SyncOpKind,
    pub payload: String,
    pub payload_hash: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct SyncOpInput {
    pub device_id: String,
    pub seq: i64,
    pub op_id: String,
    pub entity_type: SyncEntityType,
    pub entity_id: String,
    pub op_kind: SyncOpKind,
    pub payload: String,
    pub payload_hash: String,
}

/// 插入或更新一个同步设备的信任记录，设备身份由长期公钥指纹决定。
pub async fn upsert_device(pool: &SqlitePool, input: &SyncDeviceInput) -> Result<SyncDevice> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_devices \
         (device_id, display_name, platform, public_key, trust_state, last_seen_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(device_id) DO UPDATE SET \
         display_name = excluded.display_name, \
         platform = excluded.platform, \
         public_key = excluded.public_key, \
         trust_state = excluded.trust_state, \
         last_seen_at = excluded.last_seen_at, \
         updated_at = excluded.updated_at",
    )
    .bind(input.device_id.as_str())
    .bind(input.display_name.as_str())
    .bind(input.platform)
    .bind(input.public_key.as_str())
    .bind(input.trust_state)
    .bind(input.last_seen_at)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to upsert sync device")?;

    find_device(pool, &input.device_id)
        .await?
        .context("sync device missing after upsert")
        .map_err(Into::into)
}

/// 读取单个同步设备记录。
pub async fn find_device(pool: &SqlitePool, device_id: &str) -> Result<Option<SyncDevice>> {
    let device = sqlx::query_as::<_, SyncDevice>(
        "SELECT device_id, display_name, platform, public_key, trust_state, last_seen_at, \
         created_at, updated_at FROM sync_devices WHERE device_id = ?",
    )
    .bind(device_id)
    .fetch_optional(pool)
    .await
    .context("failed to find sync device")?;

    Ok(device)
}

/// 列出所有未撤销的配对设备。
pub async fn list_paired_devices(pool: &SqlitePool) -> Result<Vec<SyncDevice>> {
    let devices = sqlx::query_as::<_, SyncDevice>(
        "SELECT device_id, display_name, platform, public_key, trust_state, last_seen_at, \
         created_at, updated_at FROM sync_devices \
         WHERE trust_state = 'trusted' ORDER BY updated_at DESC",
    )
    .fetch_all(pool)
    .await
    .context("failed to list paired sync devices")?;

    Ok(devices)
}

/// 统计可信设备数量，供设置页状态轻量展示。
pub async fn count_paired_devices(pool: &SqlitePool) -> Result<i64> {
    let count =
        sqlx::query_scalar("SELECT COUNT(*) FROM sync_devices WHERE trust_state = 'trusted'")
            .fetch_one(pool)
            .await
            .context("failed to count paired sync devices")?;

    Ok(count)
}

/// 撤销设备信任；保留记录用于审计和避免误删本地历史。
pub async fn revoke_device(pool: &SqlitePool, device_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE sync_devices SET trust_state = 'revoked', updated_at = ? WHERE device_id = ?",
    )
    .bind(Utc::now())
    .bind(device_id)
    .execute(pool)
    .await
    .context("failed to revoke sync device")?;

    Ok(())
}

/// 幂等创建或推进某个 peer 的同步 cursor。
pub async fn upsert_peer_cursor(
    pool: &SqlitePool,
    peer_device_id: &str,
    last_sent_seq: i64,
    last_received_seq: i64,
) -> Result<SyncPeerCursor> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_peer_cursors \
         (peer_device_id, last_sent_seq, last_received_seq, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(peer_device_id) DO UPDATE SET \
         last_sent_seq = excluded.last_sent_seq, \
         last_received_seq = excluded.last_received_seq, \
         updated_at = excluded.updated_at",
    )
    .bind(peer_device_id)
    .bind(last_sent_seq)
    .bind(last_received_seq)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to upsert sync peer cursor")?;

    let cursor = sqlx::query_as::<_, SyncPeerCursor>(
        "SELECT peer_device_id, last_sent_seq, last_received_seq, created_at, updated_at \
         FROM sync_peer_cursors WHERE peer_device_id = ?",
    )
    .bind(peer_device_id)
    .fetch_one(pool)
    .await
    .context("failed to load sync peer cursor")?;

    Ok(cursor)
}

/// 返回指定设备下一个本地 op 序号。序号只属于设备自身，不依赖剪贴板时间。
pub async fn next_local_seq(pool: &SqlitePool, device_id: &str) -> Result<i64> {
    let seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM sync_ops WHERE device_id = ?")
            .bind(device_id)
            .fetch_one(pool)
            .await
            .context("failed to allocate next sync sequence")?;

    Ok(seq)
}

/// 插入一条本地生成的同步 op，并自动分配单调递增序号。
pub async fn insert_local_op(
    pool: &SqlitePool,
    device_id: &str,
    entity_type: SyncEntityType,
    entity_id: &str,
    op_kind: SyncOpKind,
    payload: &str,
) -> Result<SyncOp> {
    let seq = next_local_seq(pool, device_id).await?;
    let input = SyncOpInput {
        device_id: device_id.to_owned(),
        seq,
        op_id: Uuid::new_v4().to_string(),
        entity_type,
        entity_id: entity_id.to_owned(),
        op_kind,
        payload: payload.to_owned(),
        payload_hash: payload_hash(payload),
    };

    insert_sync_op(pool, &input).await
}

/// 幂等插入同步 op。远端重放同一 `(device_id, seq)` 时返回已有记录。
pub async fn insert_sync_op(pool: &SqlitePool, input: &SyncOpInput) -> Result<SyncOp> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_ops \
         (device_id, seq, op_id, entity_type, entity_id, op_kind, payload, payload_hash, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(device_id, seq) DO NOTHING",
    )
    .bind(input.device_id.as_str())
    .bind(input.seq)
    .bind(input.op_id.as_str())
    .bind(input.entity_type)
    .bind(input.entity_id.as_str())
    .bind(input.op_kind)
    .bind(input.payload.as_str())
    .bind(input.payload_hash.as_str())
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to insert sync op")?;

    find_sync_op(pool, &input.device_id, input.seq)
        .await?
        .context("sync op missing after insert")
        .map_err(Into::into)
}

/// 按设备序号读取同步 op。
pub async fn find_sync_op(pool: &SqlitePool, device_id: &str, seq: i64) -> Result<Option<SyncOp>> {
    let op = sqlx::query_as::<_, SyncOp>(
        "SELECT device_id, seq, op_id, entity_type, entity_id, op_kind, payload, payload_hash, \
         created_at, updated_at FROM sync_ops WHERE device_id = ? AND seq = ?",
    )
    .bind(device_id)
    .bind(seq)
    .fetch_optional(pool)
    .await
    .context("failed to find sync op")?;

    Ok(op)
}

/// 列出某设备在指定 cursor 之后的 op，供直连或未来服务器 fan-out 复用。
pub async fn list_ops_after(
    pool: &SqlitePool,
    device_id: &str,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<SyncOp>> {
    let ops = sqlx::query_as::<_, SyncOp>(
        "SELECT device_id, seq, op_id, entity_type, entity_id, op_kind, payload, payload_hash, \
         created_at, updated_at FROM sync_ops \
         WHERE device_id = ? AND seq > ? ORDER BY seq ASC LIMIT ?",
    )
    .bind(device_id)
    .bind(after_seq)
    .bind(limit.max(1))
    .fetch_all(pool)
    .await
    .context("failed to list sync ops")?;

    Ok(ops)
}

/// 插入或更新本地 item 与全局 sync item 的映射。
pub async fn upsert_sync_item_state(
    pool: &SqlitePool,
    input: &SyncItemStateInput,
) -> Result<SyncItemState> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_item_state \
         (sync_item_id, local_item_id, origin_device_id, origin_seq, revision, deleted_at, \
          sync_created_at, sync_updated_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(sync_item_id) DO UPDATE SET \
         local_item_id = excluded.local_item_id, \
         revision = excluded.revision, \
         deleted_at = excluded.deleted_at, \
         sync_updated_at = excluded.sync_updated_at, \
         updated_at = excluded.updated_at",
    )
    .bind(input.sync_item_id.as_str())
    .bind(input.local_item_id.as_deref())
    .bind(input.origin_device_id.as_str())
    .bind(input.origin_seq)
    .bind(input.revision.as_str())
    .bind(input.deleted_at)
    .bind(input.sync_created_at)
    .bind(input.sync_updated_at)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to upsert sync item state")?;

    find_sync_item_state_by_sync_id(pool, &input.sync_item_id)
        .await?
        .context("sync item state missing after upsert")
        .map_err(Into::into)
}

/// 通过全局 sync item id 查找本地映射。
pub async fn find_sync_item_state_by_sync_id(
    pool: &SqlitePool,
    sync_item_id: &str,
) -> Result<Option<SyncItemState>> {
    let state = sqlx::query_as::<_, SyncItemState>(
        "SELECT sync_item_id, local_item_id, origin_device_id, origin_seq, revision, deleted_at, \
         sync_created_at, sync_updated_at, created_at, updated_at \
         FROM sync_item_state WHERE sync_item_id = ?",
    )
    .bind(sync_item_id)
    .fetch_optional(pool)
    .await
    .context("failed to find sync item state")?;

    Ok(state)
}

/// 通过本地剪贴板 id 查找同步映射。
pub async fn find_sync_item_state_by_local_id(
    pool: &SqlitePool,
    local_item_id: &str,
) -> Result<Option<SyncItemState>> {
    let state = sqlx::query_as::<_, SyncItemState>(
        "SELECT sync_item_id, local_item_id, origin_device_id, origin_seq, revision, deleted_at, \
         sync_created_at, sync_updated_at, created_at, updated_at \
         FROM sync_item_state WHERE local_item_id = ?",
    )
    .bind(local_item_id)
    .fetch_optional(pool)
    .await
    .context("failed to find sync item state by local item")?;

    Ok(state)
}

/// 通过原始设备序号查找同步映射，用于远端重放幂等处理。
pub async fn find_sync_item_state_by_origin(
    pool: &SqlitePool,
    origin_device_id: &str,
    origin_seq: i64,
) -> Result<Option<SyncItemState>> {
    let state = sqlx::query_as::<_, SyncItemState>(
        "SELECT sync_item_id, local_item_id, origin_device_id, origin_seq, revision, deleted_at, \
         sync_created_at, sync_updated_at, created_at, updated_at \
         FROM sync_item_state WHERE origin_device_id = ? AND origin_seq = ?",
    )
    .bind(origin_device_id)
    .bind(origin_seq)
    .fetch_optional(pool)
    .await
    .context("failed to find sync item state by origin")?;

    Ok(state)
}

/// 标记同步 item 已删除，并保留映射以便后续远端重放可以幂等跳过。
pub async fn mark_sync_item_deleted(
    pool: &SqlitePool,
    sync_item_id: &str,
    deleted_at: DateTime<Utc>,
) -> Result<Option<SyncItemState>> {
    let now = Utc::now();

    sqlx::query(
        "UPDATE sync_item_state SET local_item_id = NULL, deleted_at = ?, \
         sync_updated_at = ?, updated_at = ? WHERE sync_item_id = ?",
    )
    .bind(deleted_at)
    .bind(deleted_at)
    .bind(now)
    .bind(sync_item_id)
    .execute(pool)
    .await
    .context("failed to mark sync item deleted")?;

    find_sync_item_state_by_sync_id(pool, sync_item_id).await
}

/// 推进某个 peer 的接收 cursor；旧消息重放不会让 cursor 倒退。
pub async fn advance_peer_received_cursor(
    pool: &SqlitePool,
    peer_device_id: &str,
    received_seq: i64,
) -> Result<SyncPeerCursor> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_peer_cursors \
         (peer_device_id, last_sent_seq, last_received_seq, created_at, updated_at) \
         VALUES (?, 0, ?, ?, ?) \
         ON CONFLICT(peer_device_id) DO UPDATE SET \
         last_received_seq = MAX(sync_peer_cursors.last_received_seq, excluded.last_received_seq), \
         updated_at = excluded.updated_at",
    )
    .bind(peer_device_id)
    .bind(received_seq)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to advance sync peer receive cursor")?;

    load_peer_cursor(pool, peer_device_id).await
}

/// 推进发送 cursor；用于未来 ack 处理。
pub async fn advance_peer_sent_cursor(
    pool: &SqlitePool,
    peer_device_id: &str,
    sent_seq: i64,
) -> Result<SyncPeerCursor> {
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sync_peer_cursors \
         (peer_device_id, last_sent_seq, last_received_seq, created_at, updated_at) \
         VALUES (?, ?, 0, ?, ?) \
         ON CONFLICT(peer_device_id) DO UPDATE SET \
         last_sent_seq = MAX(sync_peer_cursors.last_sent_seq, excluded.last_sent_seq), \
         updated_at = excluded.updated_at",
    )
    .bind(peer_device_id)
    .bind(sent_seq)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .context("failed to advance sync peer send cursor")?;

    load_peer_cursor(pool, peer_device_id).await
}

async fn load_peer_cursor(pool: &SqlitePool, peer_device_id: &str) -> Result<SyncPeerCursor> {
    let cursor = sqlx::query_as::<_, SyncPeerCursor>(
        "SELECT peer_device_id, last_sent_seq, last_received_seq, created_at, updated_at \
         FROM sync_peer_cursors WHERE peer_device_id = ?",
    )
    .bind(peer_device_id)
    .fetch_one(pool)
    .await
    .context("failed to load sync peer cursor")?;

    Ok(cursor)
}

pub fn payload_hash(payload: &str) -> String {
    blake3::hash(payload.as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_support::memory_pool;

    fn sample_device(state: TrustState) -> SyncDeviceInput {
        SyncDeviceInput {
            device_id: "dev_a".to_owned(),
            display_name: "Work Mac".to_owned(),
            platform: Platform::Macos,
            public_key: "pubkey".to_owned(),
            trust_state: state,
            last_seen_at: Some(Utc::now()),
        }
    }

    #[tokio::test]
    async fn upsert_device_lists_only_trusted_peers() {
        let pool = memory_pool().await;

        upsert_device(&pool, &sample_device(TrustState::Trusted))
            .await
            .unwrap();

        let devices = list_paired_devices(&pool).await.unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "dev_a");

        revoke_device(&pool, "dev_a").await.unwrap();

        assert_eq!(count_paired_devices(&pool).await.unwrap(), 0);
        assert!(list_paired_devices(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn peer_cursor_upsert_replaces_sequences() {
        let pool = memory_pool().await;
        upsert_device(&pool, &sample_device(TrustState::Trusted))
            .await
            .unwrap();

        let first = upsert_peer_cursor(&pool, "dev_a", 3, 5).await.unwrap();
        assert_eq!(first.last_sent_seq, 3);
        assert_eq!(first.last_received_seq, 5);

        let second = upsert_peer_cursor(&pool, "dev_a", 8, 13).await.unwrap();
        assert_eq!(second.last_sent_seq, 8);
        assert_eq!(second.last_received_seq, 13);
    }

    #[tokio::test]
    async fn local_ops_allocate_monotonic_sequences_and_list_after_cursor() {
        let pool = memory_pool().await;

        let first = insert_local_op(
            &pool,
            "local",
            SyncEntityType::ClipboardItem,
            "item-a",
            SyncOpKind::Create,
            r#"{"value":"a"}"#,
        )
        .await
        .unwrap();
        let second = insert_local_op(
            &pool,
            "local",
            SyncEntityType::ClipboardItem,
            "item-b",
            SyncOpKind::Create,
            r#"{"value":"b"}"#,
        )
        .await
        .unwrap();

        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        let ops = list_ops_after(&pool, "local", 1, 10).await.unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].entity_id, "item-b");
    }

    #[tokio::test]
    async fn peer_cursor_advance_never_moves_backward() {
        let pool = memory_pool().await;
        upsert_device(&pool, &sample_device(TrustState::Trusted))
            .await
            .unwrap();

        let first = advance_peer_received_cursor(&pool, "dev_a", 8)
            .await
            .unwrap();
        let second = advance_peer_received_cursor(&pool, "dev_a", 3)
            .await
            .unwrap();
        let third = advance_peer_sent_cursor(&pool, "dev_a", 5).await.unwrap();
        let fourth = advance_peer_sent_cursor(&pool, "dev_a", 2).await.unwrap();

        assert_eq!(first.last_received_seq, 8);
        assert_eq!(second.last_received_seq, 8);
        assert_eq!(third.last_sent_seq, 5);
        assert_eq!(fourth.last_sent_seq, 5);
    }
}

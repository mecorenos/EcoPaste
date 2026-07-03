//! 多设备同步基础契约。
//!
//! 当前模块只落地同步设置、设备信任与状态查询的基础结构；网络发现、配对和传输
//! 后续在本模块内继续扩展，保持 Rust 作为同步真相源。

pub mod blobs;
pub mod device;
pub mod discovery;
pub mod engine;
pub mod pairing;
pub mod protocol;
pub mod store;
pub mod transport;

use serde::{Deserialize, Serialize};

use crate::db::models::Platform;

pub const SYNC_STATUS_UPDATED_EVENT: &str = "sync://status-updated";
pub const SYNC_DEVICES_UPDATED_EVENT: &str = "sync://devices-updated";
pub const SYNC_DISCOVERED_DEVICES_UPDATED_EVENT: &str = "sync://discovered-devices-updated";
pub const SYNC_PAIRING_REQUESTED_EVENT: &str = "sync://pairing-requested";
pub const SYNC_PAIRING_UPDATED_EVENT: &str = "sync://pairing-updated";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub enabled: bool,
    pub discoverable: bool,
    pub local_device_id: Option<String>,
    pub local_public_key: Option<String>,
    pub paired_device_count: i64,
    pub discovered_device_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredDevice {
    pub device_id: String,
    pub instance_id: String,
    pub display_name: String,
    pub platform: Platform,
    pub address: String,
    pub addresses: Vec<String>,
    pub app_version: String,
    pub features: Vec<String>,
    pub source: discovery::DiscoverySource,
    pub last_seen_at: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingDecision {
    pub session_id: String,
    pub verification_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairingSession {
    pub session_id: String,
    pub direction: pairing::PairingDirection,
    pub status: pairing::PairingSessionStatus,
    pub peer_device_id: Option<String>,
    pub peer_display_name: Option<String>,
    pub peer_platform: Option<Platform>,
    pub expires_at: String,
    pub verification_code: Option<String>,
    pub local_approved: bool,
    pub remote_approved: bool,
}

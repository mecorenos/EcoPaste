//! Versioned sync protocol messages shared by direct LAN and future relay transports.

use anyhow::anyhow;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::core::{AppError, Result};
use crate::db::models::Platform;

pub const ENVELOPE_VERSION: u16 = 1;
pub const MESSAGE_HELLO: &str = "hello";
pub const MESSAGE_PAIRING_APPROVE: &str = "pairing.approve";
pub const MESSAGE_PAIRING_REQUEST: &str = "pairing.request";
pub const MESSAGE_PAIRING_RESPONSE: &str = "pairing.response";
pub const MESSAGE_CONTROL_CLOSE: &str = "control.close";
pub const MESSAGE_SYNC_DELTA: &str = "sync.delta";
pub const MESSAGE_SYNC_ACK: &str = "sync.ack";
pub const MESSAGE_BLOB_OFFER: &str = "blob.offer";
pub const MESSAGE_BLOB_REQUEST: &str = "blob.request";
pub const MESSAGE_BLOB_CHUNK: &str = "blob.chunk";
pub const MESSAGE_BLOB_CANCEL: &str = "blob.cancel";
pub const CAPABILITY_PAIRING_V1: &str = "pairing-v1";
pub const CAPABILITY_SYNC_V1: &str = "sync-v1";
pub const CAPABILITY_BLOB_V1: &str = "blob-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolEnvelope {
    pub version: u16,
    #[serde(rename = "type")]
    pub message_type: String,
    pub message_id: String,
    pub sender_device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    pub created_at: String,
    pub payload_encoding: PayloadEncoding,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PayloadEncoding {
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HelloPayload {
    pub protocol_version: u16,
    pub app_version: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: String,
    pub capabilities: Vec<String>,
    pub highest_sync_schema: u16,
    pub transport_kind: TransportKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairingRequestPayload {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub platform: Platform,
    pub public_key: String,
    pub nonce: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairingResponsePayload {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub platform: Platform,
    pub public_key: String,
    pub nonce: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairingApprovePayload {
    pub session_id: String,
    pub device_id: String,
    pub verification_code: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TransportKind {
    DirectTcp,
    Relay,
    ServerWebSocket,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClosePayload {
    pub reason: CloseReason,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CloseReason {
    UnsupportedVersion,
    UntrustedDevice,
    InvalidMessage,
    InternalError,
    Normal,
}

impl ProtocolEnvelope {
    pub fn new_json(
        message_type: impl Into<String>,
        sender_device_id: impl Into<String>,
        payload: impl Serialize,
    ) -> Result<Self> {
        Ok(Self {
            version: ENVELOPE_VERSION,
            message_type: message_type.into(),
            message_id: Uuid::new_v4().to_string(),
            sender_device_id: sender_device_id.into(),
            stream_id: None,
            created_at: Utc::now().to_rfc3339(),
            payload_encoding: PayloadEncoding::Json,
            payload: serde_json::to_value(payload).map_err(|err| {
                AppError::Other(anyhow!("sync protocol payload is invalid: {err}"))
            })?,
        })
    }

    pub fn decode_payload<T>(&self) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        if self.version != ENVELOPE_VERSION {
            return Err(AppError::Other(anyhow!(
                "sync protocol version is not supported"
            )));
        }

        if self.payload_encoding != PayloadEncoding::Json {
            return Err(AppError::Other(anyhow!(
                "sync protocol payload encoding is not supported"
            )));
        }

        serde_json::from_value(self.payload.clone())
            .map_err(|err| AppError::Other(anyhow!("sync protocol payload is invalid: {err}")))
    }
}

impl HelloPayload {
    pub fn supports_sync_v1(&self) -> bool {
        self.protocol_version == ENVELOPE_VERSION
            && self
                .capabilities
                .iter()
                .any(|value| value == CAPABILITY_SYNC_V1)
    }
}

pub fn default_capabilities() -> Vec<String> {
    vec![
        CAPABILITY_PAIRING_V1.to_owned(),
        CAPABILITY_SYNC_V1.to_owned(),
        CAPABILITY_BLOB_V1.to_owned(),
    ]
}

pub fn close_envelope(
    sender_device_id: &str,
    reason: CloseReason,
    message: impl Into<String>,
) -> Result<ProtocolEnvelope> {
    ProtocolEnvelope::new_json(
        MESSAGE_CONTROL_CLOSE,
        sender_device_id,
        ClosePayload {
            reason,
            message: message.into(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello() -> HelloPayload {
        HelloPayload {
            protocol_version: ENVELOPE_VERSION,
            app_version: "1.0.0".to_owned(),
            device_id: "device-a".to_owned(),
            device_name: "Work Mac".to_owned(),
            public_key: "pub-a".to_owned(),
            capabilities: default_capabilities(),
            highest_sync_schema: 1,
            transport_kind: TransportKind::DirectTcp,
        }
    }

    #[test]
    fn hello_round_trips_through_envelope() {
        let envelope = ProtocolEnvelope::new_json(MESSAGE_HELLO, "device-a", hello()).unwrap();

        let decoded: HelloPayload = envelope.decode_payload().unwrap();

        assert_eq!(decoded.device_id, "device-a");
        assert!(decoded.supports_sync_v1());
    }

    #[test]
    fn pairing_request_round_trips_through_envelope() {
        let payload = PairingRequestPayload {
            session_id: "session-a".to_owned(),
            device_id: "device-a".to_owned(),
            device_name: "Work PC".to_owned(),
            platform: Platform::Windows,
            public_key: "pub-a".to_owned(),
            nonce: "nonce-a".to_owned(),
        };
        let envelope =
            ProtocolEnvelope::new_json(MESSAGE_PAIRING_REQUEST, "device-a", payload.clone())
                .unwrap();

        let decoded: PairingRequestPayload = envelope.decode_payload().unwrap();

        assert_eq!(envelope.message_type, MESSAGE_PAIRING_REQUEST);
        assert_eq!(decoded, payload);
    }

    #[test]
    fn unsupported_protocol_version_is_rejected() {
        let mut envelope = ProtocolEnvelope::new_json(MESSAGE_HELLO, "device-a", hello()).unwrap();
        envelope.version = ENVELOPE_VERSION + 1;

        assert!(envelope.decode_payload::<HelloPayload>().is_err());
    }

    #[test]
    fn close_envelope_uses_control_message_type() {
        let envelope =
            close_envelope("device-a", CloseReason::UntrustedDevice, "not paired").unwrap();

        assert_eq!(envelope.message_type, MESSAGE_CONTROL_CLOSE);
        let payload: ClosePayload = envelope.decode_payload().unwrap();
        assert_eq!(payload.reason, CloseReason::UntrustedDevice);
    }
}

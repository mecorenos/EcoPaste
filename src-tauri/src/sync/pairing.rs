//! Pairing session state machine and transcript verification.
//!
//! The LAN transport will later feed remote pairing handshakes into this module. Until
//! then, commands can create local pending sessions without committing trust.

use std::collections::HashMap;
use std::sync::RwLock;

use anyhow::anyhow;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::core::{AppError, Result};
use crate::db::models::Platform;
use crate::sync::device::LocalIdentity;
use crate::sync::store::{self, SyncDevice, SyncDeviceInput, TrustState};
use crate::sync::PairingSession;

const PAIRING_SESSION_TTL_SECONDS: i64 = 120;
const RATE_LIMIT_WINDOW_SECONDS: i64 = 60;
const MAX_PAIRING_REQUESTS_PER_WINDOW: usize = 5;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PairingDirection {
    Listening,
    Outgoing,
    Incoming,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PairingSessionStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Trusted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPeer {
    pub device_id: String,
    pub display_name: String,
    pub platform: Platform,
    pub public_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingTranscript {
    pub session_id: String,
    pub local_device_id: String,
    pub local_public_key: String,
    pub local_nonce: String,
    pub peer_device_id: String,
    pub peer_public_key: String,
    pub peer_nonce: String,
}

#[derive(Debug, Clone)]
struct PairingRecord {
    session_id: String,
    direction: PairingDirection,
    status: PairingSessionStatus,
    peer: Option<PairingPeer>,
    expires_at: DateTime<Utc>,
    verification_code: Option<String>,
    transcript_hash: Option<String>,
    peer_address: Option<String>,
    local_approved: bool,
    remote_approved: bool,
}

#[derive(Default)]
pub struct PairingState {
    sessions: RwLock<HashMap<String, PairingRecord>>,
    request_log: RwLock<HashMap<String, Vec<DateTime<Utc>>>>,
}

impl PairingState {
    pub fn start_pairing_mode(&self) -> PairingSession {
        let now = Utc::now();
        if let Some(session) = self.active_listening_session(now) {
            return session;
        }

        let record = PairingRecord {
            session_id: Uuid::new_v4().to_string(),
            direction: PairingDirection::Listening,
            status: PairingSessionStatus::Pending,
            peer: None,
            expires_at: now + session_ttl(),
            verification_code: None,
            transcript_hash: None,
            peer_address: None,
            local_approved: false,
            remote_approved: false,
        };

        self.insert_record(record, now)
    }

    pub fn request_pairing(
        &self,
        peer: PairingPeer,
        local: &LocalIdentity,
    ) -> Result<PairingSession> {
        let now = Utc::now();
        self.check_rate_limit(&peer.device_id, now)?;
        let session_id = Uuid::new_v4().to_string();
        let local_nonce = Uuid::new_v4().to_string();
        let peer_nonce = Uuid::new_v4().to_string();
        let transcript = peer
            .public_key
            .as_ref()
            .map(|public_key| PairingTranscript {
                session_id: session_id.clone(),
                local_device_id: local.device_id.clone(),
                local_public_key: local.public_key.clone(),
                local_nonce,
                peer_device_id: peer.device_id.clone(),
                peer_public_key: public_key.clone(),
                peer_nonce,
            });
        let transcript_hash = transcript.as_ref().map(transcript_hash);
        let verification_code = transcript_hash.as_deref().map(verification_code_from_hash);
        let record = PairingRecord {
            session_id,
            direction: PairingDirection::Outgoing,
            status: PairingSessionStatus::Pending,
            peer: Some(peer),
            expires_at: now + session_ttl(),
            verification_code,
            transcript_hash,
            peer_address: None,
            local_approved: false,
            remote_approved: false,
        };

        Ok(self.insert_record(record, now))
    }

    pub fn create_protocol_session(
        &self,
        peer: PairingPeer,
        local: &LocalIdentity,
        local_nonce: String,
        peer_nonce: String,
    ) -> Result<PairingSession> {
        self.create_protocol_session_with_direction(
            PairingDirection::Incoming,
            peer,
            local,
            Uuid::new_v4().to_string(),
            local_nonce,
            peer_nonce,
        )
    }

    pub fn create_incoming_protocol_session(
        &self,
        peer: PairingPeer,
        local: &LocalIdentity,
        session_id: String,
        local_nonce: String,
        peer_nonce: String,
    ) -> Result<PairingSession> {
        self.create_protocol_session_with_direction(
            PairingDirection::Incoming,
            peer,
            local,
            session_id,
            local_nonce,
            peer_nonce,
        )
    }

    pub fn create_outgoing_protocol_session(
        &self,
        peer: PairingPeer,
        local: &LocalIdentity,
        session_id: String,
        local_nonce: String,
        peer_nonce: String,
    ) -> Result<PairingSession> {
        self.create_protocol_session_with_direction(
            PairingDirection::Outgoing,
            peer,
            local,
            session_id,
            local_nonce,
            peer_nonce,
        )
    }

    fn create_protocol_session_with_direction(
        &self,
        direction: PairingDirection,
        peer: PairingPeer,
        local: &LocalIdentity,
        session_id: String,
        local_nonce: String,
        peer_nonce: String,
    ) -> Result<PairingSession> {
        let peer_public_key = peer
            .public_key
            .clone()
            .ok_or_else(|| AppError::Other(anyhow!("peer public key is required")))?;
        let now = Utc::now();
        self.check_rate_limit(&peer.device_id, now)?;
        let transcript = PairingTranscript {
            session_id: session_id.clone(),
            local_device_id: local.device_id.clone(),
            local_public_key: local.public_key.clone(),
            local_nonce,
            peer_device_id: peer.device_id.clone(),
            peer_public_key,
            peer_nonce,
        };
        let transcript_hash = transcript_hash(&transcript);
        let verification_code = verification_code_from_hash(&transcript_hash);
        let record = PairingRecord {
            session_id,
            direction,
            status: PairingSessionStatus::Pending,
            peer: Some(peer),
            expires_at: now + session_ttl(),
            verification_code: Some(verification_code),
            transcript_hash: Some(transcript_hash),
            peer_address: None,
            local_approved: false,
            remote_approved: false,
        };

        Ok(self.insert_record(record, now))
    }

    pub fn approve(
        &self,
        session_id: &str,
        verification_code: Option<&str>,
    ) -> Result<PairingSession> {
        self.update_record(session_id, |record, now| {
            ensure_approvable(record, now)?;
            if let Some(expected) = verification_code {
                let actual = record.verification_code.as_deref().ok_or_else(|| {
                    AppError::Other(anyhow!("pairing verification code is not ready"))
                })?;
                if actual != expected.trim() {
                    return Err(AppError::Other(anyhow!(
                        "pairing verification code does not match"
                    )));
                }
            }

            record.local_approved = true;
            record.status = PairingSessionStatus::Approved;
            Ok(())
        })
    }

    pub fn mark_remote_approved(
        &self,
        session_id: &str,
        peer_device_id: &str,
        verification_code: Option<&str>,
    ) -> Result<PairingSession> {
        self.update_record(session_id, |record, now| {
            ensure_approvable(record, now)?;
            let peer = record
                .peer
                .as_ref()
                .ok_or_else(|| AppError::Other(anyhow!("pairing peer is required")))?;
            if peer.device_id != peer_device_id {
                return Err(AppError::Other(anyhow!(
                    "pairing approval does not match this session"
                )));
            }

            if let Some(received_code) = verification_code {
                let actual = record.verification_code.as_deref().ok_or_else(|| {
                    AppError::Other(anyhow!("pairing verification code is not ready"))
                })?;
                if actual != received_code.trim() {
                    return Err(AppError::Other(anyhow!(
                        "pairing verification code does not match"
                    )));
                }
            }

            record.remote_approved = true;
            if record.local_approved {
                record.status = PairingSessionStatus::Approved;
            }
            Ok(())
        })
    }

    pub fn get_session(&self, session_id: &str) -> Result<PairingSession> {
        let now = Utc::now();
        let mut sessions = self.sessions.write().expect("pairing sessions poisoned");
        let record = sessions
            .get_mut(session_id)
            .ok_or_else(|| AppError::Other(anyhow!("pairing session was not found")))?;
        expire_if_needed(record, now);
        Ok(record_to_session(record, now))
    }

    pub fn set_peer_address(&self, session_id: &str, address: String) -> Result<()> {
        self.update_record(session_id, |record, _now| {
            record.peer_address = Some(address);
            Ok(())
        })?;
        Ok(())
    }

    pub fn peer_address(&self, session_id: &str) -> Result<Option<String>> {
        let sessions = self.sessions.read().expect("pairing sessions poisoned");
        let record = sessions
            .get(session_id)
            .ok_or_else(|| AppError::Other(anyhow!("pairing session was not found")))?;
        Ok(record.peer_address.clone())
    }

    pub fn reject(&self, session_id: &str) -> Result<PairingSession> {
        self.update_record(session_id, |record, _now| {
            if matches!(
                record.status,
                PairingSessionStatus::Rejected | PairingSessionStatus::Trusted
            ) {
                return Err(AppError::Other(anyhow!(
                    "pairing session is already closed"
                )));
            }

            record.status = PairingSessionStatus::Rejected;
            Ok(())
        })
    }

    pub async fn commit_trust_if_ready(
        &self,
        pool: &SqlitePool,
        session_id: &str,
    ) -> Result<Option<SyncDevice>> {
        let input = {
            let mut sessions = self.sessions.write().expect("pairing sessions poisoned");
            let record = sessions
                .get_mut(session_id)
                .ok_or_else(|| AppError::Other(anyhow!("pairing session was not found")))?;
            expire_if_needed(record, Utc::now());
            if record.status == PairingSessionStatus::Expired {
                return Err(AppError::Other(anyhow!("pairing session has expired")));
            }

            if record.status == PairingSessionStatus::Trusted {
                return Ok(None);
            }

            if !record.local_approved || !record.remote_approved {
                return Ok(None);
            }

            let peer = record
                .peer
                .as_ref()
                .ok_or_else(|| AppError::Other(anyhow!("pairing peer is required")))?;
            let public_key = peer
                .public_key
                .clone()
                .ok_or_else(|| AppError::Other(anyhow!("peer public key is required")))?;
            if record.transcript_hash.is_none() || record.verification_code.is_none() {
                return Err(AppError::Other(anyhow!(
                    "pairing transcript is not authenticated"
                )));
            }

            record.status = PairingSessionStatus::Trusted;
            SyncDeviceInput {
                device_id: peer.device_id.clone(),
                display_name: peer.display_name.clone(),
                platform: peer.platform,
                public_key,
                trust_state: TrustState::Trusted,
                last_seen_at: Some(Utc::now()),
            }
        };

        let device = store::upsert_device(pool, &input).await?;
        store::upsert_peer_cursor(pool, &input.device_id, 0, 0).await?;
        Ok(Some(device))
    }

    pub fn prune_expired(&self) {
        let now = Utc::now();
        self.sessions
            .write()
            .expect("pairing sessions poisoned")
            .values_mut()
            .for_each(|record| expire_if_needed(record, now));
    }

    fn insert_record(&self, record: PairingRecord, now: DateTime<Utc>) -> PairingSession {
        let session = record_to_session(&record, now);
        self.sessions
            .write()
            .expect("pairing sessions poisoned")
            .insert(record.session_id.clone(), record);
        session
    }

    fn active_listening_session(&self, now: DateTime<Utc>) -> Option<PairingSession> {
        let mut sessions = self.sessions.write().expect("pairing sessions poisoned");
        for record in sessions.values_mut() {
            expire_if_needed(record, now);
            if record.direction == PairingDirection::Listening
                && matches!(
                    record.status,
                    PairingSessionStatus::Pending | PairingSessionStatus::Approved
                )
            {
                return Some(record_to_session(record, now));
            }
        }

        None
    }

    fn update_record(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut PairingRecord, DateTime<Utc>) -> Result<()>,
    ) -> Result<PairingSession> {
        let now = Utc::now();
        let mut sessions = self.sessions.write().expect("pairing sessions poisoned");
        let record = sessions
            .get_mut(session_id)
            .ok_or_else(|| AppError::Other(anyhow!("pairing session was not found")))?;
        update(record, now)?;
        Ok(record_to_session(record, now))
    }

    fn check_rate_limit(&self, device_id: &str, now: DateTime<Utc>) -> Result<()> {
        let mut request_log = self
            .request_log
            .write()
            .expect("pairing request log poisoned");
        let requests = request_log.entry(device_id.to_owned()).or_default();
        let cutoff = now - Duration::seconds(RATE_LIMIT_WINDOW_SECONDS);
        requests.retain(|value| *value >= cutoff);
        if requests.len() >= MAX_PAIRING_REQUESTS_PER_WINDOW {
            return Err(AppError::Other(anyhow!(
                "too many pairing requests for this device"
            )));
        }

        requests.push(now);
        Ok(())
    }
}

pub fn transcript_hash(transcript: &PairingTranscript) -> String {
    let mut participants = [
        (
            transcript.local_device_id.as_str(),
            transcript.local_public_key.as_str(),
            transcript.local_nonce.as_str(),
        ),
        (
            transcript.peer_device_id.as_str(),
            transcript.peer_public_key.as_str(),
            transcript.peer_nonce.as_str(),
        ),
    ];
    participants.sort_by(|left, right| left.0.cmp(right.0));

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ecopaste-pairing-transcript-v1");
    hash_field(&mut hasher, &transcript.session_id);
    for (device_id, public_key, nonce) in participants {
        hash_field(&mut hasher, device_id);
        hash_field(&mut hasher, public_key);
        hash_field(&mut hasher, nonce);
    }
    hasher.finalize().to_hex().to_string()
}

pub fn verification_code_from_transcript(transcript: &PairingTranscript) -> String {
    verification_code_from_hash(&transcript_hash(transcript))
}

fn verification_code_from_hash(hash: &str) -> String {
    let digest = blake3::hash(hash.as_bytes());
    let bytes = digest.as_bytes();
    let value = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
    format!("{value:06}")
}

fn hash_field(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u64).to_be_bytes());
    hasher.update(value.as_bytes());
}

fn record_to_session(record: &PairingRecord, now: DateTime<Utc>) -> PairingSession {
    let mut status = record.status;
    if (status == PairingSessionStatus::Pending || status == PairingSessionStatus::Approved)
        && record.expires_at <= now
    {
        status = PairingSessionStatus::Expired;
    }

    PairingSession {
        session_id: record.session_id.clone(),
        direction: record.direction,
        status,
        peer_device_id: record.peer.as_ref().map(|peer| peer.device_id.clone()),
        peer_display_name: record.peer.as_ref().map(|peer| peer.display_name.clone()),
        peer_platform: record.peer.as_ref().map(|peer| peer.platform),
        expires_at: record.expires_at.to_rfc3339(),
        verification_code: record.verification_code.clone(),
        local_approved: record.local_approved,
        remote_approved: record.remote_approved,
    }
}

fn ensure_approvable(record: &mut PairingRecord, now: DateTime<Utc>) -> Result<()> {
    expire_if_needed(record, now);
    match record.status {
        PairingSessionStatus::Pending | PairingSessionStatus::Approved => Ok(()),
        PairingSessionStatus::Expired => {
            Err(AppError::Other(anyhow!("pairing session has expired")))
        }
        PairingSessionStatus::Rejected | PairingSessionStatus::Trusted => Err(AppError::Other(
            anyhow!("pairing session is already closed"),
        )),
    }
}

fn expire_if_needed(record: &mut PairingRecord, now: DateTime<Utc>) {
    if matches!(
        record.status,
        PairingSessionStatus::Pending | PairingSessionStatus::Approved
    ) && record.expires_at <= now
    {
        record.status = PairingSessionStatus::Expired;
    }
}

fn session_ttl() -> Duration {
    Duration::seconds(PAIRING_SESSION_TTL_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_support::memory_pool;

    fn local_identity() -> LocalIdentity {
        LocalIdentity {
            device_id: "device-a".to_owned(),
            public_key: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_owned(),
            algorithm: "ed25519".to_owned(),
            created_at: Utc::now(),
        }
    }

    fn peer(public_key: Option<&str>) -> PairingPeer {
        PairingPeer {
            device_id: "device-b".to_owned(),
            display_name: "Work Mac".to_owned(),
            platform: Platform::Macos,
            public_key: public_key.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn transcript_verification_code_is_stable_and_six_digits() {
        let transcript = PairingTranscript {
            session_id: "session-a".to_owned(),
            local_device_id: "device-a".to_owned(),
            local_public_key: "pub-a".to_owned(),
            local_nonce: "nonce-a".to_owned(),
            peer_device_id: "device-b".to_owned(),
            peer_public_key: "pub-b".to_owned(),
            peer_nonce: "nonce-b".to_owned(),
        };

        let first = verification_code_from_transcript(&transcript);
        let second = verification_code_from_transcript(&transcript);

        assert_eq!(first, second);
        assert_eq!(first.len(), 6);
        assert!(first.chars().all(|value| value.is_ascii_digit()));
    }

    #[test]
    fn transcript_verification_code_is_symmetric_for_both_devices() {
        let local_view = PairingTranscript {
            session_id: "session-a".to_owned(),
            local_device_id: "device-a".to_owned(),
            local_public_key: "pub-a".to_owned(),
            local_nonce: "nonce-a".to_owned(),
            peer_device_id: "device-b".to_owned(),
            peer_public_key: "pub-b".to_owned(),
            peer_nonce: "nonce-b".to_owned(),
        };
        let peer_view = PairingTranscript {
            session_id: "session-a".to_owned(),
            local_device_id: "device-b".to_owned(),
            local_public_key: "pub-b".to_owned(),
            local_nonce: "nonce-b".to_owned(),
            peer_device_id: "device-a".to_owned(),
            peer_public_key: "pub-a".to_owned(),
            peer_nonce: "nonce-a".to_owned(),
        };

        assert_eq!(
            verification_code_from_transcript(&local_view),
            verification_code_from_transcript(&peer_view)
        );
    }

    #[test]
    fn transcript_mismatch_changes_verification_code() {
        let mut transcript = PairingTranscript {
            session_id: "session-a".to_owned(),
            local_device_id: "device-a".to_owned(),
            local_public_key: "pub-a".to_owned(),
            local_nonce: "nonce-a".to_owned(),
            peer_device_id: "device-b".to_owned(),
            peer_public_key: "pub-b".to_owned(),
            peer_nonce: "nonce-b".to_owned(),
        };
        let first = verification_code_from_transcript(&transcript);

        transcript.peer_public_key = "pub-c".to_owned();

        assert_ne!(first, verification_code_from_transcript(&transcript));
    }

    #[test]
    fn request_without_peer_public_key_waits_for_transcript() {
        let state = PairingState::default();
        let session = state
            .request_pairing(peer(None), &local_identity())
            .unwrap();

        assert_eq!(session.status, PairingSessionStatus::Pending);
        assert_eq!(session.direction, PairingDirection::Outgoing);
        assert!(session.verification_code.is_none());
    }

    #[test]
    fn duplicate_requests_are_rate_limited() {
        let state = PairingState::default();
        for _ in 0..MAX_PAIRING_REQUESTS_PER_WINDOW {
            state
                .request_pairing(peer(None), &local_identity())
                .unwrap();
        }

        assert!(state
            .request_pairing(peer(None), &local_identity())
            .is_err());
    }

    #[test]
    fn reject_closes_session() {
        let state = PairingState::default();
        let session = state.start_pairing_mode();

        let rejected = state.reject(&session.session_id).unwrap();

        assert_eq!(rejected.status, PairingSessionStatus::Rejected);
        assert!(state.approve(&session.session_id, None).is_err());
    }

    #[test]
    fn pairing_mode_reuses_active_listening_session() {
        let state = PairingState::default();
        let first = state.start_pairing_mode();
        let second = state.start_pairing_mode();

        assert_eq!(first.session_id, second.session_id);
        assert_eq!(second.direction, PairingDirection::Listening);
        assert_eq!(second.status, PairingSessionStatus::Pending);
    }

    #[test]
    fn expired_session_cannot_be_approved() {
        let state = PairingState::default();
        let session = state.start_pairing_mode();
        {
            let mut sessions = state.sessions.write().unwrap();
            sessions.get_mut(&session.session_id).unwrap().expires_at =
                Utc::now() - Duration::seconds(1);
        }

        state.prune_expired();

        assert!(state.approve(&session.session_id, None).is_err());
    }

    #[tokio::test]
    async fn trust_commits_only_after_both_sides_approve() {
        let pool = memory_pool().await;
        let state = PairingState::default();
        let session = state
            .create_protocol_session(
                peer(Some(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                )),
                &local_identity(),
                "nonce-a".to_owned(),
                "nonce-b".to_owned(),
            )
            .unwrap();

        state
            .approve(&session.session_id, session.verification_code.as_deref())
            .unwrap();
        assert!(state
            .commit_trust_if_ready(&pool, &session.session_id)
            .await
            .unwrap()
            .is_none());

        state
            .mark_remote_approved(
                &session.session_id,
                "device-b",
                session.verification_code.as_deref(),
            )
            .unwrap();
        let device = state
            .commit_trust_if_ready(&pool, &session.session_id)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(device.device_id, "device-b");
        assert_eq!(device.trust_state, TrustState::Trusted);
        assert_eq!(store::count_paired_devices(&pool).await.unwrap(), 1);
    }
}

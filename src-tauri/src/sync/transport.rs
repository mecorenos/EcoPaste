//! Direct TCP transport for the sync protocol envelope.
//!
//! This layer performs trusted-device admission before later sync phases exchange
//! clipboard data. Payload encryption is intentionally kept above the byte transport
//! boundary so future relay/server streams can carry the same envelope protocol.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{anyhow, Context};
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};

use crate::core::{AppError, Result};
use crate::db::models::Platform;
use crate::db::DatabaseState;
use crate::settings::SyncSettings;
use crate::sync::device::{IdentityStore, LocalIdentity};
use crate::sync::discovery::{PeerAddress, DEFAULT_DIRECT_TCP_PORT};
use crate::sync::pairing::{PairingPeer, PairingState};
use crate::sync::protocol::{
    close_envelope, default_capabilities, CloseReason, HelloPayload, PairingApprovePayload,
    PairingRequestPayload, PairingResponsePayload, ProtocolEnvelope, TransportKind,
    ENVELOPE_VERSION, MESSAGE_CONTROL_CLOSE, MESSAGE_HELLO, MESSAGE_PAIRING_APPROVE,
    MESSAGE_PAIRING_REQUEST, MESSAGE_PAIRING_RESPONSE,
};
use crate::sync::store::{self, TrustState};
use crate::sync::{
    PairingSession, SYNC_DEVICES_UPDATED_EVENT, SYNC_PAIRING_REQUESTED_EVENT,
    SYNC_PAIRING_UPDATED_EVENT,
};

const FRAME_LIMIT_BYTES: usize = 1024 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct TransportRuntime {
    runner: Mutex<Option<TransportRunner>>,
}

struct TransportRunner {
    local_device_id: String,
    shutdown: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandshakeResult {
    pub remote_device_id: String,
    pub remote_app_version: String,
    pub negotiated_version: u16,
    pub capabilities: Vec<String>,
}

pub struct PairingExchange {
    pub session_id: String,
    pub local_nonce: String,
    pub peer_nonce: String,
    pub peer: PairingPeer,
}

impl TransportRuntime {
    pub async fn sync_with_settings(&self, app: &AppHandle, settings: &SyncSettings) {
        if !settings.enabled {
            self.stop();
            return;
        }

        let identity = match IdentityStore::new(app).and_then(|store| store.load_or_create()) {
            Ok(identity) => identity,
            Err(err) => {
                log::warn!("sync transport identity is unavailable: {err:?}");
                return;
            }
        };
        let pool = app.state::<DatabaseState>().pool().await;
        let device_name = normalized_device_name(&settings.device_name);

        let mut runner = self.runner.lock().expect("sync transport poisoned");
        if runner
            .as_ref()
            .map(|value| value.local_device_id == identity.device_id)
            .unwrap_or(false)
        {
            return;
        }

        stop_runner(runner.take());
        match spawn_listener(app.clone(), pool, identity, device_name) {
            Ok(next) => {
                *runner = Some(next);
            }
            Err(err) => {
                log::warn!("start direct TCP sync transport failed: {err:?}");
            }
        }
    }

    pub fn stop(&self) {
        let runner = self.runner.lock().expect("sync transport poisoned").take();
        stop_runner(runner);
    }
}

pub fn connect_and_hello(
    address: &PeerAddress,
    local: &LocalIdentity,
    device_name: &str,
) -> Result<HandshakeResult> {
    let socket_addr = peer_socket_addr(address)?;
    let mut stream = TcpStream::connect_timeout(&socket_addr, SOCKET_TIMEOUT)
        .with_context(|| format!("failed to connect to sync peer {socket_addr}"))?;
    configure_stream(&stream)?;

    let hello = local_hello(local, device_name);
    write_envelope(
        &mut stream,
        &ProtocolEnvelope::new_json(MESSAGE_HELLO, &local.device_id, hello)?,
    )?;
    let response = read_envelope(&mut stream)?;
    match response.message_type.as_str() {
        MESSAGE_HELLO => {
            let remote: HelloPayload = response.decode_payload()?;
            if !remote.supports_sync_v1() {
                return Err(AppError::Other(anyhow!(
                    "sync peer protocol version is not supported"
                )));
            }

            Ok(HandshakeResult {
                remote_device_id: remote.device_id,
                remote_app_version: remote.app_version,
                negotiated_version: ENVELOPE_VERSION,
                capabilities: remote.capabilities,
            })
        }
        MESSAGE_CONTROL_CLOSE => {
            let close: crate::sync::protocol::ClosePayload = response.decode_payload()?;
            Err(AppError::Other(anyhow!(close.message)))
        }
        _ => Err(AppError::Other(anyhow!(
            "sync peer returned an unsupported message"
        ))),
    }
}

pub fn request_pairing(
    address: &PeerAddress,
    local: &LocalIdentity,
    device_name: &str,
) -> Result<PairingExchange> {
    let socket_addr = peer_socket_addr(address)?;
    let mut stream = TcpStream::connect_timeout(&socket_addr, SOCKET_TIMEOUT)
        .with_context(|| format!("failed to connect to sync peer {socket_addr}"))?;
    configure_stream(&stream)?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let local_nonce = uuid::Uuid::new_v4().to_string();
    write_envelope(
        &mut stream,
        &ProtocolEnvelope::new_json(
            MESSAGE_PAIRING_REQUEST,
            &local.device_id,
            PairingRequestPayload {
                session_id: session_id.clone(),
                device_id: local.device_id.clone(),
                device_name: normalized_device_name(device_name),
                platform: current_platform(),
                public_key: local.public_key.clone(),
                nonce: local_nonce.clone(),
            },
        )?,
    )?;

    let response = read_envelope(&mut stream)?;
    match response.message_type.as_str() {
        MESSAGE_PAIRING_RESPONSE => {
            let payload: PairingResponsePayload = response.decode_payload()?;
            if payload.session_id != session_id {
                return Err(AppError::Other(anyhow!(
                    "pairing response does not match the request"
                )));
            }

            Ok(PairingExchange {
                session_id,
                local_nonce,
                peer_nonce: payload.nonce,
                peer: PairingPeer {
                    device_id: payload.device_id,
                    display_name: payload.device_name,
                    platform: payload.platform,
                    public_key: Some(payload.public_key),
                },
            })
        }
        MESSAGE_CONTROL_CLOSE => {
            let close: crate::sync::protocol::ClosePayload = response.decode_payload()?;
            Err(AppError::Other(anyhow!(close.message)))
        }
        _ => Err(AppError::Other(anyhow!(
            "sync peer returned an unsupported pairing response"
        ))),
    }
}

pub fn send_pairing_approval(
    address: &PeerAddress,
    local: &LocalIdentity,
    session: &PairingSession,
) -> Result<()> {
    let socket_addr = peer_socket_addr(address)?;
    let mut stream = TcpStream::connect_timeout(&socket_addr, SOCKET_TIMEOUT)
        .with_context(|| format!("failed to connect to sync peer {socket_addr}"))?;
    configure_stream(&stream)?;
    write_envelope(
        &mut stream,
        &ProtocolEnvelope::new_json(
            MESSAGE_PAIRING_APPROVE,
            &local.device_id,
            PairingApprovePayload {
                session_id: session.session_id.clone(),
                device_id: local.device_id.clone(),
                verification_code: session.verification_code.clone(),
            },
        )?,
    )?;

    Ok(())
}

fn spawn_listener(
    app: AppHandle,
    pool: SqlitePool,
    local: LocalIdentity,
    device_name: String,
) -> Result<TransportRunner> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, DEFAULT_DIRECT_TCP_PORT))
        .context("failed to bind direct TCP sync listener")?;
    listener
        .set_nonblocking(true)
        .context("failed to configure direct TCP sync listener")?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let local_device_id = local.device_id.clone();
    let thread = thread::Builder::new()
        .name("ecopaste-sync-transport".to_owned())
        .spawn(move || run_listener(app, listener, pool, local, device_name, thread_shutdown))
        .context("failed to spawn direct TCP sync listener")?;

    Ok(TransportRunner {
        local_device_id,
        shutdown,
        thread,
    })
}

fn run_listener(
    app: AppHandle,
    listener: TcpListener,
    pool: SqlitePool,
    local: LocalIdentity,
    device_name: String,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, remote_addr)) => {
                let pool = pool.clone();
                let app = app.clone();
                let local = local.clone();
                let device_name = device_name.clone();
                thread::spawn(move || {
                    if let Err(err) = handle_incoming_transport_stream(
                        &app,
                        stream,
                        remote_addr,
                        &pool,
                        &local,
                        &device_name,
                    ) {
                        log::debug!("direct TCP sync handshake failed: {err:?}");
                    }
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                log::debug!("accept direct TCP sync connection failed: {err:?}");
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

fn handle_incoming_transport_stream(
    app: &AppHandle,
    mut stream: TcpStream,
    remote_addr: SocketAddr,
    pool: &SqlitePool,
    local: &LocalIdentity,
    device_name: &str,
) -> Result<()> {
    configure_stream(&stream)?;
    let envelope = read_envelope(&mut stream)?;
    match envelope.message_type.as_str() {
        MESSAGE_HELLO => {
            handle_incoming_hello_envelope(
                &mut stream,
                envelope,
                |hello| block_on_trust_check(pool, hello),
                local,
                device_name,
            )?;
        }
        MESSAGE_PAIRING_REQUEST => {
            handle_pairing_request(app, &mut stream, remote_addr, envelope, local, device_name)?;
        }
        MESSAGE_PAIRING_APPROVE => {
            handle_pairing_approval(app, envelope, pool)?;
        }
        _ => {
            write_close(
                &mut stream,
                &local.device_id,
                CloseReason::InvalidMessage,
                "sync peer sent an unsupported message",
            )?;
            return Err(AppError::Other(anyhow!(
                "sync peer sent an unsupported message"
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
fn handle_incoming_stream(
    mut stream: TcpStream,
    local: &LocalIdentity,
    device_name: &str,
    is_trusted: impl Fn(&HelloPayload) -> Result<bool>,
) -> Result<HandshakeResult> {
    configure_stream(&stream)?;
    let envelope = read_envelope(&mut stream)?;
    handle_incoming_hello_envelope(&mut stream, envelope, is_trusted, local, device_name)
}

fn handle_incoming_hello_envelope(
    stream: &mut TcpStream,
    envelope: ProtocolEnvelope,
    is_trusted: impl Fn(&HelloPayload) -> Result<bool>,
    local: &LocalIdentity,
    device_name: &str,
) -> Result<HandshakeResult> {
    if envelope.message_type != MESSAGE_HELLO {
        write_close(
            stream,
            &local.device_id,
            CloseReason::InvalidMessage,
            "sync peer must start with hello",
        )?;
        return Err(AppError::Other(anyhow!("sync peer did not send hello")));
    }

    let remote: HelloPayload = envelope.decode_payload()?;
    if !remote.supports_sync_v1() {
        write_close(
            stream,
            &local.device_id,
            CloseReason::UnsupportedVersion,
            "sync protocol version is not supported",
        )?;
        return Err(AppError::Other(anyhow!(
            "sync peer protocol version is not supported"
        )));
    }

    if !is_trusted(&remote)? {
        write_close(
            stream,
            &local.device_id,
            CloseReason::UntrustedDevice,
            "sync peer is not paired",
        )?;
        return Err(AppError::Other(anyhow!("sync peer is not paired")));
    }

    let local_hello = local_hello(local, device_name);
    write_envelope(
        stream,
        &ProtocolEnvelope::new_json(MESSAGE_HELLO, &local.device_id, local_hello)?,
    )?;

    Ok(HandshakeResult {
        remote_device_id: remote.device_id,
        remote_app_version: remote.app_version,
        negotiated_version: ENVELOPE_VERSION,
        capabilities: remote.capabilities,
    })
}

fn handle_pairing_request(
    app: &AppHandle,
    stream: &mut TcpStream,
    remote_addr: SocketAddr,
    envelope: ProtocolEnvelope,
    local: &LocalIdentity,
    device_name: &str,
) -> Result<()> {
    let request: PairingRequestPayload = envelope.decode_payload()?;
    let peer = PairingPeer {
        device_id: request.device_id,
        display_name: request.device_name,
        platform: request.platform,
        public_key: Some(request.public_key),
    };
    let local_nonce = uuid::Uuid::new_v4().to_string();
    let session = app
        .state::<PairingState>()
        .create_incoming_protocol_session(
            peer,
            local,
            request.session_id.clone(),
            local_nonce.clone(),
            request.nonce,
        )?;
    app.state::<PairingState>().set_peer_address(
        &session.session_id,
        PeerAddress::DirectTcp {
            host: remote_addr.ip().to_string(),
            port: DEFAULT_DIRECT_TCP_PORT,
        }
        .to_string(),
    )?;
    emit_pairing_requested(app, &session);
    write_envelope(
        stream,
        &ProtocolEnvelope::new_json(
            MESSAGE_PAIRING_RESPONSE,
            &local.device_id,
            PairingResponsePayload {
                session_id: request.session_id,
                device_id: local.device_id.clone(),
                device_name: normalized_device_name(device_name),
                platform: current_platform(),
                public_key: local.public_key.clone(),
                nonce: local_nonce,
            },
        )?,
    )
}

fn handle_pairing_approval(
    app: &AppHandle,
    envelope: ProtocolEnvelope,
    pool: &SqlitePool,
) -> Result<()> {
    let approval: PairingApprovePayload = envelope.decode_payload()?;
    let state = app.state::<PairingState>();
    state.mark_remote_approved(
        &approval.session_id,
        &approval.device_id,
        approval.verification_code.as_deref(),
    )?;
    if block_on_pairing_commit(&state, pool, &approval.session_id)?.is_some() {
        emit_sync_devices_updated(app);
    }

    let session = state.get_session(&approval.session_id)?;
    emit_pairing_updated(app, &session);
    Ok(())
}

async fn is_trusted_peer(pool: &SqlitePool, hello: &HelloPayload) -> Result<bool> {
    let Some(device) = store::find_device(pool, &hello.device_id).await? else {
        return Ok(false);
    };

    Ok(device.trust_state == TrustState::Trusted && device.public_key == hello.public_key)
}

fn block_on_trust_check(pool: &SqlitePool, hello: &HelloPayload) -> Result<bool> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create sync transport trust-check runtime")?
        .block_on(is_trusted_peer(pool, hello))
}

fn block_on_pairing_commit(
    state: &PairingState,
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<store::SyncDevice>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create sync pairing commit runtime")?
        .block_on(state.commit_trust_if_ready(pool, session_id))
}

fn emit_pairing_requested(app: &AppHandle, session: &PairingSession) {
    if let Err(err) = app.emit(SYNC_PAIRING_REQUESTED_EVENT, session) {
        log::warn!("emit sync pairing request failed: {err}");
    }
}

fn emit_pairing_updated(app: &AppHandle, session: &PairingSession) {
    if let Err(err) = app.emit(SYNC_PAIRING_UPDATED_EVENT, session) {
        log::warn!("emit sync pairing update failed: {err}");
    }
}

fn emit_sync_devices_updated(app: &AppHandle) {
    if let Err(err) = app.emit(SYNC_DEVICES_UPDATED_EVENT, ()) {
        log::warn!("emit sync devices update failed: {err}");
    }
}

fn read_envelope(stream: &mut TcpStream) -> Result<ProtocolEnvelope> {
    let mut len = [0_u8; 4];
    stream
        .read_exact(&mut len)
        .context("failed to read sync frame length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > FRAME_LIMIT_BYTES {
        return Err(AppError::Other(anyhow!("sync frame size is invalid")));
    }

    let mut bytes = vec![0_u8; len];
    stream
        .read_exact(&mut bytes)
        .context("failed to read sync frame payload")?;
    serde_json::from_slice(&bytes)
        .map_err(|err| AppError::Other(anyhow!("sync frame is invalid: {err}")))
}

fn write_envelope(stream: &mut TcpStream, envelope: &ProtocolEnvelope) -> Result<()> {
    let bytes = serde_json::to_vec(envelope)
        .map_err(|err| AppError::Other(anyhow!("sync frame is invalid: {err}")))?;
    if bytes.len() > FRAME_LIMIT_BYTES {
        return Err(AppError::Other(anyhow!("sync frame is too large")));
    }

    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .context("failed to write sync frame length")?;
    stream
        .write_all(&bytes)
        .context("failed to write sync frame payload")?;
    stream.flush().context("failed to flush sync frame")?;
    Ok(())
}

fn write_close(
    stream: &mut TcpStream,
    sender_device_id: &str,
    reason: CloseReason,
    message: &str,
) -> Result<()> {
    write_envelope(stream, &close_envelope(sender_device_id, reason, message)?)
}

fn local_hello(local: &LocalIdentity, device_name: &str) -> HelloPayload {
    HelloPayload {
        protocol_version: ENVELOPE_VERSION,
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        device_id: local.device_id.clone(),
        device_name: normalized_device_name(device_name),
        public_key: local.public_key.clone(),
        capabilities: default_capabilities(),
        highest_sync_schema: 1,
        transport_kind: TransportKind::DirectTcp,
    }
}

fn configure_stream(stream: &TcpStream) -> Result<()> {
    stream
        .set_nonblocking(false)
        .context("failed to configure sync stream blocking mode")?;
    stream
        .set_read_timeout(Some(SOCKET_TIMEOUT))
        .context("failed to configure sync stream read timeout")?;
    stream
        .set_write_timeout(Some(SOCKET_TIMEOUT))
        .context("failed to configure sync stream write timeout")?;
    Ok(())
}

fn peer_socket_addr(address: &PeerAddress) -> Result<SocketAddr> {
    match address {
        PeerAddress::DirectTcp { host, port } => (host.as_str(), *port)
            .to_socket_addrs()
            .map_err(|_| AppError::Other(anyhow!("sync peer address is invalid")))?
            .next()
            .ok_or_else(|| AppError::Other(anyhow!("sync peer address is invalid"))),
    }
}

fn stop_runner(runner: Option<TransportRunner>) {
    let Some(runner) = runner else {
        return;
    };

    runner.shutdown.store(true, Ordering::Relaxed);
    if let Err(err) = runner.thread.join() {
        log::warn!("join direct TCP sync listener failed: {err:?}");
    }
}

fn normalized_device_name(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }

    "EcoPaste Device".to_owned()
}

#[cfg(target_os = "macos")]
fn current_platform() -> Platform {
    Platform::Macos
}

#[cfg(target_os = "windows")]
fn current_platform() -> Platform {
    Platform::Windows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::Platform;
    use crate::db::test_support::memory_pool;
    use crate::sync::store::{SyncDeviceInput, TrustState};
    use chrono::Utc;

    fn local_identity() -> LocalIdentity {
        LocalIdentity {
            device_id: "device-a".to_owned(),
            public_key: "pub-a".to_owned(),
            algorithm: "ed25519".to_owned(),
            created_at: Utc::now(),
        }
    }

    fn remote_identity() -> LocalIdentity {
        LocalIdentity {
            device_id: "device-b".to_owned(),
            public_key: "pub-b".to_owned(),
            algorithm: "ed25519".to_owned(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn loopback_pairing_request_exchanges_peer_identity() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            configure_stream(&stream).unwrap();
            let envelope = read_envelope(&mut stream).unwrap();
            assert_eq!(envelope.message_type, MESSAGE_PAIRING_REQUEST);
            let request: PairingRequestPayload = envelope.decode_payload().unwrap();
            assert_eq!(request.device_id, "device-a");

            write_envelope(
                &mut stream,
                &ProtocolEnvelope::new_json(
                    MESSAGE_PAIRING_RESPONSE,
                    "device-b",
                    PairingResponsePayload {
                        session_id: request.session_id,
                        device_id: "device-b".to_owned(),
                        device_name: "Peer".to_owned(),
                        platform: Platform::Macos,
                        public_key: "pub-b".to_owned(),
                        nonce: "nonce-b".to_owned(),
                    },
                )
                .unwrap(),
            )
            .unwrap();
        });

        let exchange = request_pairing(
            &PeerAddress::DirectTcp {
                host: addr.ip().to_string(),
                port: addr.port(),
            },
            &local_identity(),
            "Local",
        )
        .unwrap();
        server.join().unwrap();

        assert_eq!(exchange.peer.device_id, "device-b");
        assert_eq!(exchange.peer.public_key.as_deref(), Some("pub-b"));
        assert_eq!(exchange.peer_nonce, "nonce-b");
    }

    async fn trust_remote(pool: &SqlitePool) {
        store::upsert_device(
            pool,
            &SyncDeviceInput {
                device_id: "device-b".to_owned(),
                display_name: "Peer".to_owned(),
                platform: Platform::Macos,
                public_key: "pub-b".to_owned(),
                trust_state: TrustState::Trusted,
                last_seen_at: Some(Utc::now()),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn loopback_handshake_accepts_trusted_peer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let local_for_thread = local_identity();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_incoming_stream(stream, &local_for_thread, "Local", |_| Ok(true)).unwrap()
        });

        let result = connect_and_hello(
            &PeerAddress::DirectTcp {
                host: addr.ip().to_string(),
                port: addr.port(),
            },
            &remote_identity(),
            "Remote",
        )
        .unwrap();
        let server_result = server.join().unwrap();

        assert_eq!(result.remote_device_id, "device-a");
        assert_eq!(server_result.remote_device_id, "device-b");
    }

    #[tokio::test]
    async fn loopback_handshake_rejects_untrusted_peer() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let local_for_thread = local_identity();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_incoming_stream(stream, &local_for_thread, "Local", |_| Ok(false)).err()
        });

        let result = connect_and_hello(
            &PeerAddress::DirectTcp {
                host: addr.ip().to_string(),
                port: addr.port(),
            },
            &remote_identity(),
            "Remote",
        );
        let server_error = server.join().unwrap();

        assert!(result.is_err());
        assert!(server_error.is_some());
    }

    #[test]
    fn incoming_handshake_rejects_unsupported_protocol_version() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let local_for_thread = local_identity();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_incoming_stream(stream, &local_for_thread, "Local", |_| Ok(true)).err()
        });

        let mut client = TcpStream::connect(addr).unwrap();
        let mut hello = local_hello(&remote_identity(), "Remote");
        hello.protocol_version = ENVELOPE_VERSION + 1;
        write_envelope(
            &mut client,
            &ProtocolEnvelope::new_json(MESSAGE_HELLO, "device-b", hello).unwrap(),
        )
        .unwrap();
        let response = read_envelope(&mut client).unwrap();
        let close: crate::sync::protocol::ClosePayload = response.decode_payload().unwrap();
        let server_error = server.join().unwrap();

        assert_eq!(response.message_type, MESSAGE_CONTROL_CLOSE);
        assert_eq!(close.reason, CloseReason::UnsupportedVersion);
        assert!(server_error.is_some());
    }

    #[tokio::test]
    async fn trust_check_requires_trusted_state_and_matching_public_key() {
        let pool = memory_pool().await;
        trust_remote(&pool).await;
        let mut hello = local_hello(&remote_identity(), "Remote");

        assert!(is_trusted_peer(&pool, &hello).await.unwrap());

        hello.public_key = "wrong-key".to_owned();

        assert!(!is_trusted_peer(&pool, &hello).await.unwrap());
    }
}

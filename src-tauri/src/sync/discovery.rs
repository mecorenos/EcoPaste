//! LAN discovery payload parsing and short-lived nearby-device registry.
//!
//! Network transports can feed mDNS, UDP broadcast, or manual probe results into this
//! registry. The registry intentionally stays in memory because LAN addresses are
//! ephemeral; long-lived trust belongs to `sync_devices`.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration as StdDuration, Instant};

use anyhow::{anyhow, Context};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use url::{Host, Url};
use uuid::Uuid;

use crate::core::{AppError, Result};
use crate::db::models::Platform;
use crate::settings::SyncSettings;
use crate::sync::DiscoveredDevice;

pub const DISCOVERY_SERVICE: &str = "ecopaste.sync";
pub const DISCOVERY_PROTOCOL_VERSION: &str = "1.0";
pub const UDP_DISCOVERY_PORT: u16 = 47635;
pub const DEFAULT_DIRECT_TCP_PORT: u16 = 47636;
const DISCOVERY_TTL_SECONDS: i64 = 90;
const UDP_ANNOUNCE_INTERVAL: StdDuration = StdDuration::from_secs(30);
const UDP_READ_TIMEOUT: StdDuration = StdDuration::from_millis(500);
const UDP_PACKET_LIMIT: usize = 16 * 1024;

/// A discovery announcement that is safe to broadcast on a LAN.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryAnnouncement {
    pub service: String,
    pub protocol_version: String,
    pub device_id: String,
    pub instance_id: String,
    pub device_name: String,
    pub platform: Platform,
    pub app_version: String,
    pub addresses: Vec<String>,
    pub features: Vec<String>,
}

/// A transport address advertised by discovery or entered manually.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PeerAddress {
    DirectTcp { host: String, port: u16 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DiscoverySource {
    Mdns,
    UdpBroadcast,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ManualEndpointProbe {
    pub endpoint: String,
    pub normalized_address: String,
    pub address: PeerAddress,
}

#[derive(Debug, Clone)]
struct DiscoveredPeer {
    announcement: DiscoveryAnnouncement,
    parsed_addresses: Vec<PeerAddress>,
    source: DiscoverySource,
    last_seen_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

pub struct DiscoveryState {
    local_instance_id: String,
    peers: RwLock<HashMap<String, DiscoveredPeer>>,
}

#[derive(Default)]
pub struct DiscoveryRuntime {
    runner: Mutex<Option<DiscoveryRunner>>,
}

struct DiscoveryRunner {
    config: DiscoveryRuntimeConfig,
    shutdown: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscoveryRuntimeConfig {
    local_device_id: String,
    device_name: String,
}

impl Default for DiscoveryState {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryState {
    pub fn new() -> Self {
        Self {
            local_instance_id: Uuid::new_v4().to_string(),
            peers: RwLock::new(HashMap::new()),
        }
    }

    pub fn local_instance_id(&self) -> &str {
        &self.local_instance_id
    }

    /// Insert or refresh an announcement. Unsupported versions are ignored; malformed
    /// EcoPaste announcements are rejected so network handlers can log and drop them.
    pub fn upsert_announcement(
        &self,
        announcement: DiscoveryAnnouncement,
        source: DiscoverySource,
        local_device_id: Option<&str>,
    ) -> Result<bool> {
        self.upsert_announcement_at(announcement, source, local_device_id, Utc::now())
    }

    pub fn list_devices(&self) -> Vec<DiscoveredDevice> {
        self.list_devices_at(Utc::now())
    }

    pub fn count_devices(&self) -> i64 {
        self.list_devices().len() as i64
    }

    pub fn find_device(&self, device_id: &str) -> Option<DiscoveredDevice> {
        self.list_devices()
            .into_iter()
            .find(|device| device.device_id == device_id)
    }

    pub fn clear(&self) {
        self.peers
            .write()
            .expect("discovery peers poisoned")
            .clear();
    }

    fn upsert_announcement_at(
        &self,
        announcement: DiscoveryAnnouncement,
        source: DiscoverySource,
        local_device_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if announcement.service != DISCOVERY_SERVICE {
            return Ok(false);
        }

        if announcement.protocol_version != DISCOVERY_PROTOCOL_VERSION {
            return Ok(false);
        }

        if is_self_announcement(
            &announcement.device_id,
            &announcement.instance_id,
            local_device_id,
            &self.local_instance_id,
        ) {
            return Ok(false);
        }

        validate_announcement_identity(&announcement)?;
        let parsed_addresses = parse_peer_addresses(&announcement.addresses)?;
        let expires_at = now + discovery_ttl();
        let peer = DiscoveredPeer {
            announcement,
            parsed_addresses,
            source,
            last_seen_at: now,
            expires_at,
        };

        self.peers
            .write()
            .expect("discovery peers poisoned")
            .insert(peer.announcement.device_id.clone(), peer);

        Ok(true)
    }

    fn list_devices_at(&self, now: DateTime<Utc>) -> Vec<DiscoveredDevice> {
        let mut peers = self.peers.write().expect("discovery peers poisoned");
        peers.retain(|_, peer| peer.expires_at > now);

        let mut devices = peers
            .values()
            .map(discovered_peer_to_device)
            .collect::<Vec<_>>();
        devices.sort_by(|a, b| b.last_seen_at.cmp(&a.last_seen_at));
        devices
    }

    fn upsert_udp_announcement(
        &self,
        announcement: DiscoveryAnnouncement,
        source_addr: SocketAddr,
        local_device_id: Option<&str>,
    ) -> Result<bool> {
        self.upsert_announcement(
            normalize_udp_source_addresses(announcement, source_addr.ip())?,
            DiscoverySource::UdpBroadcast,
            local_device_id,
        )
    }
}

impl DiscoveryRuntime {
    pub fn sync_with_settings(&self, app: &AppHandle, settings: &SyncSettings) {
        if !settings.enabled || !settings.discoverable {
            self.stop();
            app.state::<DiscoveryState>().clear();
            emit_discovered_devices_updated(app);
            return;
        }

        let identity = match crate::sync::device::IdentityStore::new(app)
            .and_then(|store| store.load_or_create())
        {
            Ok(identity) => identity,
            Err(err) => {
                log::warn!("sync discovery identity is unavailable: {err:?}");
                return;
            }
        };
        let config = DiscoveryRuntimeConfig {
            local_device_id: identity.device_id,
            device_name: normalized_device_name(&settings.device_name),
        };

        let mut runner = self.runner.lock().expect("discovery runtime poisoned");
        if runner
            .as_ref()
            .map(|value| value.config == config)
            .unwrap_or(false)
        {
            return;
        }

        stop_runner(runner.take());
        match spawn_udp_runner(app.clone(), config.clone()) {
            Ok(next) => {
                *runner = Some(next);
            }
            Err(err) => {
                log::warn!("start UDP sync discovery failed: {err:?}");
            }
        }
    }

    pub fn stop(&self) {
        let runner = self
            .runner
            .lock()
            .expect("discovery runtime poisoned")
            .take();
        stop_runner(runner);
    }
}

pub fn probe_manual_endpoint(endpoint: &str) -> Result<ManualEndpointProbe> {
    let address = PeerAddress::parse_manual(endpoint)?;
    Ok(ManualEndpointProbe {
        endpoint: endpoint.trim().to_owned(),
        normalized_address: address.to_string(),
        address,
    })
}

impl DiscoveryAnnouncement {
    pub fn local(
        device_id: String,
        instance_id: String,
        device_name: String,
        platform: Platform,
        app_version: String,
        addresses: Vec<PeerAddress>,
    ) -> Self {
        Self {
            service: DISCOVERY_SERVICE.to_owned(),
            protocol_version: DISCOVERY_PROTOCOL_VERSION.to_owned(),
            device_id,
            instance_id,
            device_name,
            platform,
            app_version,
            addresses: addresses.iter().map(ToString::to_string).collect(),
            features: vec![
                "pairing-v1".to_owned(),
                "sync-v1".to_owned(),
                "blob-v1".to_owned(),
            ],
        }
    }
}

impl PeerAddress {
    pub fn parse(input: &str) -> Result<Self> {
        parse_direct_tcp_address(input, false)
    }

    fn parse_manual(input: &str) -> Result<Self> {
        parse_direct_tcp_address(input, true)
    }
}

impl fmt::Display for PeerAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectTcp { host, port } => write!(f, "tcp://{}:{port}", format_host(host)),
        }
    }
}

fn discovered_peer_to_device(peer: &DiscoveredPeer) -> DiscoveredDevice {
    let addresses = peer
        .parsed_addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();

    DiscoveredDevice {
        device_id: peer.announcement.device_id.clone(),
        instance_id: peer.announcement.instance_id.clone(),
        display_name: peer.announcement.device_name.clone(),
        platform: peer.announcement.platform,
        address: addresses.first().cloned().unwrap_or_default(),
        addresses,
        app_version: peer.announcement.app_version.clone(),
        features: peer.announcement.features.clone(),
        source: peer.source,
        last_seen_at: peer.last_seen_at.to_rfc3339(),
        expires_at: peer.expires_at.to_rfc3339(),
    }
}

fn validate_announcement_identity(announcement: &DiscoveryAnnouncement) -> Result<()> {
    if announcement.device_id.trim().is_empty() {
        return Err(AppError::Other(anyhow!("discovery device id is required")));
    }

    if announcement.instance_id.trim().is_empty() {
        return Err(AppError::Other(anyhow!(
            "discovery instance id is required"
        )));
    }

    if announcement.device_name.trim().is_empty() {
        return Err(AppError::Other(anyhow!(
            "discovery device name is required"
        )));
    }

    if announcement.app_version.trim().is_empty() {
        return Err(AppError::Other(anyhow!(
            "discovery app version is required"
        )));
    }

    Ok(())
}

fn parse_peer_addresses(addresses: &[String]) -> Result<Vec<PeerAddress>> {
    if addresses.is_empty() {
        return Err(AppError::Other(anyhow!(
            "discovery announcement must include an address"
        )));
    }

    addresses
        .iter()
        .map(|address| PeerAddress::parse(address))
        .collect::<Result<Vec<_>>>()
}

fn parse_direct_tcp_address(input: &str, allow_missing_scheme: bool) -> Result<PeerAddress> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(AppError::Other(anyhow!("sync endpoint is required")));
    }

    let candidate = if allow_missing_scheme && !trimmed.contains("://") {
        format!("tcp://{trimmed}")
    } else {
        trimmed.to_owned()
    };

    let url = Url::parse(&candidate)
        .with_context(|| format!("failed to parse sync endpoint {trimmed:?}"))?;
    if url.scheme() != "tcp" {
        return Err(AppError::Other(anyhow!(
            "sync endpoint must use the tcp scheme"
        )));
    }

    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AppError::Other(anyhow!(
            "sync endpoint must only include host and port"
        )));
    }

    if !url.path().is_empty() {
        return Err(AppError::Other(anyhow!(
            "sync endpoint must only include host and port"
        )));
    }

    let host = url
        .host()
        .map(host_to_string)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AppError::Other(anyhow!("sync endpoint host is required")))?;
    let port = url
        .port()
        .ok_or_else(|| AppError::Other(anyhow!("sync endpoint port is required")))?;
    if port == 0 {
        return Err(AppError::Other(anyhow!(
            "sync endpoint port must be greater than 0"
        )));
    }

    Ok(PeerAddress::DirectTcp { host, port })
}

fn spawn_udp_runner(app: AppHandle, config: DiscoveryRuntimeConfig) -> Result<DiscoveryRunner> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, UDP_DISCOVERY_PORT))
        .context("failed to bind UDP sync discovery socket")?;
    socket
        .set_broadcast(true)
        .context("failed to enable UDP sync discovery broadcast")?;
    socket
        .set_read_timeout(Some(UDP_READ_TIMEOUT))
        .context("failed to configure UDP sync discovery timeout")?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let thread_config = config.clone();
    let thread = thread::Builder::new()
        .name("ecopaste-sync-discovery".to_owned())
        .spawn(move || run_udp_loop(app, socket, thread_config, thread_shutdown))
        .context("failed to spawn UDP sync discovery thread")?;

    Ok(DiscoveryRunner {
        config,
        shutdown,
        thread,
    })
}

fn run_udp_loop(
    app: AppHandle,
    socket: UdpSocket,
    config: DiscoveryRuntimeConfig,
    shutdown: Arc<AtomicBool>,
) {
    let announcement = DiscoveryAnnouncement::local(
        config.local_device_id.clone(),
        app.state::<DiscoveryState>().local_instance_id().to_owned(),
        config.device_name,
        current_platform(),
        env!("CARGO_PKG_VERSION").to_owned(),
        vec![PeerAddress::DirectTcp {
            host: Ipv4Addr::UNSPECIFIED.to_string(),
            port: DEFAULT_DIRECT_TCP_PORT,
        }],
    );
    let payload = match serde_json::to_vec(&announcement) {
        Ok(payload) => payload,
        Err(err) => {
            log::warn!("serialize UDP sync discovery announcement failed: {err:?}");
            return;
        }
    };
    let broadcast = SocketAddr::from((Ipv4Addr::BROADCAST, UDP_DISCOVERY_PORT));
    let mut last_announce = Instant::now() - UDP_ANNOUNCE_INTERVAL;
    let mut buffer = [0_u8; UDP_PACKET_LIMIT];

    while !shutdown.load(Ordering::Relaxed) {
        if last_announce.elapsed() >= UDP_ANNOUNCE_INTERVAL {
            if let Err(err) = socket.send_to(&payload, broadcast) {
                log::debug!("send UDP sync discovery announcement failed: {err:?}");
            }
            last_announce = Instant::now();
        }

        match socket.recv_from(&mut buffer) {
            Ok((len, source_addr)) => {
                handle_udp_packet(&app, &buffer[..len], source_addr, &config.local_device_id);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => {
                log::debug!("receive UDP sync discovery packet failed: {err:?}");
            }
        }
    }
}

fn handle_udp_packet(
    app: &AppHandle,
    payload: &[u8],
    source_addr: SocketAddr,
    local_device_id: &str,
) {
    let announcement = match serde_json::from_slice::<DiscoveryAnnouncement>(payload) {
        Ok(announcement) => announcement,
        Err(err) => {
            log::debug!("ignore invalid UDP sync discovery packet: {err:?}");
            return;
        }
    };

    match app.state::<DiscoveryState>().upsert_udp_announcement(
        announcement,
        source_addr,
        Some(local_device_id),
    ) {
        Ok(true) => emit_discovered_devices_updated(app),
        Ok(false) => {}
        Err(err) => {
            log::debug!("ignore unsupported UDP sync discovery announcement: {err:?}");
        }
    }
}

fn stop_runner(runner: Option<DiscoveryRunner>) {
    let Some(runner) = runner else {
        return;
    };

    runner.shutdown.store(true, Ordering::Relaxed);
    if let Err(err) = runner.thread.join() {
        log::warn!("join UDP sync discovery thread failed: {err:?}");
    }
}

fn emit_discovered_devices_updated(app: &AppHandle) {
    if let Err(err) = app.emit(crate::sync::SYNC_DISCOVERED_DEVICES_UPDATED_EVENT, ()) {
        log::warn!("emit sync discovered devices update failed: {err}");
    }
}

fn normalize_udp_source_addresses(
    mut announcement: DiscoveryAnnouncement,
    source_ip: IpAddr,
) -> Result<DiscoveryAnnouncement> {
    let mut addresses = Vec::with_capacity(announcement.addresses.len());
    for address in &announcement.addresses {
        let parsed = PeerAddress::parse(address)?;
        let normalized = match parsed {
            PeerAddress::DirectTcp { host, port } if is_unspecified_host(&host) => {
                PeerAddress::DirectTcp {
                    host: source_ip.to_string(),
                    port,
                }
            }
            other => other,
        };
        addresses.push(normalized.to_string());
    }

    announcement.addresses = addresses;
    Ok(announcement)
}

fn normalized_device_name(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }

    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map(|value| value.trim().to_owned())
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "EcoPaste Device".to_owned())
}

fn host_to_string(host: Host<&str>) -> String {
    match host {
        Host::Domain(value) => value.to_owned(),
        Host::Ipv4(value) => value.to_string(),
        Host::Ipv6(value) => value.to_string(),
    }
}

fn format_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        return format!("[{host}]");
    }

    host.to_owned()
}

fn is_unspecified_host(host: &str) -> bool {
    host == Ipv4Addr::UNSPECIFIED.to_string() || host == "::"
}

#[cfg(target_os = "macos")]
fn current_platform() -> Platform {
    Platform::Macos
}

#[cfg(target_os = "windows")]
fn current_platform() -> Platform {
    Platform::Windows
}

fn is_self_announcement(
    device_id: &str,
    instance_id: &str,
    local_device_id: Option<&str>,
    local_instance_id: &str,
) -> bool {
    local_device_id
        .map(|value| value == device_id)
        .unwrap_or(false)
        || instance_id == local_instance_id
}

fn discovery_ttl() -> ChronoDuration {
    ChronoDuration::seconds(DISCOVERY_TTL_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_announcement(device_id: &str) -> DiscoveryAnnouncement {
        DiscoveryAnnouncement {
            service: DISCOVERY_SERVICE.to_owned(),
            protocol_version: DISCOVERY_PROTOCOL_VERSION.to_owned(),
            device_id: device_id.to_owned(),
            instance_id: "instance-b".to_owned(),
            device_name: "Work Mac".to_owned(),
            platform: Platform::Macos,
            app_version: "1.0.0".to_owned(),
            addresses: vec!["tcp://192.168.1.24:37682".to_owned()],
            features: vec!["pairing-v1".to_owned(), "sync-v1".to_owned()],
        }
    }

    #[test]
    fn parses_direct_tcp_address() {
        let address = PeerAddress::parse("tcp://192.168.1.24:37682").unwrap();

        assert_eq!(
            address,
            PeerAddress::DirectTcp {
                host: "192.168.1.24".to_owned(),
                port: 37682
            }
        );
        assert_eq!(address.to_string(), "tcp://192.168.1.24:37682");
    }

    #[test]
    fn manual_endpoint_accepts_host_port_without_scheme() {
        let probe = probe_manual_endpoint("192.168.1.24:37682").unwrap();

        assert_eq!(probe.normalized_address, "tcp://192.168.1.24:37682");
    }

    #[test]
    fn rejects_unsupported_address_shapes() {
        assert!(PeerAddress::parse("http://192.168.1.24:37682").is_err());
        assert!(PeerAddress::parse("tcp://192.168.1.24").is_err());
        assert!(PeerAddress::parse("tcp://192.168.1.24:0").is_err());
        assert!(PeerAddress::parse("tcp://user@192.168.1.24:37682").is_err());
    }

    #[test]
    fn upserts_supported_announcement() {
        let state = DiscoveryState::new();
        let now = Utc::now();

        let updated = state
            .upsert_announcement_at(
                sample_announcement("device-b"),
                DiscoverySource::UdpBroadcast,
                Some("device-a"),
                now,
            )
            .unwrap();

        assert!(updated);
        let devices = state.list_devices_at(now);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, "device-b");
        assert_eq!(devices[0].address, "tcp://192.168.1.24:37682");
    }

    #[test]
    fn ignores_unsupported_protocol_version() {
        let state = DiscoveryState::new();
        let mut announcement = sample_announcement("device-b");
        announcement.protocol_version = "2.0".to_owned();

        let updated = state
            .upsert_announcement_at(
                announcement,
                DiscoverySource::Mdns,
                Some("device-a"),
                Utc::now(),
            )
            .unwrap();

        assert!(!updated);
        assert!(state.list_devices().is_empty());
    }

    #[test]
    fn ignores_self_by_device_id_or_instance_id() {
        let state = DiscoveryState::new();
        let now = Utc::now();

        let same_device = state
            .upsert_announcement_at(
                sample_announcement("device-a"),
                DiscoverySource::UdpBroadcast,
                Some("device-a"),
                now,
            )
            .unwrap();
        assert!(!same_device);

        let mut same_instance = sample_announcement("device-b");
        same_instance.instance_id = state.local_instance_id().to_owned();
        let same_instance_updated = state
            .upsert_announcement_at(
                same_instance,
                DiscoverySource::UdpBroadcast,
                Some("device-a"),
                now,
            )
            .unwrap();
        assert!(!same_instance_updated);
        assert!(state.list_devices_at(now).is_empty());
    }

    #[test]
    fn expired_devices_are_pruned() {
        let state = DiscoveryState::new();
        let now = Utc::now();

        state
            .upsert_announcement_at(
                sample_announcement("device-b"),
                DiscoverySource::UdpBroadcast,
                Some("device-a"),
                now,
            )
            .unwrap();

        assert_eq!(state.list_devices_at(now).len(), 1);
        assert!(state
            .list_devices_at(now + discovery_ttl() + ChronoDuration::seconds(1))
            .is_empty());
    }

    #[test]
    fn repeat_announcement_refreshes_existing_device() {
        let state = DiscoveryState::new();
        let now = Utc::now();
        let mut first = sample_announcement("device-b");
        first.device_name = "Old Name".to_owned();
        state
            .upsert_announcement_at(first, DiscoverySource::UdpBroadcast, Some("device-a"), now)
            .unwrap();

        let mut second = sample_announcement("device-b");
        second.device_name = "New Name".to_owned();
        state
            .upsert_announcement_at(
                second,
                DiscoverySource::UdpBroadcast,
                Some("device-a"),
                now + ChronoDuration::seconds(5),
            )
            .unwrap();

        let devices = state.list_devices_at(now + ChronoDuration::seconds(5));
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].display_name, "New Name");
    }

    #[test]
    fn udp_source_replaces_unspecified_host() {
        let mut announcement = sample_announcement("device-b");
        announcement.addresses = vec![format!("tcp://0.0.0.0:{DEFAULT_DIRECT_TCP_PORT}")];

        let normalized = normalize_udp_source_addresses(
            announcement,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 45)),
        )
        .unwrap();

        assert_eq!(
            normalized.addresses,
            vec![format!("tcp://192.168.1.45:{DEFAULT_DIRECT_TCP_PORT}")]
        );
    }

    #[test]
    fn peer_address_formats_ipv6_with_brackets() {
        let address = PeerAddress::parse("tcp://[::1]:37682").unwrap();

        assert_eq!(address.to_string(), "tcp://[::1]:37682");
    }
}

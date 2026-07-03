use tauri::{AppHandle, Emitter, Manager, State};

use crate::core::{AppError, Result};
use crate::db::DatabaseState;
use crate::settings::{Settings, SettingsStore};
use crate::sync::{self, PairingDecision, PairingSession, SyncStatus};

#[tauri::command]
pub async fn get_sync_status(
    app: AppHandle,
    db: State<'_, DatabaseState>,
    discovery: State<'_, sync::discovery::DiscoveryState>,
) -> Result<SyncStatus> {
    sync_status(&app, &db, &discovery).await
}

#[tauri::command]
pub async fn list_discovered_devices(
    discovery: State<'_, sync::discovery::DiscoveryState>,
) -> Result<Vec<sync::DiscoveredDevice>> {
    Ok(discovery.list_devices())
}

#[tauri::command]
pub async fn probe_sync_endpoint(endpoint: String) -> Result<sync::discovery::ManualEndpointProbe> {
    sync::discovery::probe_manual_endpoint(&endpoint)
}

#[tauri::command]
pub async fn list_paired_devices(
    db: State<'_, DatabaseState>,
) -> Result<Vec<sync::store::SyncDevice>> {
    let pool = db.pool().await;
    sync::store::list_paired_devices(&pool).await
}

#[tauri::command]
pub async fn start_pairing_mode(app: AppHandle) -> Result<PairingSession> {
    ensure_sync_enabled(&app)?;
    sync::device::IdentityStore::new(&app)?.load_or_create()?;

    let session = app
        .state::<sync::pairing::PairingState>()
        .start_pairing_mode();
    emit_pairing_updated(&app, &session);
    Ok(session)
}

#[tauri::command]
pub async fn request_device_pairing(
    app: AppHandle,
    device_id: String,
    discovery: State<'_, sync::discovery::DiscoveryState>,
) -> Result<PairingSession> {
    validate_device_id(&device_id)?;
    ensure_sync_enabled(&app)?;
    let identity = sync::device::IdentityStore::new(&app)?.load_or_create()?;
    let settings = app.state::<SettingsStore>().snapshot();
    let discovered = discovery
        .find_device(&device_id)
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("sync device is no longer nearby")))?;
    let address = peer_address_from_discovered(&discovered)?;
    let address_for_state = address.to_string();
    let exchange =
        sync::transport::request_pairing(&address, &identity, &settings.sync.device_name)?;

    let session = app
        .state::<sync::pairing::PairingState>()
        .create_outgoing_protocol_session(
            exchange.peer,
            &identity,
            exchange.session_id,
            exchange.local_nonce,
            exchange.peer_nonce,
        )?;
    app.state::<sync::pairing::PairingState>()
        .set_peer_address(&session.session_id, address_for_state)?;
    emit_pairing_updated(&app, &session);
    Ok(session)
}

#[tauri::command]
pub async fn approve_device_pairing(
    app: AppHandle,
    decision: PairingDecision,
    db: State<'_, DatabaseState>,
    discovery: State<'_, sync::discovery::DiscoveryState>,
) -> Result<PairingSession> {
    validate_session_id(&decision.session_id)?;
    let state = app.state::<sync::pairing::PairingState>();
    state.approve(&decision.session_id, decision.verification_code.as_deref())?;
    let pool = db.pool().await;
    if state
        .commit_trust_if_ready(&pool, &decision.session_id)
        .await?
        .is_some()
    {
        emit_sync_devices_updated(&app);
    }

    let session = state.get_session(&decision.session_id)?;
    send_pairing_approval_to_peer(&app, &discovery, &session)?;
    let session = state.get_session(&decision.session_id)?;
    emit_pairing_updated(&app, &session);
    Ok(session)
}

#[tauri::command]
pub async fn reject_device_pairing(
    app: AppHandle,
    decision: PairingDecision,
) -> Result<PairingSession> {
    validate_session_id(&decision.session_id)?;
    let session = app
        .state::<sync::pairing::PairingState>()
        .reject(&decision.session_id)?;

    emit_pairing_updated(&app, &session);
    Ok(session)
}

#[tauri::command]
pub async fn revoke_paired_device(device_id: String, db: State<'_, DatabaseState>) -> Result<()> {
    validate_device_id(&device_id)?;

    let pool = db.pool().await;
    sync::store::revoke_device(&pool, &device_id).await
}

#[tauri::command]
pub async fn update_sync_settings(app: AppHandle, patch: serde_json::Value) -> Result<Settings> {
    let enabling = patch
        .as_object()
        .and_then(|value| value.get("enabled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    if enabling {
        sync::device::IdentityStore::new(&app)?.load_or_create()?;
    }

    let patch = serde_json::json!({ "sync": patch });
    let next = app.state::<SettingsStore>().update(patch)?;
    app.state::<sync::discovery::DiscoveryRuntime>()
        .sync_with_settings(&app, &next.sync);
    app.state::<sync::transport::TransportRuntime>()
        .sync_with_settings(&app, &next.sync)
        .await;

    crate::commands::emit_settings_updated(&app, &next);
    Ok(next)
}

#[tauri::command]
pub async fn trigger_sync_now(
    app: AppHandle,
    db: State<'_, DatabaseState>,
    discovery: State<'_, sync::discovery::DiscoveryState>,
) -> Result<SyncStatus> {
    sync_status(&app, &db, &discovery).await
}

async fn sync_status(
    app: &AppHandle,
    db: &DatabaseState,
    discovery: &sync::discovery::DiscoveryState,
) -> Result<SyncStatus> {
    let settings = app.state::<SettingsStore>().snapshot();
    let pool = db.pool().await;
    let paired_device_count = sync::store::count_paired_devices(&pool).await?;
    let identity = if settings.sync.enabled {
        Some(sync::device::IdentityStore::new(app)?.load_or_create()?)
    } else {
        sync::device::IdentityStore::new(app)?.load_existing()?
    };

    Ok(SyncStatus {
        enabled: settings.sync.enabled,
        discoverable: settings.sync.discoverable,
        local_device_id: identity.as_ref().map(|value| value.device_id.clone()),
        local_public_key: identity.map(|value| value.public_key),
        paired_device_count,
        discovered_device_count: discovery.count_devices(),
    })
}

fn send_pairing_approval_to_peer(
    app: &AppHandle,
    discovery: &sync::discovery::DiscoveryState,
    session: &PairingSession,
) -> Result<()> {
    let peer_device_id = session
        .peer_device_id
        .as_deref()
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("pairing peer is required")))?;
    let address = pairing_session_address(app, discovery, session, peer_device_id)?;
    let identity = sync::device::IdentityStore::new(app)?.load_or_create()?;
    sync::transport::send_pairing_approval(&address, &identity, session)
}

fn pairing_session_address(
    app: &AppHandle,
    discovery: &sync::discovery::DiscoveryState,
    session: &PairingSession,
    peer_device_id: &str,
) -> Result<sync::discovery::PeerAddress> {
    if let Some(address) = app
        .state::<sync::pairing::PairingState>()
        .peer_address(&session.session_id)?
    {
        return sync::discovery::PeerAddress::parse(&address);
    }

    let discovered = discovery
        .find_device(peer_device_id)
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("sync device is no longer nearby")))?;
    peer_address_from_discovered(&discovered)
}

fn peer_address_from_discovered(
    discovered: &sync::DiscoveredDevice,
) -> Result<sync::discovery::PeerAddress> {
    let address = discovered
        .addresses
        .iter()
        .find(|value| !value.trim().is_empty())
        .map(String::as_str)
        .or_else(|| {
            if discovered.address.trim().is_empty() {
                None
            } else {
                Some(discovered.address.as_str())
            }
        })
        .ok_or_else(|| AppError::Other(anyhow::anyhow!("sync device has no usable address")))?;
    sync::discovery::PeerAddress::parse(address)
}

fn validate_device_id(device_id: &str) -> Result<()> {
    if device_id.trim().is_empty() {
        return Err(AppError::Other(anyhow::anyhow!("device id is required")));
    }

    Ok(())
}

fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.trim().is_empty() {
        return Err(AppError::Other(anyhow::anyhow!(
            "pairing session is required"
        )));
    }

    Ok(())
}

fn ensure_sync_enabled(app: &AppHandle) -> Result<()> {
    if app.state::<SettingsStore>().snapshot().sync.enabled {
        return Ok(());
    }

    Err(AppError::Other(anyhow::anyhow!(
        "sync must be enabled before pairing"
    )))
}

fn emit_pairing_updated(app: &AppHandle, session: &PairingSession) {
    if let Err(err) = app.emit(sync::SYNC_PAIRING_UPDATED_EVENT, session) {
        log::warn!("emit sync pairing update failed: {err}");
    }
}

fn emit_sync_devices_updated(app: &AppHandle) {
    if let Err(err) = app.emit(sync::SYNC_DEVICES_UPDATED_EVENT, ()) {
        log::warn!("emit sync devices update failed: {err}");
    }
}

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use blake3::Hasher;
use chrono::{DateTime, Utc};
use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use zeroize::Zeroizing;

use crate::core::Result;

const IDENTITY_FILENAME: &str = "sync-identity.json";
const IDENTITY_VERSION: u16 = 1;
const KEY_ALGORITHM: &str = "ed25519";
const DEVICE_ID_CONTEXT: &[u8] = b"ecopaste-sync-device-v1:";
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalIdentity {
    pub device_id: String,
    pub public_key: String,
    pub algorithm: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct IdentityStore {
    root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredIdentity {
    version: u16,
    algorithm: String,
    private_key: String,
    public_key: String,
    created_at: DateTime<Utc>,
}

impl IdentityStore {
    /// Resolve the sync identity store under EcoPaste's current data root.
    pub fn new(app: &AppHandle) -> Result<Self> {
        Ok(Self {
            root: crate::core::paths::state_dir(app)?,
        })
    }

    #[cfg(test)]
    fn for_root(root: PathBuf) -> Self {
        Self { root }
    }

    /// Load the existing local identity or create it once. The device id is derived only
    /// from the public key, so it survives display-name, address, and port changes.
    pub fn load_or_create(&self) -> Result<LocalIdentity> {
        let path = self.identity_path();
        if path.exists() {
            return load_identity(&path);
        }

        fs::create_dir_all(&self.root)
            .with_context(|| format!("failed to create sync state dir {:?}", self.root))?;
        let identity = generate_identity();
        write_identity(&path, &identity)?;
        Ok(identity.into())
    }

    /// Load the identity if it already exists. This avoids creating sync identity as a
    /// side effect while sync is still disabled.
    pub fn load_existing(&self) -> Result<Option<LocalIdentity>> {
        let path = self.identity_path();
        if !path.exists() {
            return Ok(None);
        }

        Ok(Some(load_identity(&path)?))
    }

    fn identity_path(&self) -> PathBuf {
        self.root.join(IDENTITY_FILENAME)
    }
}

impl From<StoredIdentity> for LocalIdentity {
    fn from(value: StoredIdentity) -> Self {
        Self {
            device_id: device_id_from_public_key_hex(&value.public_key),
            public_key: value.public_key,
            algorithm: value.algorithm,
            created_at: value.created_at,
        }
    }
}

fn generate_identity() -> StoredIdentity {
    let signing_key = SigningKey::generate(&mut OsRng);
    let verifying_key = signing_key.verifying_key();

    StoredIdentity {
        version: IDENTITY_VERSION,
        algorithm: KEY_ALGORITHM.to_owned(),
        private_key: encode_hex(&signing_key.to_bytes()),
        public_key: encode_hex(verifying_key.as_bytes()),
        created_at: Utc::now(),
    }
}

fn load_identity(path: &Path) -> Result<LocalIdentity> {
    let content = fs::read_to_string(path).with_context(|| format!("failed to read {path:?}"))?;
    let stored: StoredIdentity =
        serde_json::from_str(&content).with_context(|| format!("failed to parse {path:?}"))?;
    validate_identity(&stored)?;

    Ok(stored.into())
}

fn validate_identity(identity: &StoredIdentity) -> Result<()> {
    if identity.version != IDENTITY_VERSION {
        return Err(anyhow!("sync identity version is not supported").into());
    }

    if identity.algorithm != KEY_ALGORITHM {
        return Err(anyhow!("sync identity algorithm is not supported").into());
    }

    let private_key = decode_hex(&identity.private_key)?;
    let public_key = decode_hex(&identity.public_key)?;

    if private_key.len() != 32 || public_key.len() != 32 {
        return Err(anyhow!("sync identity key length is invalid").into());
    }

    let signing_key = SigningKey::from_bytes(
        private_key
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("sync identity private key is invalid"))?,
    );
    let verifying_key = VerifyingKey::from_bytes(
        public_key
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("sync identity public key is invalid"))?,
    )
    .map_err(|_| anyhow!("sync identity public key is invalid"))?;

    if signing_key.verifying_key() != verifying_key {
        return Err(anyhow!("sync identity keypair does not match").into());
    }

    Ok(())
}

fn write_identity(path: &Path, identity: &StoredIdentity) -> Result<()> {
    let json =
        serde_json::to_string_pretty(identity).context("failed to serialize sync identity")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).with_context(|| format!("failed to write {tmp:?}"))?;
    restrict_identity_file(&tmp)?;
    fs::rename(&tmp, path).with_context(|| format!("failed to promote {tmp:?} to {path:?}"))?;
    restrict_identity_file(path)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_identity_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)
        .with_context(|| format!("failed to read permissions for {path:?}"))?
        .permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("failed to restrict permissions for {path:?}"))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_identity_file(_path: &Path) -> Result<()> {
    Ok(())
}

fn device_id_from_public_key_hex(public_key: &str) -> String {
    let public_key_bytes = decode_hex(public_key).unwrap_or_default();
    let mut hasher = Hasher::new();
    hasher.update(DEVICE_ID_CONTEXT);
    hasher.update(&public_key_bytes);
    format!("D{}", encode_base32_no_pad(hasher.finalize().as_bytes()))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);

    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }

    out
}

fn decode_hex(input: &str) -> Result<Zeroizing<Vec<u8>>> {
    if !input.len().is_multiple_of(2) {
        return Err(anyhow!("hex value has an invalid length").into());
    }

    let mut bytes = Zeroizing::new(Vec::with_capacity(input.len() / 2));
    let chars = input.as_bytes().chunks_exact(2);
    for pair in chars {
        let high = decode_hex_nibble(pair[0])?;
        let low = decode_hex_nibble(pair[1])?;
        bytes.push((high << 4) | low);
    }

    Ok(bytes)
}

fn decode_hex_nibble(value: u8) -> Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => Err(anyhow!("hex value contains invalid characters").into()),
    }
}

fn encode_base32_no_pad(bytes: &[u8]) -> String {
    let mut output = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u16 = 0;
    let mut bits: u8 = 0;

    for byte in bytes {
        buffer = (buffer << 8) | u16::from(*byte);
        bits += 8;

        while bits >= 5 {
            let shift = bits - 5;
            let index = ((buffer >> shift) & 0x1f) as usize;
            output.push(BASE32_ALPHABET[index] as char);
            bits -= 5;
            buffer &= (1 << bits) - 1;
        }
    }

    if bits > 0 {
        let index = ((buffer << (5 - bits)) & 0x1f) as usize;
        output.push(BASE32_ALPHABET[index] as char);
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("ecopaste-sync-identity-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn load_or_create_reuses_existing_identity() {
        let dir = TempDir::new();
        let store = IdentityStore::for_root(dir.path().to_path_buf());

        let first = store.load_or_create().unwrap();
        let second = store.load_or_create().unwrap();

        assert_eq!(first.device_id, second.device_id);
        assert_eq!(first.public_key, second.public_key);
        assert_eq!(first.algorithm, KEY_ALGORITHM);
        assert!(first.device_id.starts_with('D'));
    }

    #[test]
    fn load_existing_does_not_create_identity() {
        let dir = TempDir::new();
        let store = IdentityStore::for_root(dir.path().to_path_buf());

        assert!(store.load_existing().unwrap().is_none());
        assert!(!dir.path().join(IDENTITY_FILENAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn created_identity_file_is_user_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let store = IdentityStore::for_root(dir.path().to_path_buf());

        store.load_or_create().unwrap();

        let mode = fs::metadata(dir.path().join(IDENTITY_FILENAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn invalid_keypair_is_rejected() {
        let dir = TempDir::new();
        let path = dir.path().join(IDENTITY_FILENAME);
        let mut identity = generate_identity();
        identity.public_key = encode_hex(&[7; 32]);
        fs::write(&path, serde_json::to_string_pretty(&identity).unwrap()).unwrap();

        let store = IdentityStore::for_root(dir.path().to_path_buf());

        assert!(store.load_or_create().is_err());
    }

    #[test]
    fn base32_encoding_has_no_padding() {
        assert_eq!(encode_base32_no_pad(b"f"), "MY");
        assert_eq!(encode_base32_no_pad(b"fo"), "MZXQ");
        assert_eq!(encode_base32_no_pad(b"foo"), "MZXW6");
    }
}

//! Blob transfer contracts for image resources.
//!
//! Sync deltas carry image metadata first. The actual PNG bytes move through
//! blob offer/request/chunk messages and are stored with the existing
//! `ImageStore` layout, so preview and writeback paths keep working unchanged.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::clipboard::{ImagePayload, ImageStore};
use crate::core::{AppError, Result};
use crate::db::models::{ClipboardItem, ClipboardKind};

pub const IMAGE_PNG_MEDIA_TYPE: &str = "image/png";
pub const DEFAULT_BLOB_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_BLOB_CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_IMAGE_BLOB_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobTransferLimits {
    pub max_blob_bytes: usize,
    pub max_chunk_bytes: usize,
}

impl Default for BlobTransferLimits {
    fn default() -> Self {
        Self {
            max_blob_bytes: MAX_IMAGE_BLOB_BYTES,
            max_chunk_bytes: MAX_BLOB_CHUNK_BYTES,
        }
    }
}

#[derive(Clone, Default)]
pub struct BlobCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl BlobCancelToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn ensure_active(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(AppError::Other(anyhow!("sync blob transfer was cancelled")));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImageBlobManifest {
    pub digest: String,
    pub file_name: String,
    pub media_type: String,
    pub size: i64,
    pub width: i64,
    pub height: i64,
    pub chunk_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlobOfferPayload {
    pub transfer_id: String,
    pub sync_item_id: String,
    pub manifest: ImageBlobManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlobRequestPayload {
    pub transfer_id: String,
    pub digest: String,
    pub offset: i64,
    pub length: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlobChunkPayload {
    pub transfer_id: String,
    pub digest: String,
    pub offset: i64,
    pub total_size: i64,
    pub data: Vec<u8>,
    pub is_final: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BlobCancelPayload {
    pub transfer_id: String,
    pub digest: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreBlobOutcome {
    Stored { file_name: String },
    AlreadyPresent { file_name: String },
}

pub fn image_manifest_for_item(
    store: &ImageStore,
    item: &ClipboardItem,
) -> Result<Option<ImageBlobManifest>> {
    if item.kind != ClipboardKind::Image {
        return Ok(None);
    }

    let bytes = store.read_origin(&item.content)?;
    let digest = digest_hex(&bytes);
    let file_name = image_file_name(&digest);
    if item.content != file_name {
        return Err(AppError::Other(anyhow!(
            "sync image file name does not match its digest"
        )));
    }

    Ok(Some(ImageBlobManifest {
        digest,
        file_name,
        media_type: IMAGE_PNG_MEDIA_TYPE.to_owned(),
        size: bytes.len() as i64,
        width: item.width.unwrap_or_default(),
        height: item.height.unwrap_or_default(),
        chunk_size: DEFAULT_BLOB_CHUNK_BYTES as i64,
    }))
}

pub fn blob_offer(sync_item_id: &str, manifest: ImageBlobManifest) -> BlobOfferPayload {
    BlobOfferPayload {
        transfer_id: Uuid::new_v4().to_string(),
        sync_item_id: sync_item_id.to_owned(),
        manifest,
    }
}

pub fn next_blob_request(
    store: &ImageStore,
    offer: &BlobOfferPayload,
    limits: BlobTransferLimits,
) -> Result<Option<BlobRequestPayload>> {
    validate_manifest(&offer.manifest, limits)?;
    if has_compatible_image_blob(store, &offer.manifest)? {
        return Ok(None);
    }

    Ok(Some(BlobRequestPayload {
        transfer_id: offer.transfer_id.clone(),
        digest: offer.manifest.digest.clone(),
        offset: 0,
        length: offer
            .manifest
            .chunk_size
            .min(limits.max_chunk_bytes as i64)
            .min(offer.manifest.size),
    }))
}

pub fn build_chunk(
    store: &ImageStore,
    request: &BlobRequestPayload,
    limits: BlobTransferLimits,
    cancel: &BlobCancelToken,
) -> Result<BlobChunkPayload> {
    cancel.ensure_active()?;
    validate_request(request, limits)?;

    let file_name = image_file_name(&request.digest);
    let bytes = store.read_origin(&file_name)?;
    validate_digest(&bytes, &request.digest)?;

    let offset = request.offset as usize;
    let length = request.length as usize;
    let end = offset.saturating_add(length).min(bytes.len());
    if offset >= bytes.len() {
        return Err(AppError::Other(anyhow!(
            "sync blob chunk offset is outside the source blob"
        )));
    }

    let data = bytes[offset..end].to_vec();
    Ok(BlobChunkPayload {
        transfer_id: request.transfer_id.clone(),
        digest: request.digest.clone(),
        offset: request.offset,
        total_size: bytes.len() as i64,
        is_final: end == bytes.len(),
        data,
    })
}

pub fn store_received_image(
    store: &ImageStore,
    manifest: &ImageBlobManifest,
    bytes: &[u8],
    limits: BlobTransferLimits,
    cancel: &BlobCancelToken,
) -> Result<StoreBlobOutcome> {
    cancel.ensure_active()?;
    validate_manifest(manifest, limits)?;
    if has_compatible_image_blob(store, manifest)? {
        return Ok(StoreBlobOutcome::AlreadyPresent {
            file_name: manifest.file_name.clone(),
        });
    }

    validate_blob_bytes(manifest, bytes, limits)?;
    let stored = store.store(&ImagePayload {
        bytes: bytes.to_vec(),
        width: manifest.width as u32,
        height: manifest.height as u32,
    })?;
    if stored.file_name != manifest.file_name {
        return Err(AppError::Other(anyhow!(
            "received sync image did not store under the expected digest"
        )));
    }

    Ok(StoreBlobOutcome::Stored {
        file_name: stored.file_name,
    })
}

#[derive(Debug, Clone)]
pub struct BlobAssembler {
    manifest: ImageBlobManifest,
    bytes: Vec<u8>,
}

impl BlobAssembler {
    pub fn new(manifest: ImageBlobManifest, limits: BlobTransferLimits) -> Result<Self> {
        validate_manifest(&manifest, limits)?;
        Ok(Self {
            manifest,
            bytes: Vec::new(),
        })
    }

    pub fn next_request(
        &self,
        transfer_id: &str,
        limits: BlobTransferLimits,
    ) -> Option<BlobRequestPayload> {
        if self.bytes.len() >= self.manifest.size as usize {
            return None;
        }

        let remaining = self.manifest.size - self.bytes.len() as i64;
        Some(BlobRequestPayload {
            transfer_id: transfer_id.to_owned(),
            digest: self.manifest.digest.clone(),
            offset: self.bytes.len() as i64,
            length: remaining
                .min(self.manifest.chunk_size)
                .min(limits.max_chunk_bytes as i64),
        })
    }

    pub fn push_chunk(
        &mut self,
        chunk: &BlobChunkPayload,
        limits: BlobTransferLimits,
        cancel: &BlobCancelToken,
    ) -> Result<bool> {
        cancel.ensure_active()?;
        validate_chunk(chunk, &self.manifest, limits)?;
        if chunk.offset != self.bytes.len() as i64 {
            return Err(AppError::Other(anyhow!(
                "sync blob chunk offset does not match the receive cursor"
            )));
        }

        self.bytes.extend_from_slice(&chunk.data);
        if self.bytes.len() > self.manifest.size as usize {
            return Err(AppError::Other(anyhow!(
                "sync blob transfer exceeded the manifest size"
            )));
        }

        Ok(self.bytes.len() == self.manifest.size as usize)
    }

    pub fn finish(
        self,
        store: &ImageStore,
        limits: BlobTransferLimits,
        cancel: &BlobCancelToken,
    ) -> Result<StoreBlobOutcome> {
        if self.bytes.len() != self.manifest.size as usize {
            return Err(AppError::Other(anyhow!("sync blob transfer is incomplete")));
        }

        store_received_image(store, &self.manifest, &self.bytes, limits, cancel)
    }
}

pub fn validate_manifest(manifest: &ImageBlobManifest, limits: BlobTransferLimits) -> Result<()> {
    if manifest.media_type != IMAGE_PNG_MEDIA_TYPE {
        return Err(AppError::Other(anyhow!(
            "sync image media type is not supported"
        )));
    }

    if manifest.digest.len() != 64
        || !manifest
            .digest
            .bytes()
            .all(|value| value.is_ascii_hexdigit())
    {
        return Err(AppError::Other(anyhow!("sync image digest is invalid")));
    }

    if manifest.file_name != image_file_name(&manifest.digest) {
        return Err(AppError::Other(anyhow!(
            "sync image file name does not match its digest"
        )));
    }

    if manifest.size <= 0 || manifest.size as usize > limits.max_blob_bytes {
        return Err(AppError::Other(anyhow!("sync image size is not allowed")));
    }

    if manifest.width <= 0 || manifest.height <= 0 {
        return Err(AppError::Other(anyhow!(
            "sync image dimensions are invalid"
        )));
    }

    if manifest.chunk_size <= 0 || manifest.chunk_size as usize > limits.max_chunk_bytes {
        return Err(AppError::Other(anyhow!(
            "sync image chunk size is not allowed"
        )));
    }

    Ok(())
}

fn validate_request(request: &BlobRequestPayload, limits: BlobTransferLimits) -> Result<()> {
    if request.offset < 0 || request.length <= 0 || request.length as usize > limits.max_chunk_bytes
    {
        return Err(AppError::Other(anyhow!(
            "sync blob request range is invalid"
        )));
    }

    Ok(())
}

fn validate_chunk(
    chunk: &BlobChunkPayload,
    manifest: &ImageBlobManifest,
    limits: BlobTransferLimits,
) -> Result<()> {
    if chunk.digest != manifest.digest || chunk.total_size != manifest.size {
        return Err(AppError::Other(anyhow!(
            "sync blob chunk does not match the manifest"
        )));
    }

    if chunk.offset < 0 || chunk.data.is_empty() || chunk.data.len() > limits.max_chunk_bytes {
        return Err(AppError::Other(anyhow!("sync blob chunk range is invalid")));
    }

    Ok(())
}

fn validate_blob_bytes(
    manifest: &ImageBlobManifest,
    bytes: &[u8],
    limits: BlobTransferLimits,
) -> Result<()> {
    if bytes.len() != manifest.size as usize || bytes.len() > limits.max_blob_bytes {
        return Err(AppError::Other(anyhow!(
            "sync image bytes do not match the manifest size"
        )));
    }

    validate_digest(bytes, &manifest.digest)
}

fn validate_digest(bytes: &[u8], expected_digest: &str) -> Result<()> {
    let actual = digest_hex(bytes);
    if actual != expected_digest {
        return Err(AppError::Other(anyhow!(
            "sync image digest does not match the manifest"
        )));
    }

    Ok(())
}

fn has_compatible_image_blob(store: &ImageStore, manifest: &ImageBlobManifest) -> Result<bool> {
    if !store.has_origin(&manifest.file_name) {
        return Ok(false);
    }

    let bytes = store.read_origin(&manifest.file_name)?;
    Ok(bytes.len() == manifest.size as usize && digest_hex(&bytes) == manifest.digest)
}

fn image_file_name(digest: &str) -> String {
    format!("{digest}.png")
}

fn digest_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::items::content_hash;
    use crate::db::models::Platform;
    use chrono::Utc;

    fn temp_store() -> (TempDir, ImageStore) {
        let dir = TempDir::new();
        let store = ImageStore::for_test(dir.path().join("resources").join("clipboard-images"));
        (dir, store)
    }

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        use std::io::Cursor;
        let buf = image::RgbaImage::from_pixel(w, h, image::Rgba([12, 34, 56, 255]));
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buf)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn image_item(store: &ImageStore) -> ClipboardItem {
        let bytes = sample_png(32, 24);
        let stored = store
            .store(&ImagePayload {
                bytes,
                width: 32,
                height: 24,
            })
            .unwrap();
        ClipboardItem {
            id: "image-item".to_owned(),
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
            created_at: Utc::now(),
            updated_at: Utc::now(),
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

    #[test]
    fn image_manifest_matches_image_store_digest_layout() {
        let (_dir, store) = temp_store();
        let item = image_item(&store);

        let manifest = image_manifest_for_item(&store, &item).unwrap().unwrap();

        assert_eq!(manifest.file_name, item.content);
        assert_eq!(manifest.media_type, IMAGE_PNG_MEDIA_TYPE);
        assert_eq!(manifest.width, 32);
        assert_eq!(manifest.height, 24);
        assert!(manifest.size > 0);
    }

    #[test]
    fn request_is_skipped_when_blob_already_exists() {
        let (_dir, store) = temp_store();
        let item = image_item(&store);
        let manifest = image_manifest_for_item(&store, &item).unwrap().unwrap();
        let offer = blob_offer("sync-item", manifest);

        assert!(
            next_blob_request(&store, &offer, BlobTransferLimits::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn chunk_roundtrip_stores_received_image() {
        let (_source_dir, source_store) = temp_store();
        let (_target_dir, target_store) = temp_store();
        let item = image_item(&source_store);
        let mut manifest = image_manifest_for_item(&source_store, &item)
            .unwrap()
            .unwrap();
        let limits = BlobTransferLimits {
            max_blob_bytes: MAX_IMAGE_BLOB_BYTES,
            max_chunk_bytes: 20,
        };
        manifest.chunk_size = 20;
        let offer = blob_offer("sync-item", manifest.clone());
        let cancel = BlobCancelToken::default();
        let mut assembler = BlobAssembler::new(manifest.clone(), limits).unwrap();

        while let Some(request) = assembler.next_request(&offer.transfer_id, limits) {
            let chunk = build_chunk(&source_store, &request, limits, &cancel).unwrap();
            assembler.push_chunk(&chunk, limits, &cancel).unwrap();
        }

        let outcome = assembler.finish(&target_store, limits, &cancel).unwrap();
        assert_eq!(
            outcome,
            StoreBlobOutcome::Stored {
                file_name: manifest.file_name.clone()
            }
        );
        assert!(target_store.has_origin(&manifest.file_name));
        assert_eq!(
            source_store.read_origin(&manifest.file_name).unwrap(),
            target_store.read_origin(&manifest.file_name).unwrap()
        );
    }

    #[test]
    fn size_limits_and_cancellation_are_enforced() {
        let (_dir, store) = temp_store();
        let item = image_item(&store);
        let manifest = image_manifest_for_item(&store, &item).unwrap().unwrap();
        let tiny_limits = BlobTransferLimits {
            max_blob_bytes: 1,
            max_chunk_bytes: MAX_BLOB_CHUNK_BYTES,
        };

        assert!(validate_manifest(&manifest, tiny_limits).is_err());

        let cancel = BlobCancelToken::default();
        cancel.cancel();
        assert!(store_received_image(
            &store,
            &manifest,
            &store.read_origin(&manifest.file_name).unwrap(),
            BlobTransferLimits::default(),
            &cancel,
        )
        .is_err());
    }

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("ecopaste-sync-blob-{}", uuid::Uuid::new_v4()));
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

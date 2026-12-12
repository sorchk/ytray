//! Self-update of the Linux desktop build.
//!
//! The update flow mirrors the Windows one (`windows/src/Core/AppUpdateService.cs`):
//!
//! 1. fetch `https://aliyun-oss.yaklang.com/ytray/latest.json`,
//! 2. validate the manifest and pick the Linux AppImage asset,
//! 3. download the asset and verify its Ed25519 signature, its SHA-256 and its size,
//! 4. replace the running executable atomically.
//!
//! The verification order is fixed and every failure keeps the installed
//! version untouched: Ed25519 signature, then SHA-256, then size, then the
//! atomic replacement.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The manifest published by the release pipeline.
pub const MANIFEST_URL: &str = "https://aliyun-oss.yaklang.com/ytray/latest.json";

/// The public key of the release signing key, embedded at build time.
const EMBEDDED_PUBLIC_KEY: &str = include_str!("../../../resources/updates/ed25519-public-key.txt");

/// The architecture of the published Linux AppImage.
const LINUX_ARCHITECTURE: &str = "amd64";

/// The kind of the published Linux asset.
const LINUX_ASSET_KIND: &str = "appimage";

/// The base URL the release assets are published under.
const ASSET_BASE_URL: &str = "https://aliyun-oss.yaklang.com/ytray";

/// The largest asset that is accepted (512 MiB, like the Windows client).
const MAX_ASSET_SIZE: u64 = 512 * 1024 * 1024;

/// The longest release notes text that is accepted (like the Windows client).
const MAX_RELEASE_NOTES_TEXT: usize = 32000;

/// The release notes URL the release pipeline writes into the manifest.
const RELEASE_NOTES_URL_PREFIX: &str = "https://github.com/yaklang/ytray/releases/tag/v";

/// The gzip magic bytes; a response that starts with them is not usable.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// The failures of the update flow.
///
/// The Windows client reports the same situations as `InvalidDataException`;
/// the messages are kept in the same style so that both clients read alike.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// The manifest could not be parsed.
    #[error("更新清单格式无效")]
    InvalidManifest,
    /// The asset metadata could not be parsed.
    #[error("更新包校验信息无效")]
    InvalidAsset,
    /// The public key is not valid base64.
    #[error("signature verification failed: the public key is not valid base64")]
    InvalidPublicKey,
    /// The public key does not have the length of an Ed25519 key.
    #[error("signature verification failed: the public key is not 32 bytes long")]
    InvalidPublicKeyLength,
    /// The signature is not valid base64.
    #[error("signature verification failed: the signature is not valid base64")]
    InvalidSignatureEncoding,
    /// The signature does not have the length of an Ed25519 signature.
    #[error("signature verification failed: the signature is not 64 bytes long")]
    InvalidSignatureLength,
    /// The signature does not match the payload.
    #[error("signature verification failed: the signature does not match the payload")]
    InvalidSignature,
    /// The payload does not have the announced SHA-256.
    #[error("sha256 mismatch: the downloaded payload does not match the announced digest")]
    Sha256Mismatch,
    /// The payload does not have the announced size.
    #[error("size mismatch: the downloaded payload does not match the announced size")]
    SizeMismatch,
    /// The server answered with a gzip compressed body.
    #[error("the server returned a gzip compressed body that could not be used")]
    GzipResponse,
    /// The download failed.
    #[error("the download failed")]
    DownloadFailed,
}

/// One asset of the release manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAsset {
    /// The platform the asset is built for (`linux`).
    pub platform: String,
    /// The architecture the asset is built for (`amd64`).
    pub architecture: String,
    /// The kind of the asset (`appimage`).
    pub kind: String,
    /// The file name of the asset.
    pub filename: String,
    /// The download URL of the asset.
    pub url: String,
    /// The SHA-256 of the asset, lowercase hex.
    pub sha256: String,
    /// The size of the asset in bytes.
    pub size: u64,
    /// The base64 Ed25519 signature of the payload bytes.
    ///
    /// The field is missing from the manifests of the other platforms, so an
    /// absent signature is read as an empty one.
    #[serde(default)]
    pub signature: String,
}

/// The release manifest (`latest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    /// The version of the manifest schema; only `1` exists.
    pub schema_version: u32,
    /// The product the manifest belongs to.
    pub product: String,
    /// The released version.
    pub version: String,
    /// The published assets.
    #[serde(default)]
    pub assets: Vec<UpdateAsset>,
    /// The URL of the release notes.
    #[serde(default)]
    pub release_notes: Option<String>,
    /// The release notes themselves.
    #[serde(default)]
    pub release_notes_text: Option<String>,
}

/// The embedded update public key.
///
/// It is the content of `resources/updates/ed25519-public-key.txt` without
/// whitespace: the base64 encoded raw Ed25519 public key that also signs the
/// macOS appcast and the Windows update feed.
pub fn embedded_public_key() -> &'static str {
    EMBEDDED_PUBLIC_KEY.trim()
}

/// Read an update public key from a file.
///
/// The file holds the base64 encoded raw Ed25519 public key; whitespace around
/// it is removed.
pub fn read_public_key(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("cannot read the update public key {}", path.display()))?;
    let key = text.trim().to_string();
    decode_public_key(&key)?;
    Ok(key)
}

/// Select the Linux AppImage asset of a manifest.
///
/// Exactly one asset has to match; no asset or more than one asset means that
/// there is nothing to update to, the same rule the Windows client uses.
pub fn select_linux_asset(manifest: &ReleaseManifest) -> Option<&UpdateAsset> {
    let mut matches = manifest.assets.iter().filter(|asset| {
        asset.platform == "linux"
            && asset.architecture == LINUX_ARCHITECTURE
            && asset.kind == LINUX_ASSET_KIND
    });
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

/// Verify the Ed25519 signature of a payload.
///
/// `public_key_b64` is the base64 encoded raw Ed25519 public key and
/// `signature_b64` the base64 encoded signature of the raw `payload` bytes.
pub fn verify_asset_signature(
    public_key_b64: &str,
    payload: &[u8],
    signature_b64: &str,
) -> Result<()> {
    let key = decode_public_key(public_key_b64)?;
    let signature = decode_signature(signature_b64)?;
    let verifying_key =
        VerifyingKey::from_bytes(&key).map_err(|_| UpdateError::InvalidPublicKeyLength)?;
    verifying_key
        .verify_strict(payload, &signature)
        .map_err(|_| UpdateError::InvalidSignature)?;
    Ok(())
}

/// Check whether a published version is newer than the running one.
///
/// The versions are compared segment by segment; a release is newer than its
/// own prerelease.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let (candidate_release, candidate_pre) = split_prerelease(candidate);
    let (current_release, current_pre) = split_prerelease(current);
    let candidate_numbers = parse_version(candidate_release);
    let current_numbers = parse_version(current_release);
    match (candidate_numbers, current_numbers) {
        (Some(candidate_numbers), Some(current_numbers)) => {
            if candidate_numbers != current_numbers {
                return candidate_numbers > current_numbers;
            }
            match (candidate_pre, current_pre) {
                (None, None) => false,
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (Some(candidate_pre), Some(current_pre)) => candidate_pre > current_pre,
            }
        }
        // An unparsable version never replaces a running one.
        _ => false,
    }
}

/// Validate a release manifest.
///
/// The rules are the ones of the Windows client (`ValidateManifest`): the
/// schema version, the product, the shape of the version, the release notes
/// URL and the length of the release notes text.
pub fn validate_manifest(manifest: &ReleaseManifest) -> Result<()> {
    if manifest.schema_version != 1
        || manifest.product != "ytray"
        || !is_valid_version(&manifest.version)
    {
        return Err(UpdateError::InvalidManifest.into());
    }
    if let Some(release_notes) = &manifest.release_notes {
        if release_notes != &format!("{RELEASE_NOTES_URL_PREFIX}{}", manifest.version) {
            return Err(UpdateError::InvalidManifest.into());
        }
    }
    if manifest
        .release_notes_text
        .as_ref()
        .map(|text| text.len() > MAX_RELEASE_NOTES_TEXT)
        .unwrap_or(false)
    {
        return Err(UpdateError::InvalidManifest.into());
    }
    Ok(())
}

/// Validate the metadata of the Linux asset.
///
/// The rules are the ones of the Windows client (`ValidateAsset`): the file
/// name, the download URL, the size and the SHA-256 of the asset.
pub fn validate_asset(asset: &UpdateAsset, version: &str, architecture: &str) -> Result<()> {
    let filename = format!("YTray-{version}-linux-{architecture}.AppImage");
    let url = format!("{ASSET_BASE_URL}/{version}/{filename}");
    if asset.filename != filename
        || asset.url != url
        || asset.size == 0
        || asset.size >= MAX_ASSET_SIZE
        || !is_lowercase_sha256(&asset.sha256)
    {
        return Err(UpdateError::InvalidAsset.into());
    }
    Ok(())
}

/// Check whether a newer release is published.
///
/// The manifest is fetched, validated and the Linux AppImage asset is
/// selected; an asset is only reported when its version is newer than
/// `current_version`.
pub async fn check_for_update(
    client: &reqwest::Client,
    current_version: &str,
) -> Result<Option<UpdateAsset>> {
    check_for_update_from(client, MANIFEST_URL, current_version).await
}

/// Check whether a newer release is published in the manifest at `manifest_url`.
///
/// The URL is a parameter so that the flow can be exercised against a local
/// server; [`check_for_update`] uses the published manifest.
pub async fn check_for_update_from(
    client: &reqwest::Client,
    manifest_url: &str,
    current_version: &str,
) -> Result<Option<UpdateAsset>> {
    let body = fetch(client, manifest_url).await?;
    let manifest = parse_manifest(&body)?;
    validate_manifest(&manifest)?;
    let asset = match select_linux_asset(&manifest) {
        Some(asset) => asset.clone(),
        None => return Ok(None),
    };
    validate_asset(&asset, &manifest.version, LINUX_ARCHITECTURE)?;
    if !is_newer_version(&manifest.version, current_version) {
        return Ok(None);
    }
    Ok(Some(asset))
}

/// Download an asset and verify it.
///
/// The payload is downloaded into a temporary file and verified in the fixed
/// order: the Ed25519 signature first, then the SHA-256, then the size. The
/// temporary file is returned; the running executable is **not** replaced
/// here, that is [`replace_current_binary`].
///
/// Every failure removes the temporary file and keeps the installed version.
pub async fn download_and_verify(
    client: &reqwest::Client,
    asset: &UpdateAsset,
    public_key_b64: &str,
) -> Result<PathBuf> {
    let body = fetch(client, &asset.url).await?;
    let path = write_temporary_file(&body)?;
    let verified = verify_downloaded(&path, asset, public_key_b64);
    if let Err(error) = verified {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Replace the running executable with a downloaded one.
///
/// The download is copied into a temporary file next to the executable, flushed
/// to disk and renamed over the executable. Renaming over a running executable
/// is allowed on Linux, the running process keeps the old inode.
///
/// A failure removes the temporary file and keeps the installed executable.
pub fn replace_current_binary(downloaded: &Path) -> Result<()> {
    let executable =
        std::env::current_exe().context("cannot determine the path of the running executable")?;
    replace_binary_at(&executable, downloaded)
}

/// Replace the executable at `target` with the downloaded file.
///
/// This is the part of [`replace_current_binary`] that does not depend on the
/// running process, so that it can be exercised against a temporary file.
pub fn replace_binary_at(target: &Path, downloaded: &Path) -> Result<()> {
    let directory = target
        .parent()
        .ok_or_else(|| anyhow!("the executable {} has no directory", target.display()))?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("the executable {} has no file name", target.display()))?;
    let temporary = directory.join(format!(".{file_name}.new.{}", std::process::id()));

    let result = (|| -> Result<()> {
        fs::copy(downloaded, &temporary).with_context(|| {
            format!(
                "cannot copy the download {} to {}",
                downloaded.display(),
                temporary.display()
            )
        })?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("cannot make {} executable", temporary.display()))?;
        let file = fs::File::open(&temporary)
            .with_context(|| format!("cannot open {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("cannot flush {} to disk", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, target).with_context(|| {
            format!(
                "cannot replace {} with the downloaded update",
                target.display()
            )
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Verify a downloaded file against the metadata of its asset.
///
/// The order is fixed: signature, SHA-256, size.
fn verify_downloaded(path: &Path, asset: &UpdateAsset, public_key_b64: &str) -> Result<()> {
    let payload = fs::read(path)
        .with_context(|| format!("cannot read the downloaded file {}", path.display()))?;
    verify_asset_signature(public_key_b64, &payload, &asset.signature)?;
    let digest = hex::encode(Sha256::digest(&payload));
    if digest != asset.sha256 {
        return Err(UpdateError::Sha256Mismatch.into());
    }
    if payload.len() as u64 != asset.size {
        return Err(UpdateError::SizeMismatch.into());
    }
    Ok(())
}

/// Fetch a URL and return the body.
///
/// The request asks for an uncompressed body; a gzip body is rejected with a
/// diagnosable error instead of being parsed as JSON.
async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .map_err(|_| UpdateError::DownloadFailed)?
        .error_for_status()
        .map_err(|_| UpdateError::DownloadFailed)?;
    let body = response
        .bytes()
        .await
        .map_err(|_| UpdateError::DownloadFailed)?
        .to_vec();
    if body.len() >= GZIP_MAGIC.len() && body[..GZIP_MAGIC.len()] == GZIP_MAGIC {
        return Err(UpdateError::GzipResponse.into());
    }
    Ok(body)
}

/// Parse a release manifest.
fn parse_manifest(body: &[u8]) -> Result<ReleaseManifest> {
    match serde_json::from_slice::<ReleaseManifest>(body) {
        Ok(manifest) => Ok(manifest),
        Err(_) => Err(UpdateError::InvalidManifest.into()),
    }
}

/// Write a payload into a temporary file and return its path.
fn write_temporary_file(body: &[u8]) -> Result<PathBuf> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let path =
        std::env::temp_dir().join(format!("ytray-update-{}-{unique}.part", std::process::id()));
    let mut file = fs::File::create(&path)
        .with_context(|| format!("cannot create the temporary file {}", path.display()))?;
    file.write_all(body)
        .with_context(|| format!("cannot write the temporary file {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("cannot flush {} to disk", path.display()))?;
    Ok(path)
}

/// Decode the base64 encoded raw Ed25519 public key.
fn decode_public_key(public_key_b64: &str) -> Result<[u8; 32]> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(public_key_b64.trim())
        .map_err(|_| UpdateError::InvalidPublicKey)?;
    match <[u8; 32]>::try_from(bytes) {
        Ok(key) => Ok(key),
        Err(_) => Err(UpdateError::InvalidPublicKeyLength.into()),
    }
}

/// Decode the base64 encoded Ed25519 signature.
fn decode_signature(signature_b64: &str) -> Result<Signature> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(signature_b64.trim())
        .map_err(|_| UpdateError::InvalidSignatureEncoding)?;
    match <[u8; 64]>::try_from(bytes) {
        Ok(signature) => Ok(Signature::from_bytes(&signature)),
        Err(_) => Err(UpdateError::InvalidSignatureLength.into()),
    }
}

/// Whether a version has the `X.Y.Z` shape the release pipeline writes.
fn is_valid_version(version: &str) -> bool {
    let mut segments = version.split('.');
    for _ in 0..3 {
        match segments.next() {
            Some(segment) if is_version_segment(segment) => {}
            _ => return false,
        }
    }
    segments.next().is_none()
}

/// Whether a version segment is a number without a leading zero.
fn is_version_segment(segment: &str) -> bool {
    if segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    segment == "0" || !segment.starts_with('0')
}

/// Whether a digest is 64 lowercase hex characters.
fn is_lowercase_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Split a version into its release part and its prerelease part.
fn split_prerelease(version: &str) -> (&str, Option<&str>) {
    match version.split_once('-') {
        Some((release, prerelease)) => (release, Some(prerelease)),
        None => (version, None),
    }
}

/// Parse the numeric segments of a version.
fn parse_version(version: &str) -> Option<Vec<u64>> {
    let mut numbers = Vec::new();
    for segment in version.split('.') {
        if segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        numbers.push(segment.parse::<u64>().ok()?);
    }
    if numbers.is_empty() {
        return None;
    }
    Some(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::routing::get;
    use axum::Router;
    use ed25519_dalek::{Signer, SigningKey};

    /// The public key of the fixture key pair (`[7u8; 32]`), base64 encoded.
    const FIXTURE_PUBLIC_KEY_B64: &str = "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";

    /// The Ed25519 signature of `b"hello"` under the fixture key pair, base64
    /// encoded. The bytes are pinned: the fixture test does not sign and
    /// verify with the same key, it verifies these exact bytes.
    const FIXTURE_SIGNATURE_B64: &str =
        "NZoxWSDZVBw8wqHdGDnz5AvyM1ih2TpuvYMDwDEM61Al5nkiKrAWtNgixQAeeH4AwM6qasPG6AJIqUS9RxBPDA==";

    /// A different, valid Ed25519 public key (the one shipped in the repo).
    const OTHER_PUBLIC_KEY_B64: &str = "u54fJX+eTIhX39k2ZTQ9VHK0Ix/EaezDhov9kgW3ib0=";

    /// The fixture payload.
    const FIXTURE_PAYLOAD: &[u8] = b"hello";

    fn asset(platform: &str, architecture: &str, kind: &str) -> UpdateAsset {
        UpdateAsset {
            platform: platform.to_string(),
            architecture: architecture.to_string(),
            kind: kind.to_string(),
            filename: format!("YTray-0.2.0-linux-{architecture}.AppImage"),
            url: "https://aliyun-oss.yaklang.com/ytray/0.2.0/YTray-0.2.0-linux-amd64.AppImage"
                .to_string(),
            sha256: "a".repeat(64),
            size: 42,
            signature: String::new(),
        }
    }

    fn manifest(version: &str, assets: Vec<UpdateAsset>) -> ReleaseManifest {
        ReleaseManifest {
            schema_version: 1,
            product: "ytray".to_string(),
            version: version.to_string(),
            assets,
            release_notes: Some(format!(
                "https://github.com/yaklang/ytray/releases/tag/v{version}"
            )),
            release_notes_text: Some("- first release".to_string()),
        }
    }

    fn valid_asset() -> UpdateAsset {
        asset_for("0.2.0")
    }

    /// A valid Linux asset of the given release.
    fn asset_for(version: &str) -> UpdateAsset {
        UpdateAsset {
            platform: "linux".to_string(),
            architecture: "amd64".to_string(),
            kind: "appimage".to_string(),
            filename: format!("YTray-{version}-linux-amd64.AppImage"),
            url: format!(
                "https://aliyun-oss.yaklang.com/ytray/{version}/YTray-{version}-linux-amd64.AppImage"
            ),
            sha256: "a".repeat(64),
            size: 42,
            signature: String::new(),
        }
    }

    /// Sign `payload` with the fixture key pair.
    fn sign_fixture(payload: &[u8]) -> String {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let signature = key.sign(payload);
        base64::engine::general_purpose::STANDARD.encode(signature.to_bytes())
    }

    /// Serve `body` at `/asset` on a local HTTP server.
    async fn serve_bytes(body: Vec<u8>) -> String {
        let app = Router::new().route(
            "/asset",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    /// Serve `body` at `/manifest.json` on a local HTTP server.
    async fn serve_manifest(body: Vec<u8>) -> String {
        let app = Router::new().route(
            "/manifest.json",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    // --- select_linux_asset -------------------------------------------------

    #[test]
    fn selects_only_the_linux_appimage_asset() {
        let manifest = manifest(
            "0.2.0",
            vec![
                asset("darwin", "arm64", "dmg"),
                asset("windows", "amd64", "setup"),
                asset("linux", "amd64", "deb"),
                UpdateAsset {
                    filename: "YTray-0.2.0-linux-amd64.AppImage".to_string(),
                    ..asset("linux", "amd64", "appimage")
                },
            ],
        );
        let selected = select_linux_asset(&manifest).expect("asset");
        assert_eq!(selected.filename, "YTray-0.2.0-linux-amd64.AppImage");
    }

    #[test]
    fn selects_nothing_when_the_manifest_has_no_linux_asset() {
        let manifest = manifest(
            "0.2.0",
            vec![
                asset("darwin", "arm64", "dmg"),
                asset("linux", "amd64", "deb"),
                asset("linux", "arm64", "appimage"),
            ],
        );
        assert!(select_linux_asset(&manifest).is_none());
    }

    #[test]
    fn selects_nothing_when_two_appimage_assets_match() {
        let manifest = manifest(
            "0.2.0",
            vec![
                UpdateAsset {
                    filename: "YTray-0.2.0-linux-amd64.AppImage".to_string(),
                    ..asset("linux", "amd64", "appimage")
                },
                UpdateAsset {
                    filename: "YTray-0.2.0-linux-amd64-2.AppImage".to_string(),
                    ..asset("linux", "amd64", "appimage")
                },
            ],
        );
        assert!(select_linux_asset(&manifest).is_none());
    }

    // --- verify_asset_signature ---------------------------------------------

    #[test]
    fn verifies_the_pinned_fixture_signature() {
        assert!(verify_asset_signature(
            FIXTURE_PUBLIC_KEY_B64,
            FIXTURE_PAYLOAD,
            FIXTURE_SIGNATURE_B64
        )
        .is_ok());
    }

    #[test]
    fn rejects_a_tampered_payload() {
        let mut tampered = FIXTURE_PAYLOAD.to_vec();
        tampered[0] ^= 0xff;
        let error =
            verify_asset_signature(FIXTURE_PUBLIC_KEY_B64, &tampered, FIXTURE_SIGNATURE_B64)
                .expect_err("tampered payload must not verify");
        assert!(format!("{error}").contains("signature"));
    }

    #[test]
    fn rejects_a_different_public_key() {
        assert!(verify_asset_signature(
            OTHER_PUBLIC_KEY_B64,
            FIXTURE_PAYLOAD,
            FIXTURE_SIGNATURE_B64
        )
        .is_err());
    }

    #[test]
    fn rejects_a_public_key_that_is_not_base64() {
        let error = verify_asset_signature("not base64!!", FIXTURE_PAYLOAD, FIXTURE_SIGNATURE_B64)
            .expect_err("invalid base64 key must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[test]
    fn rejects_a_public_key_that_is_not_32_bytes() {
        let short = base64::engine::general_purpose::STANDARD.encode([0u8; 16]);
        let error = verify_asset_signature(&short, FIXTURE_PAYLOAD, FIXTURE_SIGNATURE_B64)
            .expect_err("short key must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[test]
    fn rejects_a_signature_that_is_not_base64() {
        let error = verify_asset_signature(FIXTURE_PUBLIC_KEY_B64, FIXTURE_PAYLOAD, "not base64!!")
            .expect_err("invalid base64 signature must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[test]
    fn rejects_a_signature_that_is_not_64_bytes() {
        let short = base64::engine::general_purpose::STANDARD.encode([0u8; 32]);
        let error = verify_asset_signature(FIXTURE_PUBLIC_KEY_B64, FIXTURE_PAYLOAD, &short)
            .expect_err("short signature must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[test]
    fn rejects_an_empty_signature() {
        let error = verify_asset_signature(FIXTURE_PUBLIC_KEY_B64, FIXTURE_PAYLOAD, "")
            .expect_err("empty signature must fail");
        assert!(format!("{error}").contains("signature"));
    }

    // --- validate_manifest ---------------------------------------------------

    #[test]
    fn accepts_a_valid_manifest() {
        let manifest = manifest("0.2.0", vec![valid_asset()]);
        assert!(validate_manifest(&manifest).is_ok());
    }

    #[test]
    fn rejects_a_manifest_with_a_wrong_schema_version() {
        let mut manifest = manifest("0.2.0", vec![valid_asset()]);
        manifest.schema_version = 2;
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn rejects_a_manifest_for_another_product() {
        let mut manifest = manifest("0.2.0", vec![valid_asset()]);
        manifest.product = "yak".to_string();
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_a_two_segment_version() {
        let manifest = manifest("1.2", vec![valid_asset()]);
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_a_four_segment_version() {
        let manifest = manifest("1.2.3.4", vec![valid_asset()]);
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_a_leading_zero_version() {
        let manifest = manifest("01.2.3", vec![valid_asset()]);
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_mismatched_release_notes() {
        let mut manifest = manifest("0.2.0", vec![valid_asset()]);
        manifest.release_notes = Some("https://example.invalid/notes".to_string());
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn accepts_a_manifest_without_release_notes() {
        let mut manifest = manifest("0.2.0", vec![valid_asset()]);
        manifest.release_notes = None;
        manifest.release_notes_text = None;
        assert!(validate_manifest(&manifest).is_ok());
    }

    #[test]
    fn rejects_a_manifest_with_too_long_release_notes_text() {
        let mut manifest = manifest("0.2.0", vec![valid_asset()]);
        manifest.release_notes_text = Some("x".repeat(32001));
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn ignores_unknown_manifest_fields() {
        let json = r#"{
            "schema_version": 1,
            "product": "ytray",
            "version": "0.2.0",
            "build_number": 200,
            "commit": "6ae8d",
            "released_at": "2026-12-11T10:00:00+08:00",
            "plugin": {"name": "Yakit Browser Agent", "version": "0.2.22"},
            "assets": []
        }"#;
        let parsed: ReleaseManifest = serde_json::from_str(json).expect("parse");
        assert_eq!(parsed.version, "0.2.0");
        assert!(parsed.assets.is_empty());
    }

    // --- validate_asset ------------------------------------------------------

    #[test]
    fn accepts_a_valid_asset() {
        assert!(validate_asset(&valid_asset(), "0.2.0", "amd64").is_ok());
    }

    #[test]
    fn rejects_an_asset_with_a_wrong_filename() {
        let mut asset = valid_asset();
        asset.filename = "YTray-0.2.0-linux-amd64-appimage.AppImage".to_string();
        assert!(validate_asset(&asset, "0.2.0", "amd64").is_err());
    }

    #[test]
    fn rejects_an_asset_with_a_wrong_url() {
        let mut asset = valid_asset();
        asset.url = "https://example.invalid/YTray-0.2.0-linux-amd64.AppImage".to_string();
        assert!(validate_asset(&asset, "0.2.0", "amd64").is_err());
    }

    #[test]
    fn rejects_an_asset_without_a_size() {
        let mut asset = valid_asset();
        asset.size = 0;
        assert!(validate_asset(&asset, "0.2.0", "amd64").is_err());
    }

    #[test]
    fn rejects_an_asset_that_is_too_large() {
        let mut asset = valid_asset();
        asset.size = 512 * 1024 * 1024;
        assert!(validate_asset(&asset, "0.2.0", "amd64").is_err());
    }

    #[test]
    fn rejects_an_asset_with_a_malformed_sha256() {
        let mut asset = valid_asset();
        asset.sha256 = "A".repeat(64);
        assert!(validate_asset(&asset, "0.2.0", "amd64").is_err());
    }

    // --- is_newer_version ----------------------------------------------------

    #[test]
    fn a_patch_release_is_newer() {
        assert!(is_newer_version("0.3.5", "0.3.4"));
    }

    #[test]
    fn a_minor_release_is_newer() {
        assert!(is_newer_version("1.0.0", "0.9.9"));
    }

    #[test]
    fn the_same_version_is_not_newer() {
        assert!(!is_newer_version("0.3.5", "0.3.5"));
    }

    #[test]
    fn an_older_version_is_not_newer() {
        assert!(!is_newer_version("0.3.4", "0.3.5"));
    }

    #[test]
    fn a_release_is_newer_than_its_prerelease() {
        assert!(is_newer_version("1.0.0", "1.0.0-beta.1"));
        assert!(!is_newer_version("1.0.0-beta.1", "1.0.0"));
    }

    // --- keys ----------------------------------------------------------------

    #[test]
    fn the_embedded_public_key_is_a_base64_ed25519_key() {
        let key = embedded_public_key();
        assert!(!key.contains(char::is_whitespace));
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(key)
            .expect("embedded key is base64");
        assert_eq!(bytes.len(), 32);
    }

    #[test]
    fn reads_a_public_key_from_a_file_without_whitespace() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("key.txt");
        std::fs::write(&path, "  u54fJX+eTIhX39k2ZTQ9VHK0Ix/EaezDhov9kgW3ib0=  \n").expect("write");
        assert_eq!(
            read_public_key(&path).expect("read"),
            "u54fJX+eTIhX39k2ZTQ9VHK0Ix/EaezDhov9kgW3ib0="
        );
    }

    // --- download_and_verify -------------------------------------------------

    /// Build an asset that points at the local server.
    fn served_asset(base: &str, payload: &[u8], signature: String) -> UpdateAsset {
        UpdateAsset {
            platform: "linux".to_string(),
            architecture: "amd64".to_string(),
            kind: "appimage".to_string(),
            filename: "YTray-0.2.0-linux-amd64.AppImage".to_string(),
            url: format!("{base}/asset"),
            sha256: hex::encode(Sha256::digest(payload)),
            size: payload.len() as u64,
            signature,
        }
    }

    #[tokio::test]
    async fn downloads_and_verifies_a_signed_asset() {
        let payload = b"appimage payload".to_vec();
        let signature = sign_fixture(&payload);
        let base = serve_bytes(payload.clone()).await;
        let asset = served_asset(&base, &payload, signature);

        let client = reqwest::Client::new();
        let downloaded = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect("download");
        assert_eq!(std::fs::read(&downloaded).expect("read"), payload);
        let _ = std::fs::remove_file(&downloaded);
    }

    #[tokio::test]
    async fn rejects_an_asset_with_a_wrong_signature() {
        let payload = b"appimage payload".to_vec();
        let base = serve_bytes(payload.clone()).await;
        let asset = served_asset(&base, &payload, sign_fixture(b"another payload"));

        let client = reqwest::Client::new();
        let error = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect_err("wrong signature must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[tokio::test]
    async fn rejects_an_asset_without_a_signature() {
        let payload = b"appimage payload".to_vec();
        let base = serve_bytes(payload.clone()).await;
        let asset = served_asset(&base, &payload, String::new());

        let client = reqwest::Client::new();
        let error = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect_err("missing signature must fail");
        assert!(format!("{error}").contains("signature"));
    }

    #[tokio::test]
    async fn rejects_an_asset_with_a_wrong_sha256() {
        let payload = b"appimage payload".to_vec();
        let base = serve_bytes(payload.clone()).await;
        let mut asset = served_asset(&base, &payload, sign_fixture(&payload));
        asset.sha256 = "b".repeat(64);

        let client = reqwest::Client::new();
        let error = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect_err("wrong sha256 must fail");
        assert!(format!("{error}").contains("sha256"));
    }

    #[tokio::test]
    async fn rejects_an_asset_with_a_wrong_size() {
        let payload = b"appimage payload".to_vec();
        let base = serve_bytes(payload.clone()).await;
        let mut asset = served_asset(&base, &payload, sign_fixture(&payload));
        asset.size += 1;

        let client = reqwest::Client::new();
        let error = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect_err("wrong size must fail");
        assert!(format!("{error}").contains("size"));
    }

    #[tokio::test]
    async fn reports_the_signature_failure_before_the_sha256_failure() {
        let payload = b"appimage payload".to_vec();
        let base = serve_bytes(payload.clone()).await;
        let mut asset = served_asset(&base, &payload, sign_fixture(b"another payload"));
        // The digest and the size are wrong as well; the signature has to be
        // the first failure that is reported.
        asset.sha256 = "b".repeat(64);
        asset.size += 1;

        let client = reqwest::Client::new();
        let error = download_and_verify(&client, &asset, FIXTURE_PUBLIC_KEY_B64)
            .await
            .expect_err("wrong signature must fail");
        let message = format!("{error}");
        assert!(message.contains("signature"), "message was {message}");
        assert!(!message.contains("sha256"), "message was {message}");
    }

    // --- check_for_update ----------------------------------------------------

    #[tokio::test]
    async fn reports_an_update_when_the_manifest_is_newer() {
        let body = serde_json::to_vec(&manifest("0.2.0", vec![valid_asset()])).expect("json");
        let base = serve_manifest(body).await;
        let client = reqwest::Client::new();
        let update = check_for_update_from(&client, &format!("{base}/manifest.json"), "0.1.0")
            .await
            .expect("check");
        let update = update.expect("an update is available");
        assert_eq!(update.filename, "YTray-0.2.0-linux-amd64.AppImage");
    }

    #[tokio::test]
    async fn reports_no_update_when_the_manifest_is_not_newer() {
        let body = serde_json::to_vec(&manifest("0.1.0", vec![asset_for("0.1.0")])).expect("json");
        let base = serve_manifest(body).await;
        let client = reqwest::Client::new();
        let update = check_for_update_from(&client, &format!("{base}/manifest.json"), "0.1.0")
            .await
            .expect("check");
        assert!(update.is_none());
    }

    #[tokio::test]
    async fn reports_no_update_when_the_manifest_has_no_linux_asset() {
        let body = serde_json::to_vec(&manifest("0.2.0", vec![asset("windows", "amd64", "setup")]))
            .expect("json");
        let base = serve_manifest(body).await;
        let client = reqwest::Client::new();
        let update = check_for_update_from(&client, &format!("{base}/manifest.json"), "0.1.0")
            .await
            .expect("check");
        assert!(update.is_none());
    }

    #[tokio::test]
    async fn rejects_an_invalid_manifest() {
        let mut invalid = manifest("0.2.0", vec![valid_asset()]);
        invalid.product = "yak".to_string();
        let body = serde_json::to_vec(&invalid).expect("json");
        let base = serve_manifest(body).await;
        let client = reqwest::Client::new();
        assert!(
            check_for_update_from(&client, &format!("{base}/manifest.json"), "0.1.0")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_a_gzipped_manifest() {
        let base = serve_manifest(vec![0x1f, 0x8b, 0x08, 0x00]).await;
        let client = reqwest::Client::new();
        let error = check_for_update_from(&client, &format!("{base}/manifest.json"), "0.1.0")
            .await
            .expect_err("gzip must fail");
        assert!(format!("{error}").contains("gzip"));
    }

    // --- replace_current_binary ---------------------------------------------

    #[test]
    fn replaces_the_executable_atomically() {
        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("ytray");
        let downloaded = directory.path().join("download.AppImage");
        std::fs::write(&target, b"old binary").expect("write target");
        std::fs::write(&downloaded, b"new binary").expect("write download");

        replace_binary_at(&target, &downloaded).expect("replace");

        assert_eq!(std::fs::read(&target).expect("read"), b"new binary");
        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let leftovers: Vec<_> = std::fs::read_dir(directory.path())
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "ytray" && name != "download.AppImage")
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    #[test]
    fn keeps_the_old_executable_when_the_replacement_fails() {
        let directory = tempfile::tempdir().expect("temp dir");
        let target = directory.path().join("ytray");
        std::fs::write(&target, b"old binary").expect("write target");
        let missing = directory.path().join("missing.AppImage");

        assert!(replace_binary_at(&target, &missing).is_err());
        assert_eq!(std::fs::read(&target).expect("read"), b"old binary");
        let leftovers: Vec<_> = std::fs::read_dir(directory.path())
            .expect("read dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "ytray")
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }
}

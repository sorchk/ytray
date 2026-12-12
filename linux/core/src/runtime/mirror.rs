//! The runtime mirror manifest.
//!
//! The managed runtime is downloaded from the Yak runtime mirror, the same
//! mirror the macOS build uses (`darwin/Sources/YTray/RuntimeInstaller.swift`).
//! The manifest is a JSON document:
//!
//! ```text
//! { "schema_version": 1,
//!   "product": "chrome-for-testing",
//!   "latest": "156.0.8078.47",
//!   "versions": [ { "version": "156.0.8078.47",
//!                   "artifacts": [ { "os": "linux", "arch": "x64",
//!                                     "format": "zip", "filename": "…",
//!                                     "url": "…", "sha256": "…",
//!                                     "size": 200206486 } ] } ] }
//! ```
//!
//! Only the Linux entry (`os = linux`, `arch = x64`, `format = zip`) is
//! usable by this build: the mirror ships no Linux `arm64` artifact.
//!
//! The rules inherited from the macOS implementation are:
//!
//! * the manifest is requested with a 15 second timeout and without any
//!   caching (`Cache-Control: no-cache, no-store`), so a fresh list of
//!   versions is always seen, and
//! * the envelope is checked: only `schema_version = 1` of the product
//!   `chrome-for-testing` is accepted.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::diagnostics::DiagnosticLog;

/// The URL of the runtime mirror manifest.
///
/// The same URL the macOS installer uses
/// (`RuntimeInstaller.manifestURL`).
pub const MIRROR_MANIFEST_URL: &str =
    "https://aliyun-oss.yaklang.com/browsers/chrome/manifest.json";

/// How long a manifest request may take (15 seconds, like macOS).
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The schema version this implementation understands.
const SUPPORTED_SCHEMA_VERSION: u64 = 1;

/// The product the manifest has to describe.
const SUPPORTED_PRODUCT: &str = "chrome-for-testing";

/// The operating system of the Linux artifacts.
const LINUX: &str = "linux";

/// The architecture of the Linux artifacts.
///
/// The mirror ships no Linux `arm64` artifact, so only `x64` is accepted.
const X64: &str = "x64";

/// The archive format of the Linux artifacts.
const ZIP: &str = "zip";

/// One downloadable file of a mirror version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorArtifact {
    /// The operating system the artifact is built for, e.g. `linux`.
    pub os: String,
    /// The architecture the artifact is built for, e.g. `x64`.
    pub arch: String,
    /// The archive format, e.g. `zip`.
    pub format: String,
    /// The file name of the archive.
    pub filename: String,
    /// The URL the archive is downloaded from.
    pub url: String,
    /// The SHA-256 of the archive, in lower case hexadecimal.
    pub sha256: String,
    /// The size of the archive in bytes.
    pub size: u64,
}

/// One version of the managed runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorVersion {
    /// The browser version, e.g. `156.0.8078.47`.
    pub version: String,
    /// The files that are published for this version.
    pub artifacts: Vec<MirrorArtifact>,
}

/// The envelope of the manifest.
///
/// The envelope is private: the callers only see the versions it carries.
#[derive(Debug, Deserialize)]
struct MirrorManifest {
    /// The version of the manifest format.
    schema_version: u64,
    /// The product the manifest describes.
    product: String,
    /// The newest version of the manifest.
    #[serde(default)]
    latest: Option<String>,
    /// The published versions, newest first.
    #[serde(default)]
    versions: Vec<MirrorVersion>,
}

/// Fetch the manifest of the runtime mirror.
///
/// The manifest is requested without caching and with a 15 second timeout;
/// the envelope is checked and the versions whose number does not look like
/// a browser version are dropped.
///
/// The `runtime.manifest` event is written into the log directory of the
/// frozen layout (`AppPaths::logs_dir`).
pub async fn fetch_mirror(client: &reqwest::Client) -> Result<Vec<MirrorVersion>> {
    fetch_mirror_from(client, MIRROR_MANIFEST_URL).await
}

/// Fetch a manifest from `url`.
///
/// This is the testable seam of [`fetch_mirror`]: the URL of the production
/// manifest is a constant, so the tests need a variant that points at their
/// own server.
pub async fn fetch_mirror_from(client: &reqwest::Client, url: &str) -> Result<Vec<MirrorVersion>> {
    fetch_mirror_with_log(client, url, &DiagnosticLog::new(default_log_root())).await
}

/// Fetch a manifest from `url` and write the `runtime.manifest` event into
/// `log`.
///
/// The shell owns the diagnostic log of the application, so this is the
/// variant the command layer uses.
pub async fn fetch_mirror_with_log(
    client: &reqwest::Client,
    url: &str,
    log: &DiagnosticLog,
) -> Result<Vec<MirrorVersion>> {
    log.info(
        "runtime.manifest",
        format!("requesting {}", describe_location(url)),
    );

    let response = client
        .get(url)
        // The mirror is behind a CDN: the manifest has to be read fresh.
        .header("Cache-Control", "no-cache, no-store")
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("镜像清单请求失败：{url}"))?;

    let status = response.status();
    if !status.is_success() {
        bail!("镜像清单返回异常：HTTP {status}");
    }

    let body = response.text().await.context("镜像清单响应无法读取")?;
    let manifest: MirrorManifest = serde_json::from_str(&body).context("镜像清单无法解析")?;

    if manifest.schema_version != SUPPORTED_SCHEMA_VERSION {
        bail!(
            "镜像清单 schema_version 不受支持：{}（期望 {SUPPORTED_SCHEMA_VERSION}）",
            manifest.schema_version
        );
    }
    if manifest.product != SUPPORTED_PRODUCT {
        bail!(
            "镜像清单 product 不匹配：{}（期望 {SUPPORTED_PRODUCT}）",
            manifest.product
        );
    }

    let loaded = manifest.versions.len();
    // A version whose number does not look like a browser version cannot be
    // installed: it would be written into an unusable directory name. The
    // macOS installer rejects such a version as well.
    let versions: Vec<MirrorVersion> = manifest
        .versions
        .into_iter()
        .filter(|version| is_valid_version(&version.version))
        .collect();
    if versions.is_empty() {
        bail!("镜像清单中没有可用版本");
    }

    let latest = manifest
        .latest
        .clone()
        .unwrap_or_else(|| versions[0].version.clone());
    log.info(
        "runtime.manifest",
        format!(
            "loaded {loaded} versions; kept {}; latest={latest}",
            versions.len()
        ),
    );
    Ok(versions)
}

/// The Linux artifact of a version.
///
/// The artifact has to be a Linux `x64` ZIP: the mirror ships no Linux
/// `arm64` artifact, so an `arm64` host cannot install the managed runtime.
pub fn select_linux_artifact(version: &MirrorVersion) -> Option<&MirrorArtifact> {
    version
        .artifacts
        .iter()
        .find(|artifact| artifact.os == LINUX && artifact.arch == X64 && artifact.format == ZIP)
}

/// Whether `version` is a browser version number.
///
/// The rule is the one of the macOS installer
/// (`\A[0-9]+(?:\.[0-9]+){1,3}\z`): two to four dot separated groups of
/// digits, e.g. `156.0.8078.47`.
pub fn is_valid_version(version: &str) -> bool {
    let mut groups = 0usize;
    for part in version.split('.') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        groups += 1;
    }
    (2..=4).contains(&groups)
}

/// The root of the diagnostic log of the manifest.
///
/// The manifest is fetched before any runtime directory exists, so the log
/// root is the log directory of the frozen layout
/// (`AppPaths::logs_dir`, i.e. `<data_home>/ytray/logs`).
fn default_log_root() -> std::path::PathBuf {
    crate::paths::AppPaths::from_env().logs_dir
}

/// The host and the path of a URL, for the log.
///
/// The query string is left out: it can carry information that does not
/// belong into a log file.
///
/// The installer writes the same kind of message for a failed download and
/// shares this function, so that a signed URL never reaches a log file.
pub(crate) fn describe_location(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or(("", rest));
            // The query string is left out: it can carry information that
            // does not belong into a log file.
            let path = path.split('?').next().unwrap_or(path);
            if path.is_empty() {
                format!("{scheme}://{host}")
            } else {
                format!("{scheme}://{host}/{path}")
            }
        }
        None => url.split('?').next().unwrap_or(url).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_url_is_the_one_of_the_mirror() {
        assert_eq!(
            MIRROR_MANIFEST_URL,
            "https://aliyun-oss.yaklang.com/browsers/chrome/manifest.json"
        );
    }

    #[test]
    fn accepts_browser_version_numbers() {
        assert!(is_valid_version("156.0.8078.47"));
        assert!(is_valid_version("126.0.6478"));
        assert!(is_valid_version("126.0"));
        assert!(is_valid_version("1.2.3.4"));
    }

    #[test]
    fn rejects_everything_that_is_not_a_version_number() {
        assert!(!is_valid_version(""));
        assert!(!is_valid_version("156"));
        assert!(!is_valid_version("1.2.3.4.5"));
        assert!(!is_valid_version("156.0.8078.47-rc1"));
        assert!(!is_valid_version("156..8078"));
        assert!(!is_valid_version("156.0.8078."));
        assert!(!is_valid_version("v156.0"));
        assert!(!is_valid_version("156.0.8078.47 "));
        assert!(!is_valid_version("156.0.8078.47\n"));
    }

    #[test]
    fn selects_the_linux_x64_zip_of_a_version() {
        let version = MirrorVersion {
            version: "156.0.8078.47".into(),
            artifacts: vec![
                artifact("macos", "arm64", "zip"),
                artifact("macos", "x64", "zip"),
                artifact("linux", "arm64", "zip"),
                artifact("linux", "x64", "tar.gz"),
                artifact("linux", "x64", "zip"),
            ],
        };
        let selected = select_linux_artifact(&version).expect("linux artifact");
        assert_eq!(selected.os, "linux");
        assert_eq!(selected.arch, "x64");
        assert_eq!(selected.format, "zip");
    }

    #[test]
    fn a_version_without_a_linux_artifact_selects_nothing() {
        let version = MirrorVersion {
            version: "156.0.8078.47".into(),
            artifacts: vec![artifact("linux", "arm64", "zip")],
        };
        assert!(select_linux_artifact(&version).is_none());
    }

    #[test]
    fn a_manifest_is_deserialised_with_its_artifacts() {
        let json = r#"{
            "schema_version": 1,
            "product": "chrome-for-testing",
            "latest": "156.0.8078.47",
            "versions": [
                {
                    "version": "156.0.8078.47",
                    "revision": 1234,
                    "channel": "stable",
                    "mirrored_at": "2026-10-21T08:37:28Z",
                    "artifacts": [
                        {
                            "os": "linux",
                            "arch": "x64",
                            "format": "zip",
                            "filename": "chrome-cft-156.0.8078.47-linux-x64.zip",
                            "url": "https://example.invalid/chrome.zip",
                            "checksum_url": "https://example.invalid/chrome.zip.sha256.txt",
                            "source_url": "https://example.invalid/source.zip",
                            "signature": null,
                            "sha256": "e6c94490f0b6b337225aeb2d2a5034858516b7017356980ba94f5176d8774a50",
                            "size": 200206486
                        }
                    ]
                }
            ]
        }"#;
        let manifest: MirrorManifest = serde_json::from_str(json).expect("manifest");
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.product, "chrome-for-testing");
        assert_eq!(manifest.latest.as_deref(), Some("156.0.8078.47"));
        assert_eq!(manifest.versions.len(), 1);
        let artifact = &manifest.versions[0].artifacts[0];
        assert_eq!(artifact.os, "linux");
        assert_eq!(artifact.arch, "x64");
        assert_eq!(artifact.format, "zip");
        assert_eq!(artifact.size, 200206486);
    }

    #[test]
    fn a_manifest_url_is_described_without_its_query() {
        assert_eq!(
            describe_location(MIRROR_MANIFEST_URL),
            "https://aliyun-oss.yaklang.com/browsers/chrome/manifest.json"
        );
        assert_eq!(
            describe_location("http://127.0.0.1:8080/manifest.json?token=secret"),
            "http://127.0.0.1:8080/manifest.json"
        );
    }

    /// An artifact of a fixture version.
    fn artifact(os: &str, arch: &str, format: &str) -> MirrorArtifact {
        MirrorArtifact {
            os: os.into(),
            arch: arch.into(),
            format: format.into(),
            filename: "artifact".into(),
            url: "https://example.invalid/artifact".into(),
            sha256: "0".repeat(64),
            size: 1,
        }
    }
}

//! Installation of the managed Chrome for Testing runtime.
//!
//! The managed runtime is downloaded from the Yak runtime mirror (see
//! [`crate::runtime::mirror`]) and installed into the managed runtime
//! directory of the frozen layout, `<data_home>/ytray/Runtimes`:
//!
//! ```text
//! <runtimes_dir>/chrome-linux64/chrome
//! ```
//!
//! The layout is the one the runtime discovery expects
//! (`crate::runtime::discovery`), so an installed runtime is found as a
//! Chrome for Testing runtime of the managed kind.
//!
//! The installation follows the transaction of the macOS installer
//! (`darwin/Sources/YTray/RuntimeInstaller.swift`): the archive is
//! downloaded into a temporary file, verified against the SHA-256 of the
//! manifest entry, extracted into a temporary directory and only then
//! promoted into place. A broken download or a broken archive never removes
//! the browser the user already has, and a runtime that is in use is never
//! replaced.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub use crate::runtime::mirror::{select_linux_artifact, MirrorArtifact, MirrorVersion};

use crate::diagnostics::DiagnosticLog;
use crate::runtime::mirror::describe_location;

/// The name of the managed program directory inside the runtime directory.
const MANAGED_DIR_NAME: &str = "chrome-linux64";

/// The name of the browser executable inside the managed program directory.
const EXECUTABLE_NAME: &str = "chrome";

/// How long the whole download may take (20 minutes, like macOS).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// The progress of an installation.
///
/// The phases are the ones of the macOS installer
/// (`RuntimeInstallPhase`); they are plain ASCII strings so that the
/// front end can map them without a translation table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    /// The phase of the installation: `connecting`, `downloading`,
    /// `verifying`, `extracting` or `completed`.
    pub phase: &'static str,
    /// The percentage of the download, `0` to `100`.
    pub percent: u8,
    /// The number of bytes received so far.
    pub bytes_received: u64,
    /// The number of bytes the download consists of, when it is known.
    pub total_bytes: Option<u64>,
}

/// Install the managed runtime.
///
/// The runtime is downloaded from `artifact`, verified, extracted and
/// promoted into `runtimes_dir`.
///
/// The returned path is the **managed runtime root**, i.e. `runtimes_dir`
/// itself: the browser lives in `<runtimes_dir>/chrome-linux64/chrome`.
///
/// A runtime that is in use is never replaced; the old version is kept and
/// the installation is refused.
pub async fn install_runtime(
    client: &reqwest::Client,
    artifact: &MirrorArtifact,
    runtimes_dir: &Path,
    progress: impl Fn(InstallProgress),
) -> Result<PathBuf> {
    install_runtime_with(client, artifact, runtimes_dir, progress, |dir| {
        managed_runtime_in_use(dir)
    })
    .await
}

/// Install the managed runtime with an injectable "in use" probe.
///
/// The probe answers whether the managed runtime of `runtimes_dir` is
/// currently used by a running browser. The shell knows the running
/// instances, so it can pass a probe of its own; the tests pass a probe
/// that always answers "in use".
pub async fn install_runtime_with<F>(
    client: &reqwest::Client,
    artifact: &MirrorArtifact,
    runtimes_dir: &Path,
    progress: impl Fn(InstallProgress),
    in_use_probe: F,
) -> Result<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    let log = DiagnosticLog::new(log_root_for(runtimes_dir));
    log.info(
        "runtime.install",
        format!(
            "starting Chrome for Testing installation; platform={}-{}; artifact={}",
            artifact.os, artifact.arch, artifact.filename
        ),
    );

    let outcome = install_inner(
        client,
        artifact,
        runtimes_dir,
        &progress,
        &in_use_probe,
        &log,
    )
    .await;
    match outcome {
        Ok(root) => {
            log.info(
                "runtime.install",
                format!("installed Chrome for Testing into {}", root.display()),
            );
            Ok(root)
        }
        Err(error) => {
            log.error(
                "runtime.install",
                format!("Chrome for Testing installation failed: {error:#}"),
            );
            Err(error)
        }
    }
}

/// Remove the managed runtime.
///
/// Only the managed program directory `<runtimes_dir>/chrome-linux64` is
/// removed: the instance history and the user data of the profiles live
/// elsewhere and are kept (the macOS and Windows builds behave the same).
///
/// The function is idempotent: a runtime that is not installed is not an
/// error.
pub fn uninstall_runtime(runtimes_dir: &Path) -> Result<()> {
    let target = runtimes_dir.join(MANAGED_DIR_NAME);
    if !target.exists() {
        return Ok(());
    }
    if target.is_dir() {
        fs::remove_dir_all(&target)
            .with_context(|| format!("无法删除托管运行时目录 {}", target.display()))?;
    } else {
        fs::remove_file(&target)
            .with_context(|| format!("无法删除托管运行时 {}", target.display()))?;
    }
    Ok(())
}

/// Whether a browser of the managed runtime directory is running.
///
/// The executables of the running processes are read from `/proc`; a
/// process whose executable cannot be read is skipped instead of failing
/// the check. A host without a readable `/proc` (a container without the
/// procfs) never reports a runtime in use.
pub fn managed_runtime_in_use(runtimes_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str() else {
            continue;
        };
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(executable) = fs::read_link(entry.path().join("exe")) else {
            // The process is gone or belongs to another user.
            continue;
        };
        if is_inside(&executable, runtimes_dir) {
            return true;
        }
    }
    false
}

/// The installation itself, without the logging of the caller.
async fn install_inner<F>(
    client: &reqwest::Client,
    artifact: &MirrorArtifact,
    runtimes_dir: &Path,
    progress: &impl Fn(InstallProgress),
    in_use_probe: &F,
    log: &DiagnosticLog,
) -> Result<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    // The checksum of the manifest entry has to be well formed, otherwise
    // the verification below could not tell a valid archive from a broken
    // one.
    if !is_sha256_hex(&artifact.sha256) {
        bail!(
            "checksum 校验失败：镜像条目的 sha256 不是 64 位十六进制（{}）",
            artifact.sha256
        );
    }

    // A runtime that is in use is never replaced: the running browser
    // would lose its executable.
    if in_use_probe(runtimes_dir) {
        bail!("托管运行时正在使用中（浏览器正在运行），已保留旧版本");
    }

    fs::create_dir_all(runtimes_dir)
        .with_context(|| format!("无法创建运行时目录 {}", runtimes_dir.display()))?;

    let token = uuid::Uuid::new_v4();
    let download_path = runtimes_dir.join(format!(".download-{token}.zip"));
    let extract_dir = runtimes_dir.join(format!(".extract-{token}"));
    let backup_dir = runtimes_dir.join(format!(".old-{token}"));
    let target_dir = runtimes_dir.join(MANAGED_DIR_NAME);

    progress(InstallProgress {
        phase: "connecting",
        percent: 0,
        bytes_received: 0,
        total_bytes: Some(artifact.size),
    });

    // Download the archive and hash it while it comes in.
    let (received, digest) =
        match download_archive(client, artifact, &download_path, progress).await {
            Ok(result) => result,
            Err(error) => {
                remove_path(&download_path);
                return Err(error);
            }
        };
    log.info(
        "runtime.install",
        format!("downloaded {received} bytes (expected {})", artifact.size),
    );

    // Verify the archive against the checksum of the manifest entry.
    progress(InstallProgress {
        phase: "verifying",
        percent: 100,
        bytes_received: received,
        total_bytes: Some(artifact.size),
    });
    if !digest.eq_ignore_ascii_case(&artifact.sha256) {
        remove_path(&download_path);
        bail!("checksum 校验失败：期望 {}，实际 {digest}", artifact.sha256);
    }
    log.info("runtime.install", "checksum verified");

    // Extract the archive into a temporary directory.
    progress(InstallProgress {
        phase: "extracting",
        percent: 100,
        bytes_received: received,
        total_bytes: Some(artifact.size),
    });
    if let Err(error) = extract_archive(&download_path, &extract_dir) {
        remove_path(&download_path);
        remove_path(&extract_dir);
        return Err(error);
    }
    remove_path(&download_path);

    let staged_dir = extract_dir.join(MANAGED_DIR_NAME);
    let staged_executable = staged_dir.join(EXECUTABLE_NAME);
    if let Err(error) = ensure_executable(&staged_executable) {
        remove_path(&extract_dir);
        return Err(error);
    }
    log.info(
        "runtime.install",
        format!("extracted {}", staged_executable.display()),
    );

    // The browser may have been started while the archive was downloaded.
    if in_use_probe(runtimes_dir) {
        remove_path(&extract_dir);
        bail!("托管运行时正在使用中（浏览器正在运行），已保留旧版本");
    }

    // Promote the staged runtime into place.
    if let Err(error) = replace_directory(&staged_dir, &target_dir, &backup_dir) {
        remove_path(&extract_dir);
        return Err(error);
    }
    remove_path(&extract_dir);

    progress(InstallProgress {
        phase: "completed",
        percent: 100,
        bytes_received: received,
        total_bytes: Some(artifact.size),
    });

    // The managed runtime root is the runtime directory itself: the browser
    // lives in `<runtimes_dir>/chrome-linux64/chrome`.
    Ok(runtimes_dir.to_path_buf())
}

/// Download the archive of `artifact` into `destination`.
///
/// The SHA-256 of the archive is computed while it is written. The whole
/// download is bounded by [`DOWNLOAD_TIMEOUT`].
async fn download_archive(
    client: &reqwest::Client,
    artifact: &MirrorArtifact,
    destination: &Path,
    progress: &impl Fn(InstallProgress),
) -> Result<(u64, String)> {
    tokio::time::timeout(DOWNLOAD_TIMEOUT, async {
        let response = client
            .get(&artifact.url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            // The url of the mirror can carry a signature in its query: the
            // error must not write it into the log. `without_url` drops the
            // url that reqwest attaches to its own error message.
            .map_err(|error| error.without_url())
            .with_context(|| {
                format!(
                    "运行时下载失败：{}（{}）",
                    describe_location(&artifact.url),
                    artifact.filename
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            bail!("ZIP 下载返回异常：HTTP {status}");
        }

        let total = artifact.size;
        let mut file = tokio::fs::File::create(destination)
            .await
            .with_context(|| format!("无法创建 {}", destination.display()))?;
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("ZIP 下载中断")?;
            hasher.update(&chunk);
            file.write_all(&chunk).await.context("ZIP 写入失败")?;
            received += chunk.len() as u64;
            progress(InstallProgress {
                phase: "downloading",
                percent: download_percent(received, Some(total)),
                bytes_received: received,
                total_bytes: Some(total),
            });
        }
        file.flush().await.context("ZIP 写入失败")?;
        Ok((received, hex::encode(hasher.finalize())))
    })
    .await
    .context("ZIP 下载超时（20 分钟）")?
}

/// The percentage of a download, like the macOS installer.
///
/// The percentage is `0` when the size of the download is unknown.
fn download_percent(received: u64, total: Option<u64>) -> u8 {
    let Some(total) = total.filter(|total| *total > 0) else {
        return 0;
    };
    let percent = received.saturating_mul(100) / total;
    percent.min(100) as u8
}

/// Extract the archive into `destination`.
///
/// The entries may not escape the destination directory (the "zip slip"
/// vulnerability): an entry with an absolute path or with a `..` that
/// leaves the directory fails the whole extraction. A symbolic link that
/// points outside of the destination directory is dropped, but the attempt
/// is recorded in the log of the installation. The Unix permissions of the
/// entries are restored, so that the browser stays executable.
fn extract_archive(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        fs::File::open(archive).with_context(|| format!("无法打开 {}", archive.display()))?;
    let mut zip =
        zip::ZipArchive::new(std::io::BufReader::new(file)).context("ZIP 归档无法读取")?;
    // The extraction belongs to the installation, so it writes into the log
    // of the installation: a hostile entry is recorded there. The log root
    // is derived the same way `install_runtime` derives it.
    let log = DiagnosticLog::new(log_root_for(destination.parent().unwrap_or(destination)));

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).context("ZIP 条目无法读取")?;
        let name = entry.name().to_string();
        let Some(out_path) = resolve_inside(destination, Path::new(&name)) else {
            bail!("ZIP 条目 {name:?} 逃出了解压目录");
        };

        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .with_context(|| format!("无法创建 {}", out_path.display()))?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("无法创建 {}", parent.display()))?;
        }

        if entry.is_symlink() {
            let mut target = String::new();
            entry
                .read_to_string(&mut target)
                .context("ZIP 链接无法读取")?;
            let link_dir = out_path
                .parent()
                .and_then(|parent| parent.strip_prefix(destination).ok())
                .unwrap_or_else(|| Path::new(""));
            // A link that points outside of the extraction directory is
            // dropped instead of written. The archive is untrusted, so the
            // dropped entry is recorded in the log of the installation: an
            // error, because an archive that tries to leave its directory
            // is not a normal archive.
            if resolve_inside(destination, &link_dir.join(&target)).is_none() {
                log.error(
                    "runtime.install",
                    format!(
                        "ZIP 条目 {name:?} 是指向解压目录之外的符号链接，已丢弃（目标 {target:?}）"
                    ),
                );
            } else if let Err(error) = std::os::unix::fs::symlink(&target, &out_path) {
                // The link itself is safe, but it cannot be written: the
                // installation continues with an incomplete archive, so the
                // failure is reported instead of being swallowed.
                bail!("无法创建符号链接 {}：{error}", out_path.display());
            }
            continue;
        }

        let mut out = fs::File::create(&out_path)
            .with_context(|| format!("无法创建 {}", out_path.display()))?;
        std::io::copy(&mut entry, &mut out).context("ZIP 条目无法写入")?;
        drop(out);
        if let Some(mode) = entry.unix_mode() {
            fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o777))
                .with_context(|| format!("无法设置 {}", out_path.display()))?;
        }
    }
    Ok(())
}

/// Resolve `path` against `base`.
///
/// `None` is returned when the path escapes `base`: an absolute path or a
/// `..` that leaves the base directory.
fn resolve_inside(base: &Path, path: &Path) -> Option<PathBuf> {
    let mut resolved = base.to_path_buf();
    let mut depth = 0usize;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                resolved.push(part);
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    // The path leaves the base directory.
                    return None;
                }
                resolved.pop();
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(resolved)
}

/// Make sure that `path` is an executable file.
fn ensure_executable(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("ZIP 内未找到 {} 可执行文件", path.display()))?;
    if !metadata.is_file() {
        bail!("ZIP 内未找到 {} 可执行文件", path.display());
    }
    let mode = metadata.permissions().mode();
    if mode & 0o111 == 0 {
        // The archive did not carry the permission bits: the browser has to
        // be executable nevertheless.
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("无法设置 {}", path.display()))?;
    }
    Ok(())
}

/// Replace `target` with `staging`.
///
/// The old runtime is moved to `backup` first, so that a failed promotion
/// can be undone: the backup is moved back into place. When even the
/// rollback fails, the old runtime stays in the backup and the error names
/// it. The backup is removed when the promotion succeeded.
fn replace_directory(staging: &Path, target: &Path, backup: &Path) -> Result<()> {
    replace_directory_with(staging, target, backup, |from, to| fs::rename(from, to))
}

/// Replace `target` with `staging`, with an injectable rename.
///
/// `rename` replaces the file system call that moves the directories, so
/// that the failure of the promotion and of the rollback can be provoked
/// in a test. The behaviour is the one of [`replace_directory`].
fn replace_directory_with(
    staging: &Path,
    target: &Path,
    backup: &Path,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let existed = target.exists();
    if existed {
        rename(target, backup)
            .with_context(|| format!("无法把旧运行时移到 {}", backup.display()))?;
    }
    match rename(staging, target) {
        Ok(()) => {
            if existed {
                let _ = fs::remove_dir_all(backup);
            }
            Ok(())
        }
        Err(source) => {
            if existed {
                if let Err(rollback) = rename(backup, target) {
                    bail!(
                        "安装和恢复旧版本均失败；原浏览器保留在 {}（{rollback}）",
                        backup.display()
                    );
                }
            }
            Err(source).with_context(|| format!("无法把新运行时安装到 {}", target.display()))
        }
    }
}

/// The root of the diagnostic log of the runtime directory.
///
/// The runtime directory is `<data_home>/ytray/Runtimes`, so its parent is
/// the data directory of the frozen layout and the log root is the sibling
/// `logs` directory — the place `AppPaths::logs_dir` names. The derivation
/// only holds because of that layout, which the test
/// `the_log_root_is_the_log_directory_of_the_layout` pins down.
fn log_root_for(runtimes_dir: &Path) -> PathBuf {
    match runtimes_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("logs"),
        _ => PathBuf::from("logs"),
    }
}

/// Whether `value` is a SHA-256 in hexadecimal.
fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `path` lies inside `root`.
fn is_inside(path: &Path, root: &Path) -> bool {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    path != root && path.starts_with(&root)
}

/// Remove a file or a directory, ignoring the failures.
fn remove_path(path: &Path) {
    let _ = fs::remove_dir_all(path);
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use crate::runtime::mirror::fetch_mirror_with_log;

    /// A local HTTP server that serves a manifest and a ZIP archive.
    async fn fixture_server() -> (String, Vec<u8>, String) {
        let zip_bytes = build_zip();
        let sha = hex::encode(Sha256::digest(&zip_bytes));
        let manifest = fixture_manifest(zip_bytes.len() as u64, &sha);
        let base = serve(manifest, zip_bytes.clone()).await;
        (base, zip_bytes, sha)
    }

    /// Serve a manifest and a ZIP archive on a local HTTP server.
    async fn serve(manifest: String, zip_bytes: Vec<u8>) -> String {
        let app = Router::new()
            .route(
                "/manifest.json",
                get(move || {
                    let manifest = manifest.clone();
                    async move { manifest }
                }),
            )
            .route(
                "/chrome.zip",
                get(move || {
                    let zip_bytes = zip_bytes.clone();
                    async move { zip_bytes }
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

    /// A ZIP archive that holds `chrome-linux64/chrome`.
    fn build_zip() -> Vec<u8> {
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buffer);
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);
            writer
                .start_file("chrome-linux64/chrome", options)
                .expect("start file");
            writer.write_all(b"#!/bin/sh\nexit 0\n").expect("write");
            writer.finish().expect("finish");
        }
        buffer.into_inner()
    }

    /// A ZIP archive with a single file entry of the given name.
    ///
    /// The name is written into the archive verbatim: a name that escapes
    /// the extraction directory has to reach the extractor unchanged.
    fn build_zip_with_entry(name: &str) -> Vec<u8> {
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buffer);
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);
            writer.start_file(name, options).expect("start file");
            writer.write_all(b"payload").expect("write");
            writer.finish().expect("finish");
        }
        buffer.into_inner()
    }

    /// A ZIP archive with a symbolic link entry.
    ///
    /// The link target is stored as the content of the entry, the way a
    /// Unix tarball stores it.
    fn build_zip_with_symlink(name: &str, target: &str) -> Vec<u8> {
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buffer);
            let options = SimpleFileOptions::default().unix_permissions(0o777);
            writer
                .add_symlink(name, target, options)
                .expect("add symlink");
            writer.finish().expect("finish");
        }
        buffer.into_inner()
    }

    /// Extract `zip_bytes` into `<dir>/root/extract`.
    ///
    /// The extraction directory sits one level below `root`, so an entry
    /// that escapes it would land in `root` — the place the tests watch.
    fn extract_fixture(zip_bytes: &[u8], dir: &Path) -> Result<()> {
        let archive = dir.join("fixture.zip");
        fs::write(&archive, zip_bytes).unwrap();
        extract_archive(&archive, &dir.join("root/extract"))
    }

    /// The contents of every daily log file of a log root.
    fn read_logs(root: &Path) -> String {
        let mut contents = String::new();
        let Ok(entries) = fs::read_dir(root) else {
            return contents;
        };
        for entry in entries.flatten() {
            contents.push_str(&fs::read_to_string(entry.path()).unwrap());
        }
        contents
    }

    /// A manifest that describes the fixture archive.
    fn fixture_manifest(size: u64, sha: &str) -> String {
        serde_json::json!({
            "schema_version": 1,
            "product": "chrome-for-testing",
            "channel": "stable",
            "generated_at": "2026-10-21T08:38:03Z",
            "max_versions": 10,
            "latest": "156.0.8078.47",
            "versions": [
                {
                    "version": "156.0.8078.47",
                    "revision": "1234",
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
                            "sha256": sha,
                            "size": size
                        }
                    ]
                }
            ]
        })
        .to_string()
    }

    /// The artifact of the fixture archive.
    fn fixture_artifact(base: &str, zip_bytes: &[u8], sha: &str) -> MirrorArtifact {
        MirrorArtifact {
            os: "linux".into(),
            arch: "x64".into(),
            format: "zip".into(),
            filename: "chrome-cft-linux-x64.zip".into(),
            url: format!("{base}/chrome.zip"),
            sha256: sha.to_string(),
            size: zip_bytes.len() as u64,
        }
    }

    #[tokio::test]
    async fn installs_verified_runtime() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = MirrorArtifact {
            os: "linux".into(),
            arch: "x64".into(),
            format: "zip".into(),
            filename: "chrome-cft-linux-x64.zip".into(),
            url: format!("{base}/chrome.zip"),
            sha256: sha,
            size: zip_bytes.len() as u64,
        };
        let dir = tempfile::tempdir().unwrap();
        let target = install_runtime(&reqwest::Client::new(), &artifact, dir.path(), |_| {})
            .await
            .unwrap();
        assert!(target.join("chrome-linux64/chrome").exists());
    }
    #[tokio::test]
    async fn rejects_checksum_mismatch() {
        let (base, zip_bytes, _sha) = fixture_server().await;
        let artifact = MirrorArtifact {
            os: "linux".into(),
            arch: "x64".into(),
            format: "zip".into(),
            filename: "chrome-cft-linux-x64.zip".into(),
            url: format!("{base}/chrome.zip"),
            sha256: "0".repeat(64),
            size: zip_bytes.len() as u64,
        };
        let dir = tempfile::tempdir().unwrap();
        let err = install_runtime(&reqwest::Client::new(), &artifact, dir.path(), |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("checksum"));
        assert!(!dir.path().join("chrome-linux64").exists());
    }
    #[test]
    fn selects_linux_x64_zip_only() {
        let version = MirrorVersion {
            version: "1".into(),
            artifacts: vec![
                MirrorArtifact {
                    os: "macos".into(),
                    arch: "arm64".into(),
                    format: "zip".into(),
                    filename: "m".into(),
                    url: "u".into(),
                    sha256: "s".into(),
                    size: 1,
                },
                MirrorArtifact {
                    os: "linux".into(),
                    arch: "x64".into(),
                    format: "zip".into(),
                    filename: "l".into(),
                    url: "u".into(),
                    sha256: "s".into(),
                    size: 1,
                },
                MirrorArtifact {
                    os: "linux".into(),
                    arch: "x64".into(),
                    format: "tar.gz".into(),
                    filename: "t".into(),
                    url: "u".into(),
                    sha256: "s".into(),
                    size: 1,
                },
            ],
        };
        assert_eq!(select_linux_artifact(&version).unwrap().filename, "l");
    }

    #[tokio::test]
    async fn installs_the_browser_as_an_executable_file() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = fixture_artifact(&base, &zip_bytes, &sha);
        let dir = tempfile::tempdir().unwrap();

        install_runtime(&reqwest::Client::new(), &artifact, dir.path(), |_| {})
            .await
            .unwrap();

        let executable = dir.path().join("chrome-linux64/chrome");
        let mode = fs::metadata(&executable).unwrap().permissions().mode() & 0o777;
        assert!(
            mode & 0o111 != 0,
            "the browser must be executable, the mode is {mode:o}"
        );
    }

    #[tokio::test]
    async fn reports_the_progress_of_the_installation() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = fixture_artifact(&base, &zip_bytes, &sha);
        let dir = tempfile::tempdir().unwrap();
        let phases = std::cell::RefCell::new(Vec::new());

        install_runtime(&reqwest::Client::new(), &artifact, dir.path(), |progress| {
            phases.borrow_mut().push(progress.phase)
        })
        .await
        .unwrap();

        let phases = phases.into_inner();
        assert!(
            phases.contains(&"downloading"),
            "the download must be reported: {phases:?}"
        );
        assert!(
            phases.contains(&"completed"),
            "the end of the installation must be reported: {phases:?}"
        );
        assert!(
            phases.contains(&"verifying"),
            "the verification must be reported: {phases:?}"
        );
    }

    #[tokio::test]
    async fn replaces_an_existing_runtime_and_removes_the_backup() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = fixture_artifact(&base, &zip_bytes, &sha);
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("chrome-linux64");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("chrome"), b"old").unwrap();

        install_runtime(&reqwest::Client::new(), &artifact, dir.path(), |_| {})
            .await
            .unwrap();

        assert!(dir.path().join("chrome-linux64/chrome").exists());
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !leftovers.iter().any(|name| name.starts_with(".old-")),
            "the backup must be removed: {leftovers:?}"
        );
        assert!(
            !leftovers.iter().any(|name| name.starts_with(".download-")),
            "the temporary download must be removed: {leftovers:?}"
        );
        assert!(
            !leftovers.iter().any(|name| name.starts_with(".extract-")),
            "the extraction directory must be removed: {leftovers:?}"
        );
    }

    #[test]
    fn a_failed_promotion_rolls_the_old_runtime_back() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("chrome-linux64");
        let backup = dir.path().join(".old-test");
        // The staging directory does not exist, so the promotion fails.
        let staging = dir.path().join(".extract-test/chrome-linux64");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("chrome"), b"old").unwrap();

        let error = replace_directory(&staging, &target, &backup).unwrap_err();

        assert!(
            error.to_string().contains("chrome-linux64"),
            "unexpected error: {error}"
        );
        assert!(
            target.join("chrome").exists(),
            "the old runtime must be back in place"
        );
        assert_eq!(fs::read(target.join("chrome")).unwrap(), b"old");
        assert!(!backup.exists(), "the backup must be moved back");
    }

    #[tokio::test]
    async fn refuses_to_replace_a_runtime_that_is_in_use() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = fixture_artifact(&base, &zip_bytes, &sha);
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("chrome-linux64");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("chrome"), b"old").unwrap();

        let error = install_runtime_with(
            &reqwest::Client::new(),
            &artifact,
            dir.path(),
            |_| {},
            |_| true,
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("正在使用"),
            "unexpected error: {error}"
        );
        assert!(
            old.join("chrome").exists(),
            "the old runtime must survive a refused installation"
        );
        assert_eq!(fs::read(old.join("chrome")).unwrap(), b"old");
    }

    #[test]
    fn the_uninstall_removes_only_the_managed_program_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("chrome-linux64")).unwrap();
        fs::write(dir.path().join("chrome-linux64/chrome"), b"x").unwrap();
        let sibling = dir.path().join("notes.txt");
        fs::write(&sibling, b"x").unwrap();

        uninstall_runtime(dir.path()).unwrap();

        assert!(!dir.path().join("chrome-linux64").exists());
        assert!(sibling.exists(), "the other files must survive");
        assert!(dir.path().exists(), "the runtime directory must survive");
    }

    #[test]
    fn the_uninstall_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        uninstall_runtime(dir.path()).unwrap();
        uninstall_runtime(dir.path()).unwrap();
    }

    #[test]
    fn the_log_root_is_the_log_directory_of_the_layout() {
        let paths = crate::paths::AppPaths::resolve(None, None, Path::new("/home/u"));

        assert_eq!(
            log_root_for(&paths.runtimes_dir),
            paths.logs_dir,
            "the diagnostic log of the runtime directory must land in the log directory of the layout"
        );
    }

    #[tokio::test]
    async fn the_installation_is_logged() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let artifact = fixture_artifact(&base, &zip_bytes, &sha);
        let dir = tempfile::tempdir().unwrap();
        let runtimes_dir = dir.path().join("Runtimes");

        install_runtime(&reqwest::Client::new(), &artifact, &runtimes_dir, |_| {})
            .await
            .unwrap();

        let logs = dir.path().join("logs");
        let mut contents = String::new();
        for entry in fs::read_dir(&logs).unwrap() {
            contents.push_str(&fs::read_to_string(entry.unwrap().path()).unwrap());
        }
        assert!(
            contents.contains("runtime.install"),
            "the log must name the event, it holds {contents:?}"
        );
    }

    #[tokio::test]
    async fn the_manifest_is_fetched_and_logged() {
        let (base, zip_bytes, sha) = fixture_server().await;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let versions = fetch_mirror_with_log(
            &reqwest::Client::new(),
            &format!("{base}/manifest.json"),
            &log,
        )
        .await
        .unwrap();

        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "156.0.8078.47");
        let selected = select_linux_artifact(&versions[0]).expect("linux artifact");
        assert_eq!(selected.size, zip_bytes.len() as u64);
        assert_eq!(selected.sha256, sha);
        let contents = fs::read_to_string(log.path_for(chrono::Utc::now().date_naive())).unwrap();
        assert!(
            contents.contains("runtime.manifest"),
            "the log must name the event, it holds {contents:?}"
        );
        assert!(
            contents.contains("156.0.8078.47"),
            "the log must name the latest version, it holds {contents:?}"
        );
    }

    #[tokio::test]
    async fn a_manifest_with_an_unknown_schema_version_is_refused() {
        let zip_bytes = build_zip();
        let manifest = serde_json::json!({
            "schema_version": 2,
            "product": "chrome-for-testing",
            "versions": []
        })
        .to_string();
        let base = serve(manifest, zip_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let error = fetch_mirror_with_log(
            &reqwest::Client::new(),
            &format!("{base}/manifest.json"),
            &log,
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("schema_version"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn a_manifest_of_another_product_is_refused() {
        let zip_bytes = build_zip();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "product": "firefox",
            "versions": []
        })
        .to_string();
        let base = serve(manifest, zip_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let error = fetch_mirror_with_log(
            &reqwest::Client::new(),
            &format!("{base}/manifest.json"),
            &log,
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("product"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn the_versions_of_an_unusable_number_are_dropped() {
        let zip_bytes = build_zip();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "product": "chrome-for-testing",
            "latest": "156.0.8078.47",
            "versions": [
                { "version": "156.0.8078.47", "artifacts": [] },
                { "version": "not-a-version", "artifacts": [] }
            ]
        })
        .to_string();
        let base = serve(manifest, zip_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let versions = fetch_mirror_with_log(
            &reqwest::Client::new(),
            &format!("{base}/manifest.json"),
            &log,
        )
        .await
        .unwrap();

        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "156.0.8078.47");
    }

    #[tokio::test]
    async fn a_manifest_without_a_usable_version_is_refused() {
        let zip_bytes = build_zip();
        let manifest = serde_json::json!({
            "schema_version": 1,
            "product": "chrome-for-testing",
            "versions": []
        })
        .to_string();
        let base = serve(manifest, zip_bytes).await;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let error = fetch_mirror_with_log(
            &reqwest::Client::new(),
            &format!("{base}/manifest.json"),
            &log,
        )
        .await
        .unwrap_err();

        assert!(
            error.to_string().contains("版本"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn a_manifest_that_is_not_served_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());

        let error = fetch_mirror_with_log(
            &reqwest::Client::new(),
            "http://127.0.0.1:1/manifest.json",
            &log,
        )
        .await
        .unwrap_err();

        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn the_percentage_of_a_download_follows_the_macos_rule() {
        assert_eq!(download_percent(0, Some(100)), 0);
        assert_eq!(download_percent(50, Some(100)), 50);
        assert_eq!(download_percent(100, Some(100)), 100);
        assert_eq!(download_percent(150, Some(100)), 100);
        assert_eq!(download_percent(10, None), 0);
        assert_eq!(download_percent(10, Some(0)), 0);
    }

    #[test]
    fn a_checksum_has_to_be_hexadecimal() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"z".repeat(64)));
        assert!(!is_sha256_hex(""));
    }

    #[test]
    fn an_archive_entry_may_not_escape_the_extraction_directory() {
        let base = Path::new("/tmp/extract");
        assert_eq!(
            resolve_inside(base, Path::new("chrome-linux64/chrome")),
            Some(PathBuf::from("/tmp/extract/chrome-linux64/chrome"))
        );
        assert_eq!(
            resolve_inside(base, Path::new("chrome-linux64/../chrome")),
            Some(PathBuf::from("/tmp/extract/chrome"))
        );
        assert_eq!(resolve_inside(base, Path::new("../escape")), None);
        assert_eq!(resolve_inside(base, Path::new("/etc/passwd")), None);
        assert_eq!(resolve_inside(base, Path::new("a/../../escape")), None);
    }

    #[tokio::test]
    async fn the_download_failure_does_not_write_the_query_of_the_url_into_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let runtimes_dir = dir.path().join("Runtimes");
        let artifact = MirrorArtifact {
            os: "linux".into(),
            arch: "x64".into(),
            format: "zip".into(),
            filename: "chrome-cft-linux-x64.zip".into(),
            url: "http://127.0.0.1:1/chrome.zip?Signature=abc123&OSSAccessKeyId=key".into(),
            sha256: "a".repeat(64),
            size: 1,
        };

        let error = install_runtime(&reqwest::Client::new(), &artifact, &runtimes_dir, |_| {})
            .await
            .unwrap_err();

        let chain = format!("{error:#}");
        assert!(
            !chain.contains("Signature"),
            "the query of the url leaked into the error: {chain}"
        );
        assert!(
            !chain.contains("abc123"),
            "the query of the url leaked into the error: {chain}"
        );
        assert!(
            chain.contains("chrome-cft-linux-x64.zip"),
            "the error must name the file: {chain}"
        );
        assert!(
            chain.contains("下载失败"),
            "the error must keep the meaning of a failed download: {chain}"
        );
        let logs = read_logs(&dir.path().join("logs"));
        assert!(
            !logs.contains("abc123"),
            "the query of the url leaked into the log: {logs}"
        );
    }

    #[test]
    fn an_entry_that_escapes_the_extraction_directory_fails_the_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip_with_entry("../escape");

        let error = extract_fixture(&zip_bytes, dir.path()).unwrap_err();

        assert!(
            error.to_string().contains("escape"),
            "unexpected error: {error}"
        );
        assert!(
            !dir.path().join("root/escape").exists(),
            "the entry must not be written outside of the extraction directory"
        );
        assert!(
            !dir.path().join("escape").exists(),
            "the entry must not be written outside of the extraction directory"
        );
    }

    #[test]
    fn a_symbolic_link_that_escapes_the_extraction_directory_fails_the_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip_with_symlink("../outside-link", "target");

        let error = extract_fixture(&zip_bytes, dir.path()).unwrap_err();

        assert!(
            error.to_string().contains("outside-link"),
            "unexpected error: {error}"
        );
        assert!(
            !dir.path().join("root/outside-link").exists(),
            "the link must not be written outside of the extraction directory"
        );
    }

    #[test]
    fn a_symbolic_link_that_points_outside_the_extraction_directory_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip_with_symlink("chrome-linux64/link", "../../outside/target");

        extract_fixture(&zip_bytes, dir.path()).unwrap();

        assert!(
            !dir.path().join("root/extract/chrome-linux64/link").exists(),
            "the link must be dropped"
        );
        assert!(
            !dir.path().join("root/outside").exists(),
            "nothing must be created outside of the extraction directory"
        );
        let logs = read_logs(&dir.path().join("logs"));
        assert!(
            logs.contains("chrome-linux64/link"),
            "the dropped entry must be recorded: {logs}"
        );
    }

    #[test]
    fn a_symbolic_link_that_cannot_be_created_fails_the_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let zip_bytes = build_zip_with_symlink("chrome-linux64/link", "chrome-linux64/real");
        // The link cannot be created: the path is taken already.
        fs::create_dir_all(dir.path().join("root/extract/chrome-linux64")).unwrap();
        fs::write(dir.path().join("root/extract/chrome-linux64/link"), b"x").unwrap();

        let error = extract_fixture(&zip_bytes, dir.path()).unwrap_err();

        assert!(
            error.to_string().contains("link"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn the_error_names_the_backup_when_the_promotion_and_the_rollback_both_fail() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("chrome-linux64");
        let backup = dir.path().join("chrome-linux64.old");
        let staging = dir.path().join("extract/chrome-linux64");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("chrome"), b"old").unwrap();
        fs::create_dir_all(&staging).unwrap();

        // The first rename moves the old runtime into the backup, every
        // other rename fails: the promotion and the rollback.
        let calls = std::cell::Cell::new(0usize);
        let error = replace_directory_with(&staging, &target, &backup, |from, to| {
            let call = calls.get();
            calls.set(call + 1);
            if call == 0 {
                fs::rename(from, to)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected failure",
                ))
            }
        })
        .unwrap_err();

        assert!(
            error.to_string().contains(&backup.display().to_string()),
            "the error must name the backup: {error}"
        );
        assert!(
            backup.join("chrome").exists(),
            "the old runtime must stay in the backup"
        );
        assert_eq!(fs::read(backup.join("chrome")).unwrap(), b"old");
        assert!(
            !target.exists(),
            "the failed promotion must not leave a runtime behind"
        );
    }
}

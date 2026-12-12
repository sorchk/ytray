//! Discovery of the browser runtimes installed on the host.
//!
//! macOS discovers browsers by scanning `/Applications` for `.app` bundles
//! (`darwin/Sources/YTray/SystemBrowserDiscovery.swift`). On Linux the
//! executables live at a small number of well-known locations, so discovery
//! walks the candidate table in [`CANDIDATE_PATHS`] instead of scanning the
//! filesystem.
//!
//! The rules inherited from the macOS implementation are:
//!
//! * a runtime that lives under the managed `Runtimes/` directory is a
//!   Chrome for Testing runtime, never a plain system Chrome (the Windows
//!   implementation had the same bug once), and
//! * the version is read by running `<executable> --version`.
//!
//! One deliberate difference: the version is parsed with a numeric pattern
//! instead of the "last whitespace separated token" the macOS implementation
//! uses. The snap wrapper prints `Chromium 125.0.6422.60 snap`, so the macOS
//! rule would report the version as `snap`.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How long a browser may take to answer `--version` before it is killed.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Version reported for a browser whose version could not be determined.
///
/// The core crate keeps ASCII display strings; the localised wording belongs
/// to the front end.
const UNKNOWN_VERSION: &str = "unknown";

/// The browser engines YTray is able to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BrowserKind {
    /// Google Chrome.
    Chrome,
    /// Google Chrome Beta.
    ChromeBeta,
    /// Chromium.
    Chromium,
    /// Microsoft Edge.
    Edge,
    /// Chrome for Testing (the managed runtime).
    ChromeForTesting,
}

impl BrowserKind {
    /// The display title, mirroring the macOS `BrowserKind.title` values.
    pub fn title(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "Google Chrome",
            BrowserKind::ChromeBeta => "Chrome Beta",
            BrowserKind::Chromium => "Chromium",
            BrowserKind::Edge => "Microsoft Edge",
            BrowserKind::ChromeForTesting => "Chrome for Testing",
        }
    }
}

/// Where a runtime came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuntimeSource {
    /// A browser installed on the host.
    System,
    /// A runtime downloaded into the managed `Runtimes/` directory.
    Managed,
    /// A runtime the user pointed at manually.
    Custom,
}

/// A browser executable that YTray can launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserRuntime {
    /// Stable identity of the runtime (a UUID v4).
    pub id: String,
    /// Human readable name, e.g. `Google Chrome`.
    pub name: String,
    /// The browser version, or `unknown` when it could not be read.
    pub version: String,
    /// The architecture of the host, using the `x64` / `arm64` vocabulary.
    pub architecture: String,
    /// The absolute path of the browser executable.
    pub executable_path: PathBuf,
    /// Where the runtime came from.
    pub source: RuntimeSource,
    /// The browser engine of the runtime.
    pub kind: BrowserKind,
}

/// The well known locations of the browsers YTray supports.
///
/// Every entry is `(display name, path template, kind)`. The path templates
/// are literal: a leading `~` is expanded against `$HOME` when the runtime is
/// discovered, never when the table is defined.
pub const CANDIDATE_PATHS: &[(&str, &str, BrowserKind)] = &[
    (
        "Google Chrome",
        "/usr/bin/google-chrome",
        BrowserKind::Chrome,
    ),
    (
        "Google Chrome",
        "/opt/google/chrome/chrome",
        BrowserKind::Chrome,
    ),
    (
        "Google Chrome",
        "~/.local/share/flatpak/exports/bin/com.google.Chrome",
        BrowserKind::Chrome,
    ),
    (
        "Chrome Beta",
        "/usr/bin/google-chrome-beta",
        BrowserKind::ChromeBeta,
    ),
    ("Chromium", "/usr/bin/chromium", BrowserKind::Chromium),
    (
        "Chromium",
        "/usr/bin/chromium-browser",
        BrowserKind::Chromium,
    ),
    ("Chromium", "/snap/bin/chromium", BrowserKind::Chromium),
    (
        "Chromium",
        "~/.local/share/flatpak/exports/bin/com.chromium.Chromium",
        BrowserKind::Chromium,
    ),
    (
        "Microsoft Edge",
        "/usr/bin/microsoft-edge",
        BrowserKind::Edge,
    ),
    (
        "Microsoft Edge",
        "/opt/microsoft/msedge/msedge",
        BrowserKind::Edge,
    ),
    (
        "Microsoft Edge",
        "~/.local/share/flatpak/exports/bin/com.microsoft.Edge",
        BrowserKind::Edge,
    ),
];

/// Guess the browser kind from a display name and an executable path.
///
/// The rules mirror the macOS `BrowserKind.infer` implementation: a name or
/// path mentioning `for testing` is Chrome for Testing, `microsoft edge` or
/// `/edge` is Edge, `canary` is a Chrome channel, `beta` is Chrome Beta and
/// `chromium` is Chromium; everything else is plain Chrome.
///
/// Linux has no Chrome Canary variant, so a Canary installation is reported
/// as [`BrowserKind::Chrome`].
pub fn infer_kind(name: &str, path: &Path) -> BrowserKind {
    let value = format!("{} {}", name, path.display()).to_lowercase();
    if value.contains("for testing") {
        return BrowserKind::ChromeForTesting;
    }
    if value.contains("microsoft edge") || value.contains("/edge") {
        return BrowserKind::Edge;
    }
    if value.contains("canary") {
        return BrowserKind::Chrome;
    }
    if value.contains("beta") {
        return BrowserKind::ChromeBeta;
    }
    if value.contains("chromium") {
        return BrowserKind::Chromium;
    }
    BrowserKind::Chrome
}

/// Extract the version number from the output of `<browser> --version`.
///
/// The first number with three or four dot separated segments wins, e.g.
/// `126.0.6478.127` or `125.0.6422.60`. Everything around it — the product
/// name, a trailing `snap` marker, surrounding whitespace or further lines —
/// is ignored. `None` is returned when the output holds no such number.
///
/// The macOS implementation takes the last whitespace separated token
/// instead, which reports `snap` for the snap build of Chromium.
pub fn parse_browser_version(output: &str) -> Option<String> {
    let bytes = output.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if !bytes[cursor].is_ascii_digit() {
            cursor += 1;
            continue;
        }
        let start = cursor;
        let mut end;
        let mut segments = 0usize;
        loop {
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            segments += 1;
            end = cursor;
            if segments >= 4 {
                break;
            }
            // Continue with the next segment only when it is a `.` followed by
            // a digit, so that `125.0.6422.60 snap` stops at the version.
            if cursor + 1 < bytes.len()
                && bytes[cursor] == b'.'
                && bytes[cursor + 1].is_ascii_digit()
            {
                cursor += 1;
            } else {
                break;
            }
        }
        if segments >= 3 {
            return Some(output[start..end].to_string());
        }
    }
    None
}

/// Whether `path` lives inside the managed runtime directory.
///
/// The comparison is component based, never a string prefix: `/a/bc` is not
/// inside `/a/b`. Both paths are normalised lexically (`.` and `..` are
/// resolved) because the managed directory does not necessarily exist yet and
/// can therefore not be canonicalised.
pub fn is_managed_path(path: &Path, runtimes_dir: &Path) -> bool {
    let path = normalize_lexically(path);
    let root = normalize_lexically(runtimes_dir);
    path != root && path.starts_with(&root)
}

/// Discover the browser runtimes installed on the host.
///
/// The managed runtime directory is scanned in addition to the candidate
/// table, and the version of every runtime is read by running
/// `<executable> --version`.
pub async fn discover_runtimes(runtimes_dir: &Path) -> Vec<BrowserRuntime> {
    discover_runtimes_with(runtimes_dir, |executable: &Path| {
        // The executable is copied into the future so that the returned
        // future does not borrow the candidate path.
        let executable = executable.to_path_buf();
        async move { probe_browser_version(&executable, VERSION_PROBE_TIMEOUT).await }
    })
    .await
}

/// Discover the browser runtimes with an injectable version probe.
///
/// The probe receives the path of a candidate executable and returns the
/// version string it reports, or `None` when the version is unknown. The
/// probe returns a future because the real implementation runs the browser
/// with a timeout, which cannot be awaited from a synchronous closure.
///
/// This is the entry point the tests use: the host does not need to have a
/// browser installed for the discovery rules to be exercised.
pub async fn discover_runtimes_with<F, Fut>(runtimes_dir: &Path, probe: F) -> Vec<BrowserRuntime>
where
    F: Fn(&Path) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let home = home_directory();
    let mut candidates = system_candidates(home.as_deref());
    candidates.push(managed_candidate(runtimes_dir));
    discover_candidates(&candidates, runtimes_dir, &probe).await
}

/// A candidate browser location after the path template was expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    /// The display name shown in the runtime list.
    name: &'static str,
    /// The browser engine the candidate belongs to.
    kind: BrowserKind,
    /// The absolute path of the executable.
    path: PathBuf,
}

/// Walk the candidates and turn the usable ones into runtimes.
///
/// A candidate is used when it is an executable file. Candidates that resolve
/// to the same real path are reported once — `/usr/bin/google-chrome` is
/// usually a symlink to `/opt/google/chrome/chrome` — and the first entry of
/// the candidate list wins.
async fn discover_candidates<F, Fut>(
    candidates: &[Candidate],
    runtimes_dir: &Path,
    probe: &F,
) -> Vec<BrowserRuntime>
where
    F: Fn(&Path) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let mut runtimes: Vec<BrowserRuntime> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for candidate in candidates {
        if !is_executable_file(&candidate.path) {
            continue;
        }
        if !seen.insert(real_path_key(&candidate.path)) {
            continue;
        }
        // The managed directory wins over the kind of the candidate table: a
        // Chrome for Testing below `Runtimes/` must never be reported as a
        // plain system Chrome.
        let (kind, source) = if is_managed_path(&candidate.path, runtimes_dir) {
            (BrowserKind::ChromeForTesting, RuntimeSource::Managed)
        } else {
            (candidate.kind, RuntimeSource::System)
        };
        let version = probe(&candidate.path)
            .await
            .unwrap_or_else(|| UNKNOWN_VERSION.to_string());
        runtimes.push(BrowserRuntime {
            id: uuid::Uuid::new_v4().to_string(),
            name: candidate.name.to_string(),
            version,
            architecture: host_architecture(),
            executable_path: candidate.path.clone(),
            source,
            kind,
        });
    }
    runtimes
}

/// The candidates of the candidate table, with the `~` templates expanded.
fn system_candidates(home: Option<&Path>) -> Vec<Candidate> {
    let mut candidates = Vec::with_capacity(CANDIDATE_PATHS.len());
    for (name, template, kind) in CANDIDATE_PATHS {
        if let Some(path) = expand_home(template, home) {
            candidates.push(Candidate {
                name,
                kind: *kind,
                path,
            });
        }
    }
    candidates
}

/// The managed Chrome for Testing runtime, installed by the runtime installer.
///
/// The layout is `<runtimes_dir>/chrome-linux64/chrome`.
fn managed_candidate(runtimes_dir: &Path) -> Candidate {
    Candidate {
        name: BrowserKind::ChromeForTesting.title(),
        kind: BrowserKind::ChromeForTesting,
        path: runtimes_dir.join("chrome-linux64").join("chrome"),
    }
}

/// The home directory of the current user, if the environment names one.
fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Expand a leading `~` in a path template.
///
/// `~` and `~/…` are replaced by the home directory. A template that needs
/// the home directory cannot be expanded when it is unknown, which makes the
/// candidate disappear.
fn expand_home(template: &str, home: Option<&Path>) -> Option<PathBuf> {
    if template == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = template.strip_prefix("~/") {
        let home = home?;
        return Some(home.join(rest));
    }
    Some(PathBuf::from(template))
}

/// Whether the path is a file that may be executed.
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// The key used to recognise that two candidates are the same browser.
///
/// The real path is used, so that a symlink and its target collapse into one
/// runtime. The lexical fallback keeps the comparison working for a path
/// that cannot be canonicalised.
fn real_path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize_lexically(path))
}

/// Normalise a path lexically, resolving `.` and `..` components.
///
/// The path is not canonicalised: the managed directory does not have to
/// exist yet, and canonicalising would also resolve symlinks, which is not
/// wanted for the managed directory comparison.
///
/// A `..` that cannot be resolved is kept: on a relative path `../x` stays
/// `../x` instead of collapsing to `x`.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                // `a/..` is `a` without its last component.
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                // `/..` is `/`.
                Some(Component::RootDir) => {}
                // Nothing to resolve against: keep the component.
                _ => normalized.push(Component::ParentDir.as_os_str()),
            },
            Component::Normal(part) => normalized.push(part),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// The architecture of the host, in the vocabulary used by the mirror manifest.
///
/// The manifest and the macOS installer use `x64` and `arm64`, while Rust
/// reports `x86_64` and `aarch64`.
fn host_architecture() -> String {
    architecture_label(std::env::consts::ARCH).to_string()
}

/// Map a Rust target architecture onto the mirror vocabulary.
fn architecture_label(target: &str) -> &'static str {
    match target {
        "x86_64" | "x64" => "x64",
        "aarch64" | "arm64" => "arm64",
        // The first release only ships x86_64 builds, so an unknown target
        // falls back to `x64`.
        _ => "x64",
    }
}

/// Ask the browser for its version.
///
/// The browser is killed when it does not answer within `timeout`; `None` is
/// returned for a browser that fails to start, that times out or that prints
/// no parsable version.
///
/// The macOS implementation pipes stdout and stderr into a single pipe, so a
/// wrapper that prints the version to stderr still yields a version there.
/// The same behaviour is reproduced here: stdout is parsed first, stderr is
/// the fallback.
async fn probe_browser_version(executable: &Path, timeout: Duration) -> Option<String> {
    let child = spawn_browser(executable).await.ok()?;
    read_browser_version(child, timeout).await
}

/// Ask the browser for its version, with a bounded number of attempts.
///
/// The variant exists for the tests, which lower the number of attempts to
/// prove that the retries of the shared helper are what makes the probe work.
#[cfg(test)]
async fn probe_browser_version_with_retries(
    executable: &Path,
    timeout: Duration,
    retries: usize,
) -> Option<String> {
    let child = spawn_browser_with_retries(executable, retries).await.ok()?;
    read_browser_version(child, timeout).await
}

/// Read the version out of the output of a browser.
async fn read_browser_version(child: tokio::process::Child, timeout: Duration) -> Option<String> {
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if let Some(version) = parse_browser_version(&String::from_utf8_lossy(&output.stdout)) {
        return Some(version);
    }
    parse_browser_version(&String::from_utf8_lossy(&output.stderr))
}

/// Start the browser for the version probe.
///
/// `execve()` refuses to run a file that is still open for writing somewhere
/// else and reports `ETXTBSY`. The browser binary is rewritten while it is
/// probed — the installer replaces a managed runtime in place — and a process
/// that is started at the same moment inherits the descriptor of the writer
/// and keeps the file busy until that process has exec'd. The condition is
/// transient, so the shared helper of [`crate::process`] repeats the start
/// while the binary is busy.
async fn spawn_browser(executable: &Path) -> std::io::Result<tokio::process::Child> {
    crate::process::spawn_with_retry(&mut browser_command(executable)).await
}

/// Start the browser for the version probe, with a bounded number of attempts.
///
/// The variant exists for the tests, which lower the number of attempts to
/// prove that the retries are what makes the probe work.
#[cfg(test)]
async fn spawn_browser_with_retries(
    executable: &Path,
    retries: usize,
) -> std::io::Result<tokio::process::Child> {
    crate::process::spawn_with_retry_limited(&mut browser_command(executable), retries).await
}

/// The command that asks a browser for its version.
fn browser_command(executable: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Killing on drop stops the browser when the timeout fires.
        .kill_on_drop(true);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    #[test]
    fn parses_known_version_outputs() {
        assert_eq!(
            parse_browser_version("Google Chrome 126.0.6478.127").as_deref(),
            Some("126.0.6478.127")
        );
        assert_eq!(
            parse_browser_version("Chromium 125.0.6422.60 snap").as_deref(),
            Some("125.0.6422.60")
        );
        assert_eq!(
            parse_browser_version("Microsoft Edge 126.0.2592.56").as_deref(),
            Some("126.0.2592.56")
        );
        assert_eq!(parse_browser_version("no version here"), None);
    }
    #[test]
    fn managed_paths_are_not_mistaken_for_system_chrome() {
        let runtimes = Path::new("/home/u/.local/share/ytray/Runtimes");
        assert!(is_managed_path(
            Path::new("/home/u/.local/share/ytray/Runtimes/chrome-linux64/chrome"),
            runtimes
        ));
        assert!(!is_managed_path(
            Path::new("/usr/bin/google-chrome"),
            runtimes
        ));
    }
    #[test]
    fn candidate_table_covers_major_browsers() {
        let paths: Vec<&str> = CANDIDATE_PATHS.iter().map(|(_, p, _)| *p).collect();
        assert!(paths.contains(&"/usr/bin/google-chrome"));
        assert!(paths.contains(&"/usr/bin/chromium"));
        assert!(paths.contains(&"/usr/bin/microsoft-edge"));
    }

    #[test]
    fn parses_chrome_for_testing_versions() {
        assert_eq!(
            parse_browser_version("Google Chrome for Testing 156.0.8078.47").as_deref(),
            Some("156.0.8078.47")
        );
    }

    #[test]
    fn parses_versions_from_padded_and_multiline_output() {
        assert_eq!(
            parse_browser_version("  Google Chrome 126.0.6478.127  \n").as_deref(),
            Some("126.0.6478.127")
        );
        assert_eq!(
            parse_browser_version("Chromium 125.0.6422.60 snap\nChromium 125.0.6422.60").as_deref(),
            Some("125.0.6422.60")
        );
    }

    #[test]
    fn takes_the_first_version_in_the_output() {
        assert_eq!(
            parse_browser_version("Google Chrome 126.0.6478.127 (Official Build)").as_deref(),
            Some("126.0.6478.127")
        );
    }

    #[test]
    fn rejects_numbers_with_fewer_than_three_segments() {
        assert_eq!(parse_browser_version("Chrome 126"), None);
        assert_eq!(parse_browser_version("Chrome 126.0"), None);
        assert_eq!(parse_browser_version(""), None);
    }

    #[test]
    fn managed_paths_compare_components_and_not_string_prefixes() {
        let runtimes = Path::new("/home/u/.local/share/ytray/Runtimes");
        assert!(!is_managed_path(
            Path::new("/home/u/.local/share/ytray/RuntimesX/chrome"),
            runtimes
        ));
        assert!(!is_managed_path(
            Path::new("/home/u/.local/share/ytray/Runtimes"),
            runtimes
        ));
        assert!(is_managed_path(
            Path::new("/home/u/.local/share/ytray/Runtimes/chrome-linux64/chrome"),
            runtimes
        ));
    }

    #[test]
    fn managed_paths_are_normalised_before_the_comparison() {
        let runtimes = Path::new("/home/u/.local/share/ytray/Runtimes");
        assert!(is_managed_path(
            Path::new("/home/u/.local/share/ytray/Runtimes/./chrome-linux64/chrome"),
            runtimes
        ));
        assert!(is_managed_path(
            Path::new("/home/u/.local/share/ytray/other/../Runtimes/chrome-linux64/chrome"),
            runtimes
        ));
    }

    #[test]
    fn architecture_labels_use_the_mirror_vocabulary() {
        assert_eq!(architecture_label("x86_64"), "x64");
        assert_eq!(architecture_label("x64"), "x64");
        assert_eq!(architecture_label("aarch64"), "arm64");
        assert_eq!(architecture_label("arm64"), "arm64");
    }

    #[test]
    fn host_architecture_uses_the_mirror_vocabulary() {
        assert!(matches!(host_architecture().as_str(), "x64" | "arm64"));
    }

    #[test]
    fn home_templates_are_expanded_against_the_home_directory() {
        assert_eq!(
            expand_home(
                "~/.local/share/flatpak/exports/bin/com.google.Chrome",
                Some(Path::new("/home/u"))
            ),
            Some(PathBuf::from(
                "/home/u/.local/share/flatpak/exports/bin/com.google.Chrome"
            ))
        );
        assert_eq!(
            expand_home("/usr/bin/google-chrome", Some(Path::new("/home/u"))),
            Some(PathBuf::from("/usr/bin/google-chrome"))
        );
    }

    #[test]
    fn home_templates_disappear_without_a_home_directory() {
        assert_eq!(
            expand_home("~/.local/share/flatpak/exports/bin/com.google.Chrome", None),
            None
        );
        assert_eq!(
            expand_home("/usr/bin/google-chrome", None),
            Some(PathBuf::from("/usr/bin/google-chrome"))
        );
    }

    #[test]
    fn kinds_are_inferred_like_on_macos() {
        assert_eq!(
            infer_kind("Google Chrome for Testing", Path::new("/opt/chrome/chrome")),
            BrowserKind::ChromeForTesting
        );
        assert_eq!(
            infer_kind("Microsoft Edge", Path::new("/opt/msedge/msedge")),
            BrowserKind::Edge
        );
        assert_eq!(
            infer_kind("Edge", Path::new("/opt/edge/edge")),
            BrowserKind::Edge
        );
        assert_eq!(
            infer_kind("Google Chrome Beta", Path::new("/opt/chrome-beta/chrome")),
            BrowserKind::ChromeBeta
        );
        assert_eq!(
            infer_kind("Chromium", Path::new("/usr/bin/chromium")),
            BrowserKind::Chromium
        );
        assert_eq!(
            infer_kind("Google Chrome", Path::new("/usr/bin/google-chrome")),
            BrowserKind::Chrome
        );
    }

    #[test]
    fn canary_installations_are_reported_as_chrome() {
        // Linux has no Chrome Canary variant, the macOS enum has one.
        assert_eq!(
            infer_kind(
                "Google Chrome Canary",
                Path::new("/opt/chrome-canary/chrome")
            ),
            BrowserKind::Chrome
        );
    }

    #[tokio::test]
    async fn discovery_reports_an_unknown_version_when_the_probe_fails() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("chrome");
        write_executable(&executable);

        let runtimes = discover_candidates(
            &[Candidate {
                name: "Google Chrome",
                kind: BrowserKind::Chrome,
                path: executable,
            }],
            dir.path(),
            &|_: &Path| async { None },
        )
        .await;

        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].version, "unknown");
    }

    #[tokio::test]
    async fn discovery_skips_candidates_that_are_not_executable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let plain = dir.path().join("chrome");
        fs::write(&plain, "not a program").expect("write file");

        let runtimes = discover_candidates(
            &[Candidate {
                name: "Google Chrome",
                kind: BrowserKind::Chrome,
                path: plain,
            }],
            dir.path(),
            &|_: &Path| async { Some("1.2.3.4".to_string()) },
        )
        .await;

        assert!(runtimes.is_empty());
    }

    #[tokio::test]
    async fn discovery_prefers_the_managed_directory_over_the_candidate_kind() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtimes_dir = dir.path().join("Runtimes");
        let executable = runtimes_dir.join("chrome-linux64").join("chrome");
        fs::create_dir_all(executable.parent().expect("parent")).expect("create dir");
        write_executable(&executable);

        let runtimes = discover_candidates(
            &[Candidate {
                name: "Google Chrome",
                kind: BrowserKind::Chrome,
                path: executable,
            }],
            &runtimes_dir,
            &|_: &Path| async { Some("156.0.8078.47".to_string()) },
        )
        .await;

        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].kind, BrowserKind::ChromeForTesting);
        assert_eq!(runtimes[0].source, RuntimeSource::Managed);
    }

    #[tokio::test]
    async fn discovery_reports_a_symlinked_candidate_once() {
        let dir = tempfile::tempdir().expect("temp dir");
        let real = dir.path().join("chrome");
        write_executable(&real);
        let link = dir.path().join("google-chrome");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        let runtimes = discover_candidates(
            &[
                Candidate {
                    name: "Google Chrome",
                    kind: BrowserKind::Chrome,
                    path: link.clone(),
                },
                Candidate {
                    name: "Google Chrome",
                    kind: BrowserKind::Chrome,
                    path: real,
                },
            ],
            dir.path(),
            &|_: &Path| async { Some("126.0.6478.127".to_string()) },
        )
        .await;

        assert_eq!(runtimes.len(), 1);
        // The first candidate of the table wins.
        assert_eq!(runtimes[0].executable_path, link);
    }

    #[tokio::test]
    async fn discovery_reports_system_browsers_before_the_managed_runtime() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtimes_dir = dir.path().join("Runtimes");
        let managed = runtimes_dir.join("chrome-linux64").join("chrome");
        fs::create_dir_all(managed.parent().expect("parent")).expect("create dir");
        write_executable(&managed);

        let runtimes = discover_runtimes_with(&runtimes_dir, |_: &Path| async {
            Some("156.0.8078.47".to_string())
        })
        .await;

        let managed_runtime = runtimes
            .iter()
            .find(|runtime| runtime.source == RuntimeSource::Managed)
            .expect("managed runtime");
        assert_eq!(managed_runtime.kind, BrowserKind::ChromeForTesting);
        assert_eq!(managed_runtime.executable_path, managed);
        assert_eq!(managed_runtime.version, "156.0.8078.47");
        // The managed runtime is appended after the system browsers.
        assert_eq!(
            runtimes.last().expect("last runtime").source,
            RuntimeSource::Managed
        );
    }

    #[tokio::test]
    async fn discovery_ignores_a_managed_runtime_that_is_not_installed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let runtimes_dir = dir.path().join("Runtimes");

        let runtimes = discover_runtimes_with(&runtimes_dir, |_: &Path| async {
            Some("156.0.8078.47".to_string())
        })
        .await;

        assert!(runtimes
            .iter()
            .all(|runtime| runtime.source != RuntimeSource::Managed));
    }

    #[test]
    fn a_custom_runtime_can_be_built() {
        let runtime = BrowserRuntime {
            id: uuid::Uuid::new_v4().to_string(),
            name: "My Browser".to_string(),
            version: "1.2.3.4".to_string(),
            architecture: "x64".to_string(),
            executable_path: PathBuf::from("/opt/custom/browser"),
            source: RuntimeSource::Custom,
            kind: infer_kind("My Browser", Path::new("/opt/custom/browser")),
        };

        assert_eq!(runtime.source, RuntimeSource::Custom);
        assert_eq!(runtime.kind, BrowserKind::Chrome);
    }

    #[test]
    fn normalisation_keeps_unresolved_parent_components() {
        assert_eq!(
            normalize_lexically(Path::new("../x")),
            PathBuf::from("../x")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        assert_eq!(normalize_lexically(Path::new("..")), PathBuf::from(".."));
    }

    #[test]
    fn normalisation_of_absolute_paths_is_unchanged() {
        assert_eq!(
            normalize_lexically(Path::new("/a/b/../c")),
            PathBuf::from("/a/c")
        );
        assert_eq!(normalize_lexically(Path::new("/")), PathBuf::from("/"));
        assert_eq!(normalize_lexically(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(
            normalize_lexically(Path::new("/a/./b")),
            PathBuf::from("/a/b")
        );
    }

    #[tokio::test]
    async fn the_probe_reads_the_version_from_stderr_as_well() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("chrome");
        write_script(&executable, "echo 'Google Chrome 126.0.6478.127' >&2\n");

        let version = probe_browser_version(&executable, Duration::from_secs(5)).await;

        assert_eq!(version.as_deref(), Some("126.0.6478.127"));
    }

    /// A binary that somebody else still holds open for writing cannot be
    /// executed; the probe waits for the writer instead of giving up.
    ///
    /// The number of attempts the probe gets comes from
    /// `test_spawn_retries()`. With the environment variable
    /// `YTRAY_TEST_SPAWN_RETRIES=0` the probe does not retry at all and the
    /// assertion below fails verbatim with
    /// `left: None / right: Some("126.0.6478.127")` — that is the evidence
    /// that the retries of the shared helper are what makes the probe work.
    #[tokio::test]
    async fn the_probe_waits_for_a_browser_that_is_still_being_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("chrome");
        write_script(&executable, "echo 'Google Chrome 126.0.6478.127' >&2\n");

        // A writer that keeps the binary open for writing for a moment. The
        // file is opened for appending, so the script itself survives. The
        // marker tells the test that the writer has the file open.
        let marker = dir.path().join("writer-is-ready");
        let mut writer = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3>>\"$1\"; : > \"$2\"; sleep 0.05")
            .arg("writer")
            .arg(&executable)
            .arg(&marker)
            .spawn()
            .expect("writer");
        for _ in 0..200 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(marker.exists(), "the writer did not open the browser");

        let version = probe_browser_version_with_retries(
            &executable,
            Duration::from_secs(5),
            test_spawn_retries(),
        )
        .await;
        let _ = writer.wait();

        assert_eq!(version.as_deref(), Some("126.0.6478.127"));
    }

    /// A binary that somebody else keeps open for writing cannot be
    /// executed; without the retries of the shared helper the probe gives up.
    #[tokio::test]
    async fn the_probe_gives_up_when_the_browser_stays_busy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("chrome");
        write_script(&executable, "echo 'Google Chrome 126.0.6478.127' >&2\n");

        // The writer holds the file open until the release file exists, so
        // the browser is busy for the whole probe.
        let marker = dir.path().join("writer-is-ready");
        let release = dir.path().join("writer-may-close");
        let mut writer = start_writer(&executable, &marker, &release);
        for _ in 0..200 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(marker.exists(), "the writer did not open the browser");

        // Without a single attempt to repeat, the start fails right away.
        let version =
            probe_browser_version_with_retries(&executable, Duration::from_secs(5), 0).await;

        // The writer may close the file now.
        fs::write(&release, "").expect("release the writer");
        let _ = writer.wait();

        assert_eq!(version, None, "the probe must not find a version");
    }

    /// A writer that holds a file open for writing.
    ///
    /// The file is opened for appending, so its content survives. The writer
    /// holds the file open until the release file exists; the marker tells
    /// the test that the file is open.
    fn start_writer(path: &Path, marker: &Path, release: &Path) -> std::process::Child {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3>>\"$1\"; : > \"$2\"; while [ ! -e \"$3\" ]; do sleep 0.01; done")
            .arg("writer")
            .arg(path)
            .arg(marker)
            .arg(release)
            .spawn()
            .expect("writer")
    }

    /// The number of attempts the probe of the tests gets.
    ///
    /// The environment variable `YTRAY_TEST_SPAWN_RETRIES` lowers the number:
    /// `0` reproduces the state before the shared helper was used, and the
    /// test of the probe then fails with
    /// `left: None / right: Some("126.0.6478.127")`.
    fn test_spawn_retries() -> usize {
        std::env::var("YTRAY_TEST_SPAWN_RETRIES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(crate::process::SPAWN_RETRIES)
    }

    #[tokio::test]
    async fn the_probe_kills_a_browser_that_does_not_answer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let executable = dir.path().join("chrome");
        // The stand-in records its pid and then blocks forever. `exec` keeps
        // the pid, so the recorded pid is the process the probe kills.
        write_script(
            &executable,
            &format!("echo $$ > {}\nexec sleep 30\n", pid_file.display()),
        );

        // The browser is started first and its output is read afterwards, so
        // the stand-in gets as much time as it needs to write its pid file:
        // a starved machine must not turn a healthy browser into a missing
        // pid file. Only the read of the output is bound by the timeout.
        let child = spawn_browser_with_retries(&executable, crate::process::SPAWN_RETRIES)
            .await
            .expect("the browser must start");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the browser did not write its pid file"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let started = std::time::Instant::now();
        let version = read_browser_version(child, Duration::from_millis(100)).await;
        let elapsed = started.elapsed();

        assert_eq!(version, None);
        // The timeout must fire quickly, not after the full five seconds.
        assert!(elapsed < Duration::from_secs(2), "elapsed: {elapsed:?}");
        // The browser must not survive the timeout.
        let pid = fs::read_to_string(&pid_file).expect("pid file");
        let pid = pid.trim();
        assert!(!pid.is_empty());
        // The kill is asynchronous, so the process is not gone the moment the
        // probe returns: `kill_on_drop` only schedules the SIGKILL and the
        // signal still has to be delivered and acted upon. Asserting the
        // process is dead right away therefore races against the kernel and
        // fails intermittently. Poll for the death instead, with a bounded
        // deadline so a genuinely surviving browser still fails the test.
        assert!(
            wait_for_process_to_exit(pid, Duration::from_secs(2)).await,
            "the browser process {pid} was still running after 2s"
        );
    }

    /// Wait until the process is gone, but no longer than `timeout`.
    ///
    /// Returns `true` once the process is no longer running, `false` if it is
    /// still running when the timeout expires.
    async fn wait_for_process_to_exit(pid: &str, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if !crate::process::testutil::process_is_running(pid) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn a_runtime_can_be_serialised_for_the_tauri_boundary() {
        let runtime = BrowserRuntime {
            id: uuid::Uuid::new_v4().to_string(),
            name: "Google Chrome".to_string(),
            version: "126.0.6478.127".to_string(),
            architecture: "x64".to_string(),
            executable_path: PathBuf::from("/usr/bin/google-chrome"),
            source: RuntimeSource::System,
            kind: BrowserKind::Chrome,
        };

        let json = serde_json::to_string(&runtime).expect("serialise");
        assert!(json.contains("\"source\":\"System\""));
        assert!(json.contains("\"kind\":\"Chrome\""));
        let restored: BrowserRuntime = serde_json::from_str(&json).expect("deserialise");
        assert_eq!(restored, runtime);
    }

    /// Write a small executable stand-in for a browser.
    fn write_executable(path: &Path) {
        write_script(path, "exit 0\n");
    }

    /// Write an executable shell stand-in for a browser.
    fn write_script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}")).expect("write file");
        let mut permissions = fs::metadata(path).expect("stat file").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("set permissions");
    }
}

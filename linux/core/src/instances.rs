//! The store of the browser instances.
//!
//! The instances live in one file, `instances.json`, that holds the history
//! of every browser the user started:
//!
//! ```json
//! { "instances": [ { "id": "…", "name": "…", "status": "running" } ] }
//! ```
//!
//! The file is written the way the macOS app writes its state: the key
//! names are the ones of the macOS model (macOS `BrowserInstance`,
//! `darwin/Sources/YTray/Models.swift:356`), the status is a lower case
//! word and the timestamps are ISO-8601 with a `Z` suffix. A record
//! therefore looks the same on both platforms.
//!
//! The rules the rest of the application may rely on:
//!
//! * The file is written atomically — a temporary file in the same
//!   directory is renamed over it — and with mode `0600`, because a record
//!   names the profiles and the pages of the user.
//! * Every change is written through: [`InstanceStore::upsert`],
//!   [`InstanceStore::set_status`] and [`InstanceStore::remove`] change the
//!   store and the file in one step. The file holds the state of the store
//!   at the moment of the write, so it is never older than the store, and
//!   two writes never interleave. Between a change and the write that
//!   follows it the file is briefly the older of the two; once the write
//!   is done the two hold the same instances.
//! * The consolidation of the history can drop the record that was just
//!   handed in, see [`InstanceStore::upsert`].
//! * A file that cannot be parsed is moved out of the way as
//!   `instances.json.corrupt-<timestamp>`, the diagnostic log is told about
//!   it and the store starts empty. A missing file is not an error.
//! * The history is consolidated the way the macOS app consolidates it
//!   (`consolidateHistoryBadges`): among the instances that are not
//!   running, only the newest one of every identity badge is kept.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::diagnostics::DiagnosticLog;
use crate::fsutil;

/// The name of the instance file.
///
/// It is the name of the file when the path of the store carries no name of
/// its own, and the name the temporary file of a write is derived from.
const INSTANCES_FILE_NAME: &str = "instances.json";

/// The layout of the timestamp in the name of a backup of a corrupt file.
const CORRUPT_BACKUP_TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// The errors of the instance store.
#[derive(Debug, Error)]
pub enum InstanceError {
    /// The instance file could not be read.
    #[error("cannot read the instance file {path}: {source}")]
    Read {
        /// The path of the file that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// The instance file could not be written.
    #[error("cannot write the instance file {path}: {source}")]
    Write {
        /// The path of the file that could not be written.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// A corrupt instance file could not be backed up.
    #[error("cannot back up the corrupt instance file {path}: {source}")]
    Backup {
        /// The path of the instance file.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// The instances could not be serialized.
    #[error("cannot serialize the instances: {0}")]
    Serialize(#[from] serde_json::Error),

    /// There is no browser instance with the given id.
    #[error("there is no browser instance with the id {0}")]
    UnknownId(String),
}

/// The result of an operation of the instance store.
pub type Result<T> = std::result::Result<T, InstanceError>;

/// The status of a browser instance (macOS `InstanceStatus`).
///
/// The names of the file are the lower case words of the macOS enum, whose
/// raw values are `running`, `stopped` and `failed`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InstanceStatus {
    /// The browser is running.
    Running,
    /// The browser was stopped.
    Stopped,
    /// The browser could not be started, or it died.
    Failed,
}

/// One browser instance (macOS `BrowserInstance`).
///
/// The key names of the file are the ones of the macOS model: the plain
/// camel case spelling of a field, and the spelling of the acronyms of the
/// macOS app — `runtimeID`, `processID`, `startURL`, `lastPageURL` and
/// `pluginIDs` — for the fields whose name ends in an acronym.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserInstance {
    /// The identifier of the instance.
    pub id: String,
    /// The name the user gave the instance.
    pub name: String,
    /// The identifier of the browser runtime of the instance.
    #[serde(rename = "runtimeID")]
    pub runtime_id: String,
    /// The name of the browser runtime, for example `Google Chrome`.
    pub runtime_name: String,
    /// The version of the browser runtime.
    pub runtime_version: String,
    /// The kind of the browser runtime, for example `chrome`.
    pub runtime_kind: String,
    /// The source of the browser runtime, for example `system`.
    pub runtime_source: String,
    /// The mode the browser was started in, for example `debug`.
    pub mode: String,
    /// The process id of the browser, as long as it runs.
    #[serde(rename = "processID")]
    pub process_id: Option<u32>,
    /// The port of the debug protocol of the browser.
    pub debug_port: u16,
    /// The path of the profile of the instance.
    pub profile_path: String,
    /// The address the browser was started with.
    #[serde(rename = "startURL")]
    pub start_url: String,
    /// The moment the browser was started.
    ///
    /// The value is an ISO-8601 timestamp in UTC with seconds and the `Z`
    /// suffix, for example `2026-12-11T13:24:00Z` — the format of the
    /// macOS `.iso8601` date encoding. The format is fixed width and always
    /// UTC, so the lexical order of two timestamps is their chronological
    /// order; the history consolidation relies on it.
    pub started_at: Option<String>,
    /// The status of the instance.
    pub status: InstanceStatus,
    /// The path of the last screenshot of the instance.
    pub last_screenshot_path: Option<String>,
    /// The path of the thumbnail of the instance.
    pub thumbnail_path: Option<String>,
    /// The moment the thumbnail was written.
    ///
    /// The value has the same format as [`BrowserInstance::started_at`].
    pub thumbnail_updated_at: Option<String>,
    /// The title of the page the browser shows.
    pub last_page_title: Option<String>,
    /// The address of the page the browser shows.
    #[serde(rename = "lastPageURL")]
    pub last_page_url: Option<String>,
    /// The badge that names the identity of the instance.
    ///
    /// The badge decides the colour of the instance — see
    /// [`crate::identity`]. It is the spelling of the macOS `dockBadge`.
    pub identity_badge: String,
    /// The settings the instance was started with.
    ///
    /// The value is the snapshot of the launch settings. It must not carry
    /// credential material: the macOS model does not encode the proxy
    /// password either. The live proxy password of the Linux launch
    /// settings is never part of a snapshot, because the settings store
    /// keeps it out of the settings file. The *preset* proxy password is
    /// part of the settings file, so a snapshot that is taken from the
    /// settings store can carry it in clear text — the macOS app has the
    /// same exposure. The caller that builds a snapshot decides what goes
    /// into it, and it must not put a password into it.
    pub settings_snapshot: serde_json::Value,
    /// The identifiers of the plugins the instance runs.
    #[serde(rename = "pluginIDs")]
    pub plugin_ids: Vec<String>,
}

impl BrowserInstance {
    /// A filled instance for the tests.
    #[cfg(test)]
    pub fn sample(id: &str) -> BrowserInstance {
        BrowserInstance {
            id: id.to_string(),
            name: format!("Instance {id}"),
            runtime_id: "runtime-id".to_string(),
            runtime_name: "Google Chrome".to_string(),
            runtime_version: "120.0.6099.109".to_string(),
            runtime_kind: "chrome".to_string(),
            runtime_source: "system".to_string(),
            mode: "debug".to_string(),
            process_id: Some(4242),
            debug_port: 9222,
            profile_path: format!("/home/u/.local/share/ytray/profiles/{id}"),
            start_url: "https://example.com".to_string(),
            started_at: Some("2026-12-11T12:00:00Z".to_string()),
            status: InstanceStatus::Running,
            last_screenshot_path: Some(format!("/home/u/.local/share/ytray/shots/{id}.png")),
            thumbnail_path: Some(format!("/home/u/.local/share/ytray/thumbs/{id}.png")),
            thumbnail_updated_at: Some("2026-12-11T12:00:05Z".to_string()),
            last_page_title: Some("Example Domain".to_string()),
            last_page_url: Some("https://example.com/".to_string()),
            identity_badge: "A".to_string(),
            settings_snapshot: serde_json::json!({ "debugPort": 9222 }),
            plugin_ids: vec!["plugin-1".to_string(), "plugin-2".to_string()],
        }
    }
}

/// Format a timestamp the way the instance file spells it.
///
/// The file holds the timestamps of the macOS app, which encodes a date
/// with `.iso8601`: the UTC time with seconds and the `Z` suffix, for
/// example `2026-12-11T13:24:00Z`. The format is fixed width and always
/// UTC, so the lexical order of two timestamps is their chronological
/// order.
pub fn format_timestamp(timestamp: &DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The content of the instance file.
///
/// The instances are generic, so the file can be read into the owned
/// instances and written from the instances of the store, without copying
/// them.
#[derive(Serialize, Deserialize, Debug)]
struct InstanceFile<T> {
    /// The instances of the file.
    instances: T,
}

/// The store of the browser instances.
///
/// The store keeps the instances in memory and writes them to the file of
/// the store. Every change is written through, so the file and the memory
/// never drift apart silently.
///
/// The store is meant to be used by one writer. A write takes the snapshot
/// of the instances and puts it into the file; the snapshot is taken while
/// the write lock is held, so the file holds the state of the store at the
/// moment of the write and two writes never interleave. A change that
/// happens while a write is running is written by the write that follows
/// it.
pub struct InstanceStore {
    /// The path of the instance file.
    path: PathBuf,
    /// The instances of the store, in the order they were added.
    items: Mutex<Vec<BrowserInstance>>,
    /// The lock of a write.
    ///
    /// It keeps two writes from interleaving and holds the snapshot of a
    /// write, so the file never holds a state that is older than the
    /// store.
    write_lock: Mutex<()>,
}

impl InstanceStore {
    /// Open the store of the instance file at `path`.
    ///
    /// * A missing file yields an empty store.
    /// * A file that cannot be parsed is backed up as
    ///   `instances.json.corrupt-<timestamp>`, the diagnostic log is told
    ///   about it and an empty store is returned.
    /// * Every other I/O failure is reported.
    pub fn load(path: impl Into<PathBuf>) -> Result<InstanceStore> {
        let path = path.into();
        let items = read_instances(&path)?;
        Ok(InstanceStore {
            path,
            items: Mutex::new(items),
            write_lock: Mutex::new(()),
        })
    }

    /// The path of the instance file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Every instance of the store, the history included, in the order the
    /// instances were added.
    pub fn list(&self) -> Vec<BrowserInstance> {
        self.lock().clone()
    }

    /// The instances that are running.
    pub fn running(&self) -> Vec<BrowserInstance> {
        self.lock()
            .iter()
            .filter(|item| item.status == InstanceStatus::Running)
            .cloned()
            .collect()
    }

    /// Add an instance to the store, or replace the one that carries the
    /// same id.
    ///
    /// A replaced instance keeps its place in the list, a new instance is
    /// appended. The change is written to the file before the call returns.
    ///
    /// The consolidation of the history runs after the insert, so the
    /// record that is handed in can be dropped again: when it is not
    /// running, when it carries an identity badge and when the store holds
    /// a newer instance of the same badge. This is the behaviour of the
    /// macOS app, whose `upsert` consolidates the history as well.
    pub fn upsert(&self, instance: BrowserInstance) -> Result<()> {
        {
            let mut items = self.lock();
            let position = items.iter().position(|item| item.id == instance.id);
            match position {
                Some(position) => items[position] = instance,
                None => items.push(instance),
            }
            consolidate_history(&mut items);
        }
        self.save()
    }

    /// Set the status of the instance with the given id.
    ///
    /// The change is written to the file before the call returns. An id
    /// that the store does not know is an error: a typo must not pass
    /// unnoticed.
    pub fn set_status(&self, id: &str, status: InstanceStatus) -> Result<()> {
        {
            let mut items = self.lock();
            let Some(item) = items.iter_mut().find(|item| item.id == id) else {
                return Err(InstanceError::UnknownId(id.to_string()));
            };
            item.status = status;
        }
        self.save()
    }

    /// Remove the instance with the given id.
    ///
    /// The change is written to the file before the call returns. An id
    /// that the store does not know is an error.
    pub fn remove(&self, id: &str) -> Result<()> {
        {
            let mut items = self.lock();
            let Some(position) = items.iter().position(|item| item.id == id) else {
                return Err(InstanceError::UnknownId(id.to_string()));
            };
            items.remove(position);
        }
        self.save()
    }

    /// Write the instances to the file of the store.
    ///
    /// The history is consolidated before the file is written, so the file
    /// never holds an instance that the history has dropped.
    ///
    /// The write holds the write lock while it takes the snapshot of the
    /// instances, so the file holds the state of the store at the moment of
    /// the write and two writes never interleave. The file is therefore
    /// never older than the store, and once the write is done the two hold
    /// the same instances. A change that happens while the write is running
    /// is written by the write that follows it.
    pub fn save(&self) -> Result<()> {
        let _write = self
            .write_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let contents = {
            let mut items = self.lock();
            consolidate_history(&mut items);
            let file = InstanceFile {
                instances: &items[..],
            };
            serde_json::to_vec_pretty(&file)?
        };
        write_private_atomic(&self.path, &contents)
    }

    /// The items of the store.
    ///
    /// The tests use the lock to poison it on purpose.
    #[cfg(test)]
    fn items(&self) -> &Mutex<Vec<BrowserInstance>> {
        &self.items
    }

    /// The lock of the store.
    ///
    /// A poisoned lock is recovered instead of panicking: a thread that
    /// died with the lock in its hand must not take the application down.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<BrowserInstance>> {
        self.items.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// Keep only the newest instance of every identity badge.
///
/// This is the port of the macOS `consolidateHistoryBadges`
/// (`darwin/Sources/YTray/InstanceStore.swift:1108`): among the instances
/// that are not running, only the newest one of every identity badge is
/// kept and the older ones of the same badge are dropped. A running
/// instance is never dropped, and an instance without a badge is never
/// consolidated.
///
/// The newest instance is the one with the greatest
/// [`BrowserInstance::started_at`]. The timestamps are compared as strings,
/// which is their chronological order as long as they have the documented
/// format.
fn consolidate_history(items: &mut Vec<BrowserInstance>) {
    let mut newest: HashMap<String, (Option<String>, String)> = HashMap::new();
    for item in items.iter() {
        if item.status == InstanceStatus::Running || item.identity_badge.is_empty() {
            continue;
        }
        newest
            .entry(item.identity_badge.clone())
            .and_modify(|current| {
                if item.started_at > current.0 {
                    current.0 = item.started_at.clone();
                    current.1 = item.id.clone();
                }
            })
            .or_insert_with(|| (item.started_at.clone(), item.id.clone()));
    }
    items.retain(|item| {
        item.status == InstanceStatus::Running
            || item.identity_badge.is_empty()
            || newest
                .get(&item.identity_badge)
                .is_some_and(|(_, id)| id == &item.id)
    });
}

/// Read the instances of an instance file.
///
/// A missing file yields no instances, a file that cannot be parsed is
/// backed up and yields no instances, and every other I/O failure is
/// reported.
fn read_instances(path: &Path) -> Result<Vec<BrowserInstance>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(InstanceError::Read {
                path: path.to_path_buf(),
                source,
            })
        }
    };
    match serde_json::from_slice::<InstanceFile<Vec<BrowserInstance>>>(&bytes) {
        Ok(file) => Ok(file.instances),
        Err(error) => {
            // The file cannot be parsed: keep it as a backup, tell the
            // diagnostic log about it and start empty instead of losing
            // the instances for good.
            //
            // The log holds the kind of the failure, not the raw error: a
            // parse error quotes the value that broke it and that value
            // may hold a secret. The path is kept, it names no secret.
            let log = DiagnosticLog::new(log_root_for(path));
            log.error(
                "instances.corrupt",
                format!(
                    "{}: the file cannot be parsed ({:?})",
                    path.display(),
                    error.classify()
                ),
            );
            backup_corrupt_file(path)?;
            Ok(Vec::new())
        }
    }
}

/// The root of the diagnostic log of an instance file.
///
/// The log lives in the `logs` directory next to the instance file. That is
/// the place `AppPaths::logs_dir` names, because both the instance file and
/// the log directory are children of the data directory of the frozen
/// layout — the two agree only because of that layout, which the test
/// `the_log_root_is_the_log_directory_of_the_layout` pins down.
fn log_root_for(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("logs"),
        _ => PathBuf::from("logs"),
    }
}

/// Move an instance file that cannot be parsed out of the way.
fn backup_corrupt_file(path: &Path) -> Result<()> {
    let backup = corrupt_backup_path(path);
    fs::rename(path, &backup).map_err(|source| InstanceError::Backup {
        path: path.to_path_buf(),
        source,
    })
}

/// The name of the backup of a corrupt instance file.
///
/// The name carries the UTC timestamp of the backup, for example
/// `instances.json.corrupt-20261211T131500Z`. A second backup inside the
/// same second is numbered.
fn corrupt_backup_path(path: &Path) -> PathBuf {
    let stamp = Utc::now()
        .format(CORRUPT_BACKUP_TIMESTAMP_FORMAT)
        .to_string();
    let name = file_name_of(path);
    let base = format!("{name}.corrupt-{stamp}");
    let mut candidate = path.with_file_name(&base);
    let mut counter = 1;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{base}-{counter}"));
        counter += 1;
    }
    candidate
}

/// The name of the file of a path.
fn file_name_of(path: &Path) -> String {
    fsutil::file_name_of(path, INSTANCES_FILE_NAME)
}

/// Write a file with owner only permissions, atomically.
///
/// The content goes to a temporary file in the same directory that is
/// renamed over the target, so a crash cannot leave a half written file
/// behind. The machinery lives in [`crate::fsutil`], so the settings file
/// and the instance file are written the same way.
fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    fsutil::write_private_atomic(path, contents, INSTANCES_FILE_NAME).map_err(|source| {
        InstanceError::Write {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use chrono::{TimeZone, Utc};
    use serde_json::Value;

    use super::{
        format_timestamp, log_root_for, BrowserInstance, InstanceError, InstanceStatus,
        InstanceStore,
    };
    use crate::paths::AppPaths;

    /// The key names the macOS app writes (R-39).
    const MACOS_KEYS: [&str; 22] = [
        "id",
        "name",
        "runtimeID",
        "runtimeName",
        "runtimeVersion",
        "runtimeKind",
        "runtimeSource",
        "mode",
        "processID",
        "debugPort",
        "profilePath",
        "startURL",
        "startedAt",
        "status",
        "lastScreenshotPath",
        "thumbnailPath",
        "thumbnailUpdatedAt",
        "lastPageTitle",
        "lastPageURL",
        "identityBadge",
        "settingsSnapshot",
        "pluginIDs",
    ];

    /// The key names a plain camel case spelling would produce (R-39).
    const MANGLED_KEYS: [&str; 5] = [
        "runtimeId",
        "processId",
        "startUrl",
        "lastPageUrl",
        "pluginIds",
    ];

    /// Read the instance file of a store as JSON.
    fn read_file(path: &Path) -> Value {
        let contents = fs::read_to_string(path).expect("the instance file exists");
        serde_json::from_str(&contents).expect("the instance file holds JSON")
    }

    /// The keys of the first instance of an instance file.
    fn first_instance_keys(path: &Path) -> Vec<String> {
        let raw = read_file(path);
        let instance = raw["instances"][0]
            .as_object()
            .expect("the file holds an instance object");
        instance.keys().cloned().collect()
    }

    #[test]
    fn store_keeps_history_after_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        let mut instance = BrowserInstance::sample("id-1");
        instance.status = InstanceStatus::Running;
        store.upsert(instance).unwrap();
        store.set_status("id-1", InstanceStatus::Stopped).unwrap();
        let all = store.list();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, InstanceStatus::Stopped);
        assert_eq!(store.running().len(), 0);
        let reloaded = InstanceStore::load(path).unwrap();
        assert_eq!(reloaded.list().len(), 1);
    }

    #[test]
    fn writes_the_macos_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        store.upsert(BrowserInstance::sample("id-1")).unwrap();

        let keys = first_instance_keys(&path);
        for expected in MACOS_KEYS {
            assert!(
                keys.iter().any(|key| key == expected),
                "the key {expected} is missing, the file holds {keys:?}"
            );
        }
        for unwanted in MANGLED_KEYS {
            assert!(
                !keys.iter().any(|key| key == unwanted),
                "the key {unwanted} must not be written, the file holds {keys:?}"
            );
        }
    }

    #[test]
    fn writes_the_status_in_lower_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        store.upsert(BrowserInstance::sample("id-1")).unwrap();
        assert_eq!(read_file(&path)["instances"][0]["status"], "running");

        store.set_status("id-1", InstanceStatus::Stopped).unwrap();
        assert_eq!(read_file(&path)["instances"][0]["status"], "stopped");

        store.set_status("id-1", InstanceStatus::Failed).unwrap();
        assert_eq!(read_file(&path)["instances"][0]["status"], "failed");
    }

    #[test]
    fn writes_the_file_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        store.upsert(BrowserInstance::sample("id-1")).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn backs_up_a_corrupt_file_and_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        fs::write(&path, b"{ this is not json").unwrap();

        let store = InstanceStore::load(path.clone()).unwrap();
        assert!(store.list().is_empty());

        let entries: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        let backups: Vec<&String> = entries
            .iter()
            .filter(|name| name.starts_with("instances.json.corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "the file holds {entries:?}");
        assert!(
            !path.exists(),
            "the corrupt file must be moved out of the way"
        );
    }

    #[test]
    fn starts_empty_when_the_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");

        let store = InstanceStore::load(path.clone()).unwrap();
        assert!(store.list().is_empty());
        assert!(store.running().is_empty());
        assert!(!path.exists(), "reading must not write a file");
    }

    #[test]
    fn reports_an_unknown_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        let status = store.set_status("nope", InstanceStatus::Stopped);
        match status {
            Err(InstanceError::UnknownId(id)) => assert_eq!(id, "nope"),
            other => panic!("an unknown id must be reported as such, the call returned {other:?}"),
        }

        let removal = store.remove("nope");
        match removal {
            Err(InstanceError::UnknownId(id)) => assert_eq!(id, "nope"),
            other => panic!("an unknown id must be reported as such, the call returned {other:?}"),
        }
    }

    #[test]
    fn removes_an_instance_and_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        store.upsert(BrowserInstance::sample("id-1")).unwrap();
        store.upsert(BrowserInstance::sample("id-2")).unwrap();

        store.remove("id-1").unwrap();
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].id, "id-2");

        let reloaded = InstanceStore::load(path).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].id, "id-2");
    }

    #[test]
    fn keeps_the_newest_instance_of_a_badge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        let mut older = BrowserInstance::sample("id-1");
        older.identity_badge = "QA".to_string();
        older.status = InstanceStatus::Stopped;
        older.started_at = Some("2026-12-11T10:00:00Z".to_string());

        let mut newer = BrowserInstance::sample("id-2");
        newer.identity_badge = "QA".to_string();
        newer.status = InstanceStatus::Stopped;
        newer.started_at = Some("2026-12-11T12:00:00Z".to_string());

        store.upsert(older).unwrap();
        store.upsert(newer).unwrap();

        let ids: Vec<String> = store.list().iter().map(|item| item.id.clone()).collect();
        assert_eq!(ids, vec!["id-2".to_string()]);
    }

    #[test]
    fn keeps_a_running_instance_of_a_shared_badge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        let mut stopped = BrowserInstance::sample("id-1");
        stopped.identity_badge = "QA".to_string();
        stopped.status = InstanceStatus::Stopped;
        stopped.started_at = Some("2026-12-11T10:00:00Z".to_string());

        let mut running = BrowserInstance::sample("id-2");
        running.identity_badge = "QA".to_string();
        running.status = InstanceStatus::Running;
        running.started_at = Some("2026-12-11T09:00:00Z".to_string());

        store.upsert(stopped).unwrap();
        store.upsert(running).unwrap();

        let ids: Vec<String> = store.list().iter().map(|item| item.id.clone()).collect();
        assert_eq!(
            ids,
            vec!["id-1".to_string(), "id-2".to_string()],
            "a running instance is never consolidated away, and the stopped one is the newest of its badge"
        );
    }

    #[test]
    fn never_consolidates_an_instance_without_a_badge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        let mut older = BrowserInstance::sample("id-1");
        older.identity_badge = String::new();
        older.status = InstanceStatus::Stopped;
        older.started_at = Some("2026-12-11T10:00:00Z".to_string());

        let mut newer = BrowserInstance::sample("id-2");
        newer.identity_badge = String::new();
        newer.status = InstanceStatus::Stopped;
        newer.started_at = Some("2026-12-11T12:00:00Z".to_string());

        store.upsert(older).unwrap();
        store.upsert(newer).unwrap();

        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn replaces_an_instance_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        store.upsert(BrowserInstance::sample("id-1")).unwrap();
        store.upsert(BrowserInstance::sample("id-2")).unwrap();

        let mut changed = BrowserInstance::sample("id-1");
        changed.name = "Renamed".to_string();
        store.upsert(changed).unwrap();

        let ids: Vec<String> = store.list().iter().map(|item| item.id.clone()).collect();
        assert_eq!(ids, vec!["id-1".to_string(), "id-2".to_string()]);
        assert_eq!(store.list()[0].name, "Renamed");
    }

    #[test]
    fn round_trips_every_field_of_an_instance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();

        let mut instance = BrowserInstance::sample("id-1");
        instance.name = "The Name".to_string();
        instance.runtime_id = "runtime-9".to_string();
        instance.runtime_name = "Chromium".to_string();
        instance.runtime_version = "1.2.3".to_string();
        instance.runtime_kind = "chromium".to_string();
        instance.runtime_source = "portal".to_string();
        instance.mode = "headed".to_string();
        instance.process_id = Some(4242);
        instance.debug_port = 9333;
        instance.profile_path = "/home/u/profiles/id-1".to_string();
        instance.start_url = "https://example.org/start".to_string();
        instance.started_at = Some("2026-12-11T13:24:00Z".to_string());
        instance.status = InstanceStatus::Failed;
        instance.last_screenshot_path = Some("/home/u/shots/id-1.png".to_string());
        instance.thumbnail_path = Some("/home/u/thumbs/id-1.png".to_string());
        instance.thumbnail_updated_at = Some("2026-12-11T13:25:00Z".to_string());
        instance.last_page_title = Some("Example".to_string());
        instance.last_page_url = Some("https://example.org/".to_string());
        instance.identity_badge = "QA".to_string();
        instance.settings_snapshot =
            serde_json::json!({ "debugPort": 9333, "windowSize": { "width": 1280 } });
        instance.plugin_ids = vec!["plugin-1".to_string(), "plugin-2".to_string()];

        store.upsert(instance.clone()).unwrap();

        let reloaded = InstanceStore::load(path).unwrap();
        let stored = reloaded.list();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, instance.id);
        assert_eq!(stored[0].name, instance.name);
        assert_eq!(stored[0].runtime_id, instance.runtime_id);
        assert_eq!(stored[0].runtime_name, instance.runtime_name);
        assert_eq!(stored[0].runtime_version, instance.runtime_version);
        assert_eq!(stored[0].runtime_kind, instance.runtime_kind);
        assert_eq!(stored[0].runtime_source, instance.runtime_source);
        assert_eq!(stored[0].mode, instance.mode);
        assert_eq!(stored[0].process_id, instance.process_id);
        assert_eq!(stored[0].debug_port, instance.debug_port);
        assert_eq!(stored[0].profile_path, instance.profile_path);
        assert_eq!(stored[0].start_url, instance.start_url);
        assert_eq!(stored[0].started_at, instance.started_at);
        assert_eq!(stored[0].status, instance.status);
        assert_eq!(
            stored[0].last_screenshot_path,
            instance.last_screenshot_path
        );
        assert_eq!(stored[0].thumbnail_path, instance.thumbnail_path);
        assert_eq!(
            stored[0].thumbnail_updated_at,
            instance.thumbnail_updated_at
        );
        assert_eq!(stored[0].last_page_title, instance.last_page_title);
        assert_eq!(stored[0].last_page_url, instance.last_page_url);
        assert_eq!(stored[0].identity_badge, instance.identity_badge);
        assert_eq!(stored[0].settings_snapshot, instance.settings_snapshot);
        assert_eq!(stored[0].plugin_ids, instance.plugin_ids);
    }

    #[test]
    fn reports_a_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path).unwrap();

        // The directory of the file becomes a file, so the write cannot
        // succeed any more.
        fs::remove_dir(dir.path()).unwrap();
        fs::write(dir.path(), b"not a directory").unwrap();

        assert!(store.upsert(BrowserInstance::sample("id-1")).is_err());
        assert!(store.save().is_err());
    }

    #[test]
    fn reports_a_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"not a directory").unwrap();

        let path = blocker.join("instances.json");
        assert!(InstanceStore::load(path).is_err());
    }

    #[test]
    fn survives_a_poisoned_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        let store = InstanceStore::load(path.clone()).unwrap();
        store.upsert(BrowserInstance::sample("id-1")).unwrap();

        let items = store.items();
        std::thread::scope(|scope| {
            let poison = scope.spawn(|| {
                let _guard = items.lock().unwrap();
                panic!("the lock is poisoned on purpose");
            });
            assert!(poison.join().is_err());
        });

        assert_eq!(store.list().len(), 1);
        assert_eq!(store.running().len(), 1);
    }

    #[test]
    fn writes_the_timestamp_in_the_canonical_shape() {
        let moment = Utc.with_ymd_and_hms(2026, 12, 11, 13, 24, 0).unwrap();

        let text = format_timestamp(&moment);

        assert_eq!(
            text, "2026-12-11T13:24:00Z",
            "the timestamp must carry the Z suffix and a fixed width"
        );
        assert_eq!(text.len(), 20, "the format must not change its width");
    }

    #[test]
    fn compares_two_timestamps_as_strings() {
        let earlier = Utc.with_ymd_and_hms(2026, 12, 11, 13, 24, 0).unwrap();
        let later = Utc.with_ymd_and_hms(2026, 12, 11, 13, 24, 1).unwrap();

        let earlier_text = format_timestamp(&earlier);
        let later_text = format_timestamp(&later);

        assert!(
            earlier_text < later_text,
            "the lexical order of two timestamps must be their chronological order"
        );
        assert!(
            later_text > earlier_text,
            "the lexical order of two timestamps must be their chronological order"
        );
    }

    #[test]
    fn tells_the_log_about_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instances.json");
        fs::write(&path, b"{ this is not json").unwrap();

        let store = InstanceStore::load(path).unwrap();
        assert!(store.list().is_empty());

        let logs = dir.path().join("logs");
        let mut contents = String::new();
        for entry in fs::read_dir(&logs).unwrap() {
            let entry = entry.unwrap();
            contents.push_str(&fs::read_to_string(entry.path()).unwrap());
        }
        assert!(
            contents.contains("instances.corrupt"),
            "the log must name the event, it holds {contents:?}"
        );
        assert!(
            !contents.contains("this is not json"),
            "the log must not quote the content of the file, it holds {contents:?}"
        );
    }

    #[test]
    fn the_log_root_is_the_log_directory_of_the_layout() {
        let paths = AppPaths::resolve(None, None, Path::new("/home/u"));

        assert_eq!(
            log_root_for(&paths.instances_file),
            paths.logs_dir,
            "the diagnostic log of the instance file must land in the log directory of the layout"
        );
    }
}

//! Persisted launch settings for the Linux desktop build.
//!
//! The settings live in a single JSON file, `settings.json`, whose shape is
//! frozen by the macOS implementation
//! (`darwin/Sources/YTray/Models.swift`): a Linux install and a macOS
//! install must be able to share one file, so every key name, value type and
//! default is copied from the macOS model instead of being invented here.
//!
//! The rules the rest of the application may rely on:
//!
//! * The file always carries `configurationVersion` 5 — the version of the
//!   macOS model. An older file is migrated, never dropped: every key the
//!   file holds is kept and every key it lacks falls back to the macOS
//!   default.
//! * The keys are the macOS `CodingKeys`, including the acronyms that
//!   `camelCase` cannot produce (`defaultRuntimeID`, `homeURL`,
//!   `restrictWebRTC`, `defaultPluginIDs`).
//! * UUIDs are written in upper case, like the macOS `JSONEncoder` does,
//!   and lower case is accepted on the way in.
//! * The live proxy password is **not** part of `settings.json`: it lives in
//!   a credential file next to it (`settings.json.credentials`), and both
//!   files are created with mode `0600`.
//! * A file that cannot be parsed is kept as
//!   `settings.json.corrupt-<timestamp>` and the defaults are returned, so a
//!   broken file never keeps the application from starting.
//! * Writing is atomic: the file is written to a temporary file in the same
//!   directory and renamed over the old one, so a crash cannot leave a half
//!   written settings file behind.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use self::json_format::parse_timestamp;

/// The version of the configuration format.
///
/// The number is frozen: it matches the macOS
/// `LaunchSettings.currentConfigurationVersion`. Every file that is read is
/// migrated to this version, and every file that is written carries it.
pub const CONFIGURATION_VERSION: u32 = 5;

/// The configuration version that introduced the explicit
/// `ignoreCertificateErrors` choice.
///
/// Files older than this were written before the user could turn the
/// certificate check off, so they are migrated to "ignore errors".
const CERTIFICATE_DEFAULT_MIGRATION_VERSION: u32 = 2;

/// The default preset proxy server (macOS `defaultPresetProxyServer`).
const DEFAULT_PRESET_PROXY_SERVER: &str = "http://127.0.0.1:8083";

/// The default preset proxy host (macOS `presetProxyHost`).
const DEFAULT_PRESET_PROXY_HOST: &str = "127.0.0.1";

/// The default preset proxy port (macOS `presetProxyPort`).
const DEFAULT_PRESET_PROXY_PORT: u16 = 8083;

/// The default start page (macOS `homeURL`).
const DEFAULT_HOME_URL: &str = "chrome://newtab";

/// The default debugging port (macOS `debugPort`).
const DEFAULT_DEBUG_PORT: u16 = 9222;

/// Mode of the settings file and of the credential file: readable and
/// writable by the owner only.
///
/// The settings file holds the preset proxy password and the preset user
/// names, the credential file holds the live proxy password.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Mode of a directory the store creates for the settings file.
const PRIVATE_DIR_MODE: u32 = 0o700;

/// Suffix of the credential file that holds the live proxy password.
const CREDENTIAL_FILE_SUFFIX: &str = ".credentials";

/// Timestamp layout used in the name of a backed up corrupt file.
const CORRUPT_BACKUP_TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// Errors raised while reading or writing the settings.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// The settings file or the credential file could not be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// The path of the file that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// The settings file could not be written.
    #[error("cannot write the settings file {path}: {source}")]
    Write {
        /// The path of the file that could not be written.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// A corrupt settings file could not be backed up.
    #[error("cannot back up the corrupt settings file {path}: {source}")]
    Backup {
        /// The path of the settings file.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// The settings could not be serialized.
    #[error("cannot serialize the settings: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// The result of a settings operation.
pub type Result<T> = std::result::Result<T, SettingsError>;

/// The scheme of a proxy address (macOS `ProxyScheme`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyScheme {
    /// A plain HTTP proxy.
    Http,
    /// An HTTP proxy behind TLS.
    Https,
}

impl ProxyScheme {
    /// The port used when an address carries no explicit port
    /// (macOS `ProxyScheme.defaultPort`).
    pub fn default_port(self) -> u16 {
        match self {
            ProxyScheme::Http => 80,
            ProxyScheme::Https => 443,
        }
    }

    /// The wire name of the scheme (`http` or `https`).
    pub fn as_str(self) -> &'static str {
        match self {
            ProxyScheme::Http => "http",
            ProxyScheme::Https => "https",
        }
    }
}

impl std::fmt::Display for ProxyScheme {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProxyScheme {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "http" => Ok(ProxyScheme::Http),
            "https" => Ok(ProxyScheme::Https),
            other => Err(format!("unknown proxy scheme: {other}")),
        }
    }
}

/// A saved proxy preset (macOS `ProxyPreset`).
///
/// The JSON shape is frozen: `id`, `server`, `remark`, `username`,
/// `password` and `lastUsedAt`. The front end mirrors this shape.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPreset {
    /// The identifier of the preset.
    #[serde(serialize_with = "json_format::uuid_uppercase::serialize")]
    pub id: Uuid,
    /// The proxy address, for example `http://127.0.0.1:8083`.
    pub server: String,
    /// The name the user gave the preset.
    pub remark: String,
    /// The user name of the proxy account.
    pub username: String,
    /// The password of the proxy account.
    pub password: String,
    /// When the preset was used the last time.
    #[serde(serialize_with = "json_format::iso8601_seconds::serialize")]
    pub last_used_at: DateTime<Utc>,
}

impl Default for ProxyPreset {
    fn default() -> Self {
        ProxyPreset {
            id: Uuid::new_v4(),
            server: String::new(),
            remark: String::new(),
            username: String::new(),
            password: String::new(),
            last_used_at: Utc::now(),
        }
    }
}

impl<'de> Deserialize<'de> for ProxyPreset {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        Ok(ProxyPreset::from_raw(&raw))
    }
}

impl ProxyPreset {
    /// Read a preset from a stored JSON object.
    ///
    /// A missing key falls back to the default of the field, a key of the
    /// wrong type is ignored: a broken preset must not take the whole
    /// settings file down.
    fn from_raw(raw: &Value) -> ProxyPreset {
        ProxyPreset {
            id: raw_uuid(raw, "id").unwrap_or_else(Uuid::new_v4),
            server: raw_string(raw, "server").unwrap_or_default(),
            remark: raw_string(raw, "remark").unwrap_or_default(),
            username: raw_string(raw, "username").unwrap_or_default(),
            password: raw_string(raw, "password").unwrap_or_default(),
            last_used_at: raw_string(raw, "lastUsedAt")
                .and_then(|value| parse_timestamp(&value))
                .unwrap_or_else(Utc::now),
        }
    }
}

/// The settings that describe how a browser instance is launched
/// (macOS `LaunchSettings`).
///
/// The JSON keys are the macOS `CodingKeys`. `dockBadge` is the one macOS
/// key that has no counterpart here: Linux has no dock to badge.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchSettings {
    /// The version of the configuration format.
    pub configuration_version: u32,
    /// The runtime used when the user did not pick one.
    ///
    /// The key is left out of the file while no runtime is picked: the
    /// macOS encoder writes the key only when it has a value, so both
    /// platforms write the same file.
    #[serde(
        rename = "defaultRuntimeID",
        serialize_with = "json_format::uuid_option_uppercase::serialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_runtime_id: Option<Uuid>,
    /// The directory that holds the browser profiles.
    pub profile_root_path: String,
    /// The page a new instance opens.
    #[serde(rename = "homeURL")]
    pub home_url: String,
    /// The proxy the instances use.
    pub proxy_server: String,
    /// The user name of the proxy account.
    pub proxy_username: String,
    /// The password of the proxy account.
    ///
    /// It is never written to `settings.json`: the password lives in the
    /// credential file next to it, and the macOS model never persists it
    /// either.
    ///
    /// The value decides what happens to the credential file when the
    /// settings are saved:
    ///
    /// * `Some(password)` stores the password,
    /// * `Some("")` clears the stored password,
    /// * `None` means that the caller does not know the password and keeps
    ///   the stored one.
    #[serde(skip)]
    pub proxy_password: Option<String>,
    /// The ready to use proxy address of the preset.
    pub preset_proxy_server: String,
    /// The scheme of the preset proxy.
    pub preset_proxy_scheme: ProxyScheme,
    /// The host of the preset proxy.
    pub preset_proxy_host: String,
    /// The port of the preset proxy.
    pub preset_proxy_port: u16,
    /// The user name of the preset proxy account.
    pub preset_proxy_username: String,
    /// The password of the preset proxy account.
    pub preset_proxy_password: String,
    /// The name of the preset proxy.
    pub preset_proxy_remark: String,
    /// The address the preset proxy is checked against.
    pub preset_proxy_check_target: String,
    /// The presets the user used last.
    pub recent_proxy_presets: Vec<ProxyPreset>,
    /// The port the browser debugging interface listens on.
    pub debug_port: u16,
    /// Whether WebRTC is restricted in the instances.
    #[serde(rename = "restrictWebRTC")]
    pub restrict_web_rtc: bool,
    /// Whether the browser notifications are suppressed.
    pub disable_notifications: bool,
    /// Whether invalid certificates are accepted.
    pub ignore_certificate_errors: bool,
    /// Whether the "test type" browser variant is preferred.
    pub use_test_type: bool,
    /// Whether the instances are told apart by colour.
    pub colorize_browser_instances: bool,
    /// Whether Yakit is connected automatically.
    pub auto_connect_yakit: bool,
    /// Extra command line flags handed to the browser.
    pub additional_flags: String,
    /// The plugins that are enabled by default.
    #[serde(
        rename = "defaultPluginIDs",
        serialize_with = "json_format::uuid_list_uppercase::serialize"
    )]
    pub default_plugin_ids: Vec<Uuid>,
    /// Whether the MCP server starts with the application.
    pub mcp_auto_start: bool,
}

impl Default for LaunchSettings {
    /// The defaults of the macOS model.
    ///
    /// The implementation is written by hand on purpose: a derived `Default`
    /// would answer `0`, `false` and `""` for most fields, while macOS
    /// defaults to `chrome://newtab`, port `9222` and "on" for most flags.
    fn default() -> Self {
        LaunchSettings {
            configuration_version: CONFIGURATION_VERSION,
            default_runtime_id: None,
            profile_root_path: String::new(),
            home_url: DEFAULT_HOME_URL.to_string(),
            proxy_server: String::new(),
            proxy_username: String::new(),
            proxy_password: None,
            preset_proxy_server: DEFAULT_PRESET_PROXY_SERVER.to_string(),
            preset_proxy_scheme: ProxyScheme::Http,
            preset_proxy_host: DEFAULT_PRESET_PROXY_HOST.to_string(),
            preset_proxy_port: DEFAULT_PRESET_PROXY_PORT,
            preset_proxy_username: String::new(),
            preset_proxy_password: String::new(),
            preset_proxy_remark: String::new(),
            preset_proxy_check_target: String::new(),
            recent_proxy_presets: Vec::new(),
            debug_port: DEFAULT_DEBUG_PORT,
            restrict_web_rtc: true,
            disable_notifications: true,
            ignore_certificate_errors: true,
            use_test_type: true,
            colorize_browser_instances: true,
            auto_connect_yakit: true,
            additional_flags: String::new(),
            default_plugin_ids: Vec::new(),
            mcp_auto_start: true,
        }
    }
}

impl<'de> Deserialize<'de> for LaunchSettings {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        Ok(LaunchSettings::from_raw(&raw))
    }
}

impl LaunchSettings {
    /// Merge a stored JSON document into the settings.
    ///
    /// Every key the document lacks falls back to the macOS default, every
    /// key it holds is kept, and the configuration version is raised to
    /// [`CONFIGURATION_VERSION`]. The rules are the ones of the macOS
    /// `LaunchSettings.init(from:)`:
    ///
    /// * `ignoreCertificateErrors` is forced to `true` for files that were
    ///   written before version 2, because those files predate the choice.
    /// * A legacy `presetProxyServer` is split into scheme, host and port
    ///   when those keys are missing, and the address is rebuilt from them.
    pub fn migrate(raw: Value) -> LaunchSettings {
        LaunchSettings::from_raw(&raw)
    }

    /// Read the settings from a stored JSON document.
    fn from_raw(raw: &Value) -> LaunchSettings {
        let defaults = LaunchSettings::default();
        let saved_version = raw
            .get("configurationVersion")
            .and_then(Value::as_i64)
            .unwrap_or(0);

        // The preset proxy is stored three times: as a ready to use address
        // and as its parts. Older files only carry the address, so it is
        // split when the parts are missing (macOS `HTTPProxyAddress.split`).
        let legacy_server = raw_string(raw, "presetProxyServer")
            .unwrap_or_else(|| DEFAULT_PRESET_PROXY_SERVER.to_string());
        let legacy_endpoint = parse_proxy_address(&legacy_server);

        let preset_proxy_scheme = raw_string(raw, "presetProxyScheme")
            .and_then(|value| value.parse::<ProxyScheme>().ok())
            .or_else(|| legacy_endpoint.as_ref().map(|endpoint| endpoint.scheme))
            .unwrap_or(defaults.preset_proxy_scheme);
        let preset_proxy_host = raw_string(raw, "presetProxyHost")
            .or_else(|| {
                legacy_endpoint
                    .as_ref()
                    .map(|endpoint| endpoint.host.clone())
            })
            .unwrap_or_else(|| defaults.preset_proxy_host.clone());
        let preset_proxy_port = raw_u16(raw, "presetProxyPort")
            .or_else(|| legacy_endpoint.as_ref().map(|endpoint| endpoint.port))
            .unwrap_or(defaults.preset_proxy_port);
        let preset_proxy_server =
            build_proxy_address(preset_proxy_scheme, &preset_proxy_host, preset_proxy_port)
                .unwrap_or_else(|| DEFAULT_PRESET_PROXY_SERVER.to_string());

        // Files written before version 2 could not turn the certificate
        // check off, so they always migrate to "ignore errors".
        let ignore_certificate_errors = if saved_version
            < CERTIFICATE_DEFAULT_MIGRATION_VERSION as i64
        {
            true
        } else {
            raw_bool(raw, "ignoreCertificateErrors").unwrap_or(defaults.ignore_certificate_errors)
        };

        LaunchSettings {
            configuration_version: CONFIGURATION_VERSION,
            default_runtime_id: raw_uuid(raw, "defaultRuntimeID"),
            profile_root_path: raw_string(raw, "profileRootPath")
                .unwrap_or(defaults.profile_root_path),
            home_url: raw_string(raw, "homeURL").unwrap_or(defaults.home_url),
            proxy_server: raw_string(raw, "proxyServer").unwrap_or(defaults.proxy_server),
            proxy_username: raw_string(raw, "proxyUsername").unwrap_or(defaults.proxy_username),
            // The live proxy password is never read back from the settings
            // file: it lives in the credential file.
            proxy_password: None,
            preset_proxy_server,
            preset_proxy_scheme,
            preset_proxy_host,
            preset_proxy_port,
            preset_proxy_username: raw_string(raw, "presetProxyUsername")
                .unwrap_or(defaults.preset_proxy_username),
            preset_proxy_password: raw_string(raw, "presetProxyPassword")
                .unwrap_or(defaults.preset_proxy_password),
            preset_proxy_remark: raw_string(raw, "presetProxyRemark")
                .unwrap_or(defaults.preset_proxy_remark),
            preset_proxy_check_target: raw_string(raw, "presetProxyCheckTarget")
                .unwrap_or(defaults.preset_proxy_check_target),
            recent_proxy_presets: raw_presets(raw, "recentProxyPresets"),
            debug_port: raw_u16(raw, "debugPort").unwrap_or(defaults.debug_port),
            restrict_web_rtc: raw_bool(raw, "restrictWebRTC").unwrap_or(defaults.restrict_web_rtc),
            disable_notifications: raw_bool(raw, "disableNotifications")
                .unwrap_or(defaults.disable_notifications),
            ignore_certificate_errors,
            use_test_type: raw_bool(raw, "useTestType").unwrap_or(defaults.use_test_type),
            colorize_browser_instances: raw_bool(raw, "colorizeBrowserInstances")
                .unwrap_or(defaults.colorize_browser_instances),
            auto_connect_yakit: raw_bool(raw, "autoConnectYakit")
                .unwrap_or(defaults.auto_connect_yakit),
            additional_flags: raw_string(raw, "additionalFlags")
                .unwrap_or(defaults.additional_flags),
            default_plugin_ids: raw_uuid_list(raw, "defaultPluginIDs"),
            mcp_auto_start: raw_bool(raw, "mcpAutoStart").unwrap_or(defaults.mcp_auto_start),
        }
    }
}

/// The store that owns `settings.json`.
///
/// The store keeps no file handle: every read and every write goes to the
/// disk, so the settings are shared by every part of the application.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// Create the store for the settings file at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        SettingsStore { path: path.into() }
    }

    /// The path of the settings file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path of the credential file that holds the live proxy password.
    ///
    /// The file sits next to the settings file and carries its name with a
    /// `.credentials` suffix, so `settings.json` is answered by
    /// `settings.json.credentials`.
    pub fn credential_path(&self) -> PathBuf {
        credential_path_for(&self.path)
    }

    /// Read the settings.
    ///
    /// * A missing file yields the defaults.
    /// * A file that cannot be parsed is backed up as
    ///   `settings.json.corrupt-<timestamp>` and the defaults are returned.
    /// * Every other I/O failure is reported.
    ///
    /// The live proxy password is merged back in from the credential file
    /// when that file exists. It is merged in on every path, also when the
    /// settings file is missing or corrupt: the password is never lost
    /// together with the settings file.
    ///
    /// A credential file that exists but cannot be read is an error, not a
    /// missing password: a stored password never disappears unnoticed.
    pub fn read(&self) -> Result<LaunchSettings> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.with_stored_credential(LaunchSettings::default());
            }
            Err(error) => {
                return Err(SettingsError::Read {
                    path: self.path.clone(),
                    source: error,
                });
            }
        };

        let raw: Value = match serde_json::from_slice(&bytes) {
            Ok(raw) => raw,
            Err(_) => {
                // The file cannot be parsed: keep it as a backup and start
                // from the defaults instead of losing the settings.
                self.backup_corrupt_file()?;
                return self.with_stored_credential(LaunchSettings::default());
            }
        };

        self.with_stored_credential(LaunchSettings::migrate(raw))
    }

    /// Read the settings from `path`.
    ///
    /// The associated function is the one the application uses when it only
    /// knows the path of the settings file.
    pub fn load(path: impl Into<PathBuf>) -> Result<LaunchSettings> {
        Self::new(path).read()
    }

    /// Write the settings.
    ///
    /// The settings file is written atomically and with mode `0600`. The
    /// live proxy password is not part of it: it is written to the
    /// credential file next to it, also with mode `0600`.
    ///
    /// The password of `settings.proxy_password` decides what happens to
    /// the credential file:
    ///
    /// * `Some(password)` stores the password,
    /// * `Some("")` clears the stored password: the credential file is
    ///   removed,
    /// * `None` means that the caller does not know the password — a
    ///   settings object that was never read back from the store. The
    ///   stored password is kept then, so saving settings that never
    ///   carried the password cannot destroy it.
    pub fn save(&self, settings: &LaunchSettings) -> Result<()> {
        let mut stored = settings.clone();
        // The file always carries the current version, so a reader never has
        // to guess which migration to run.
        stored.configuration_version = CONFIGURATION_VERSION;
        let text = serde_json::to_string_pretty(&stored)?;
        write_private_atomic(&self.path, text.as_bytes())?;
        write_credential(&self.credential_path(), settings.proxy_password.as_deref())?;
        Ok(())
    }

    /// Merge the stored proxy password into the settings.
    ///
    /// The password lives in the credential file, so it is merged in on
    /// every path of `read`, also when the settings file is missing or
    /// corrupt: the password never gets lost together with the file.
    fn with_stored_credential(&self, mut settings: LaunchSettings) -> Result<LaunchSettings> {
        if let Some(password) = self.read_credential()? {
            settings.proxy_password = Some(password);
        }
        Ok(settings)
    }

    /// Read the live proxy password from the credential file.
    ///
    /// A missing file answers `None`. Every other error is reported: an
    /// unreadable credential file never looks like a missing one, so a
    /// stored password cannot silently vanish.
    fn read_credential(&self) -> Result<Option<String>> {
        let path = self.credential_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(SettingsError::Read { path, source });
            }
        };
        let password = match String::from_utf8(bytes) {
            Ok(password) => password,
            Err(error) => {
                return Err(SettingsError::Read {
                    path,
                    source: io::Error::new(io::ErrorKind::InvalidData, error),
                });
            }
        };
        if password.is_empty() {
            Ok(None)
        } else {
            Ok(Some(password))
        }
    }

    /// Move a settings file that cannot be parsed out of the way.
    fn backup_corrupt_file(&self) -> Result<()> {
        let backup = self.corrupt_backup_path();
        fs::rename(&self.path, &backup).map_err(|error| SettingsError::Backup {
            path: self.path.clone(),
            source: error,
        })
    }

    /// The name of the backup of a corrupt settings file.
    ///
    /// The name carries the UTC timestamp of the backup, for example
    /// `settings.json.corrupt-20261211T131500Z`. A second backup inside the
    /// same second is numbered.
    fn corrupt_backup_path(&self) -> PathBuf {
        let stamp = Utc::now()
            .format(CORRUPT_BACKUP_TIMESTAMP_FORMAT)
            .to_string();
        let name = file_name_of(&self.path);
        let base = format!("{name}.corrupt-{stamp}");
        let mut candidate = self.path.with_file_name(&base);
        let mut counter = 1;
        while candidate.exists() {
            candidate = self.path.with_file_name(format!("{base}-{counter}"));
            counter += 1;
        }
        candidate
    }
}

/// The serde helpers that pin the JSON representation of the shared types.
///
/// The macOS app writes UUIDs in upper case (its `JSONEncoder` uses
/// `uuidString`) and dates in ISO-8601 with a `Z` suffix (its
/// `dateEncodingStrategy` is `.iso8601`). The Linux file uses the same
/// spelling so that one file can be read by both platforms.
///
/// The helpers only shape what is written: the way a file is read is the
/// lenient one of the macOS model, where a missing key falls back to the
/// default of the field and a key of another type is ignored. Lower case
/// UUIDs are accepted on the way in, because the reader parses them with
/// [`Uuid::parse_str`], which does not care about the case.
mod json_format {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::Serializer;
    use uuid::Uuid;

    /// A single UUID, written in upper case.
    pub mod uuid_uppercase {
        use super::*;

        pub fn serialize<S>(value: &Uuid, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&value.to_string().to_uppercase())
        }
    }

    /// An optional UUID, written in upper case.
    pub mod uuid_option_uppercase {
        use super::*;

        pub fn serialize<S>(value: &Option<Uuid>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            match value {
                Some(id) => serializer.serialize_str(&id.to_string().to_uppercase()),
                None => serializer.serialize_none(),
            }
        }
    }

    /// A list of UUIDs, written in upper case.
    pub mod uuid_list_uppercase {
        use super::*;

        pub fn serialize<S>(values: &[Uuid], serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.collect_seq(values.iter().map(|value| value.to_string().to_uppercase()))
        }
    }

    /// A timestamp, written as ISO-8601 in UTC with whole seconds.
    pub mod iso8601_seconds {
        use super::*;

        pub fn serialize<S>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::Secs, true))
        }
    }

    /// Read a timestamp written by the macOS app.
    ///
    /// ISO-8601 is accepted with a `Z` suffix, with an explicit offset and
    /// with a fraction of a second; a timestamp without a zone is read as
    /// UTC.
    pub fn parse_timestamp(text: &str) -> Option<DateTime<Utc>> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if let Ok(value) = DateTime::parse_from_rfc3339(text) {
            return Some(value.with_timezone(&Utc));
        }
        DateTime::parse_from_rfc3339(&format!("{text}Z"))
            .ok()
            .map(|value| value.with_timezone(&Utc))
    }
}

/// Read a string from a stored JSON object.
///
/// A missing key and a key of another type both answer `None`: the caller
/// falls back to the default of the field, exactly like the macOS model,
/// which reads a `null` like a missing key.
fn raw_string(raw: &Value, key: &str) -> Option<String> {
    raw.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Read a flag from a stored JSON object.
fn raw_bool(raw: &Value, key: &str) -> Option<bool> {
    raw.get(key).and_then(Value::as_bool)
}

/// Read a port from a stored JSON object.
fn raw_u16(raw: &Value, key: &str) -> Option<u16> {
    raw.get(key)
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
}

/// Read a UUID from a stored JSON object.
fn raw_uuid(raw: &Value, key: &str) -> Option<Uuid> {
    raw.get(key)
        .and_then(Value::as_str)
        .and_then(|value| Uuid::parse_str(value).ok())
}

/// Read a list of UUIDs from a stored JSON object.
fn raw_uuid_list(raw: &Value, key: &str) -> Vec<Uuid> {
    raw.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .filter_map(|value| Uuid::parse_str(value).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Read a list of presets from a stored JSON object.
fn raw_presets(raw: &Value, key: &str) -> Vec<ProxyPreset> {
    raw.get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().map(ProxyPreset::from_raw).collect())
        .unwrap_or_default()
}

/// The parts of a proxy address.
struct ProxyEndpoint {
    scheme: ProxyScheme,
    host: String,
    port: u16,
}

/// Read a proxy address (macOS `HTTPProxyAddress.split`).
///
/// The address may carry a scheme or not (`127.0.0.1:8083` is read as an
/// HTTP address), the port may be missing (the default port of the scheme
/// is used then) and the host may be an IPv6 literal in brackets.
fn parse_proxy_address(value: &str) -> Option<ProxyEndpoint> {
    let mut candidate = value.trim().to_string();
    if candidate.is_empty() {
        return None;
    }
    if !candidate.contains("://") {
        candidate = format!("http://{candidate}");
    }
    // A trailing colon is an unfinished port, not an address.
    if candidate.ends_with(':') {
        return None;
    }
    let (scheme, remainder) = candidate.split_once("://")?;
    let scheme = scheme.parse::<ProxyScheme>().ok()?;
    let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
    let authority = &remainder[..authority_end];
    let tail = &remainder[authority_end..];
    // A path, a query or a fragment is not part of a proxy address.
    if !(tail.is_empty() || tail == "/") {
        return None;
    }
    // User information is not part of a proxy address.
    if authority.contains('@') {
        return None;
    }
    let (host, port) = split_host_and_port(authority)?;
    if host.is_empty() {
        return None;
    }
    Some(ProxyEndpoint {
        scheme,
        host: strip_brackets(&host).to_string(),
        port: port.unwrap_or_else(|| scheme.default_port()),
    })
}

/// Build a proxy address (macOS `HTTPProxyAddress.build`).
///
/// The host may be an IPv6 literal with or without brackets; the address
/// always carries the port.
///
/// A host that carries a colon but is no IPv6 literal is not bracketed: the
/// build fails, and the caller falls back to the default address while the
/// stored host is kept.
fn build_proxy_address(scheme: ProxyScheme, host: &str, port: u16) -> Option<String> {
    let host = strip_brackets(host.trim());
    if host.is_empty()
        || host.contains("://")
        || host.contains('/')
        || host.contains('@')
        || port == 0
    {
        return None;
    }
    let host = if host.contains(':') {
        if !is_ipv6_literal(host) {
            return None;
        }
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Some(format!("{scheme}://{host}:{port}"))
}

/// Whether the host is an IPv6 literal.
///
/// An IPv6 literal carries at least two colons (`::1`) and consists of the
/// hexadecimal digits, the colons and the dots of an IPv4 part. A host that
/// carries a single colon (`a:b`) is not one: it is a host with a port in
/// it, which the address builder does not accept.
fn is_ipv6_literal(host: &str) -> bool {
    host.matches(':').count() >= 2
        && host
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == ':' || character == '.')
}

/// Split the authority of an address into its host and its optional port.
fn split_host_and_port(authority: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port = match &rest[end + 1..] {
            "" => None,
            tail => Some(parse_port(tail.strip_prefix(':')?)?),
        };
        return Some((host, port));
    }
    // A bare IPv6 literal is not a valid authority.
    if authority.matches(':').count() > 1 {
        return None;
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), Some(parse_port(port)?))),
        None => Some((authority.to_string(), None)),
    }
}

/// Read a port of an address: it must be a number between 1 and 65535.
fn parse_port(value: &str) -> Option<u16> {
    let port = value.parse::<u16>().ok()?;
    if port == 0 {
        None
    } else {
        Some(port)
    }
}

/// Remove the brackets of an IPv6 literal.
fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

/// The path of the credential file that belongs to a settings file.
fn credential_path_for(settings_path: &Path) -> PathBuf {
    let name = file_name_of(settings_path);
    settings_path.with_file_name(format!("{name}{CREDENTIAL_FILE_SUFFIX}"))
}

/// The name of a file, with a fallback for a path without a name.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string())
}

/// Write a file with owner only permissions, atomically.
///
/// The content goes to a temporary file in the same directory that is
/// renamed over the target, so a crash cannot leave a half written file
/// behind.
fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_private_dir(parent).map_err(|source| SettingsError::Write {
                path: path.to_path_buf(),
                source,
            })?;
        }
    }
    let (temporary, mut file) =
        create_temporary_file(path).map_err(|source| SettingsError::Write {
            path: path.to_path_buf(),
            source,
        })?;
    let temporary_path = temporary.clone();
    let written = (|| -> io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary_path, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(|source| SettingsError::Write {
        path: path.to_path_buf(),
        source,
    })
}

/// Write the credential file that holds the live proxy password.
///
/// The password decides what happens to the file:
///
/// * a password is written to it,
/// * an empty password removes it: a cleared password must not stay on
///   the disk,
/// * a missing password leaves the stored one alone: the caller simply
///   does not know it.
fn write_credential(path: &Path, password: Option<&str>) -> Result<()> {
    match password {
        Some(password) if !password.is_empty() => write_private_atomic(path, password.as_bytes()),
        Some(_) => remove_credential(path),
        None => Ok(()),
    }
}

/// Remove the credential file.
fn remove_credential(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(SettingsError::Write {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// The number of names that are tried for a temporary file.
const TEMPORARY_FILE_ATTEMPTS: u32 = 32;

/// Create the temporary file a private file is written to.
///
/// The file is created, never opened: an existing file is never truncated,
/// so a file that holds a secret cannot be clobbered by a process that
/// picked the same name. A name that is taken is skipped.
fn create_temporary_file(path: &Path) -> io::Result<(PathBuf, File)> {
    for counter in 0..TEMPORARY_FILE_ATTEMPTS {
        let candidate = temporary_path_for(path, counter);
        match create_private_file(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free temporary file name for {}", path.display()),
    ))
}

/// The path of the temporary file a settings file is written to.
///
/// The name carries the process id and the time, so two processes rarely
/// pick the same name. `counter` separates the names of one process.
fn temporary_path_for(path: &Path, counter: u32) -> PathBuf {
    let name = file_name_of(path);
    let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    path.with_file_name(format!(
        "{name}.tmp-{}-{stamp}-{counter}",
        std::process::id()
    ))
}

/// Create a directory with owner only permissions.
fn create_private_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(PRIVATE_DIR_MODE);
    builder.create(path)?;
    restrict_permissions(path, PRIVATE_DIR_MODE)
}

/// Create a file with owner only permissions.
///
/// The file is created, never opened: an existing file is never truncated.
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    options.mode(PRIVATE_FILE_MODE);
    let file = options.open(path)?;
    // The mode only applies to a file that this call creates and it is
    // filtered through the process umask, so the mode of the file is set
    // explicitly as well: an existing file must never keep a wider mode.
    if let Err(error) = restrict_permissions(path, PRIVATE_FILE_MODE) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// Restrict `path` to `mode`.
///
/// The error of the change is reported: a file that cannot be made
/// private is not used, neither for the settings nor for the credential.
fn restrict_permissions(path: &Path, mode: u32) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if metadata.permissions().mode() & 0o777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::LaunchSettings;
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    fn settings_path(dir: &Path) -> PathBuf {
        dir.join("settings.json")
    }

    fn credential_path(dir: &Path) -> PathBuf {
        dir.join("settings.json.credentials")
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn stamp() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 11, 13, 24, 0).unwrap()
    }

    /// The time a corrupt backup was made, taken from its name.
    ///
    /// The name carries the time as `settings.json.corrupt-<time>`, for
    /// example `settings.json.corrupt-20261211T131500Z`. A second backup
    /// inside the same second is numbered.
    fn corrupt_backup_timestamp(name: &str) -> i64 {
        let stamp = name
            .strip_prefix("settings.json.corrupt-")
            .unwrap_or_else(|| panic!("unexpected backup name: {name}"));
        let stamp = stamp.split('-').next().unwrap_or(stamp);
        let parsed = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%SZ")
            .unwrap_or_else(|error| panic!("unexpected backup name {name}: {error}"));
        chrono::Utc.from_utc_datetime(&parsed).timestamp()
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let store = super::SettingsStore::new(path.clone());
        let settings = LaunchSettings {
            proxy_server: "http://127.0.0.1:8080".into(),
            debug_port: 9333,
            ..LaunchSettings::default()
        };
        store.save(&settings).unwrap();
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_server, "http://127.0.0.1:8080");
        assert_eq!(loaded.debug_port, 9333);
        assert_eq!(loaded.configuration_version, super::CONFIGURATION_VERSION);
    }

    #[test]
    fn migrates_older_configuration_without_losing_values() {
        let raw = json!({"configurationVersion": 3, "proxyServer": "http://127.0.0.1:9000"});
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.proxy_server, "http://127.0.0.1:9000");
        assert_eq!(migrated.configuration_version, super::CONFIGURATION_VERSION);
        assert_eq!(migrated.debug_port, 9222);
    }

    #[test]
    fn writes_camel_case_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        super::SettingsStore::new(path.clone())
            .save(&LaunchSettings::default())
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"configurationVersion\": 5"));
        assert!(text.contains("\"debugPort\": 9222"));
    }

    #[test]
    fn writes_the_macos_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let settings = LaunchSettings {
            default_runtime_id: Some(
                Uuid::parse_str("e621e1f8-c36c-495a-93fc-0c247a3e6e5f").unwrap(),
            ),
            default_plugin_ids: vec![
                Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap()
            ],
            ..LaunchSettings::default()
        };
        super::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for key in [
            "configurationVersion",
            "defaultRuntimeID",
            "homeURL",
            "restrictWebRTC",
            "defaultPluginIDs",
            "debugPort",
            "recentProxyPresets",
            "presetProxyServer",
            "presetProxyScheme",
            "presetProxyHost",
            "presetProxyPort",
            "mcpAutoStart",
            "additionalFlags",
            "useTestType",
            "colorizeBrowserInstances",
            "autoConnectYakit",
            "ignoreCertificateErrors",
            "disableNotifications",
            "proxyServer",
            "proxyUsername",
            "profileRootPath",
            "presetProxyUsername",
            "presetProxyPassword",
            "presetProxyRemark",
            "presetProxyCheckTarget",
        ] {
            assert!(
                text.contains(&format!("\"{key}\"")),
                "the key {key} is missing from {text}"
            );
        }
        for key in [
            "defaultRuntimeId",
            "homeUrl",
            "restrictWebRtc",
            "defaultPluginIds",
        ] {
            assert!(
                !text.contains(&format!("\"{key}\"")),
                "the key {key} must not be written to {text}"
            );
        }
    }

    #[test]
    fn writes_uuids_in_upper_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let settings = LaunchSettings {
            default_runtime_id: Some(
                Uuid::parse_str("e621e1f8-c36c-495a-93fc-0c247a3e6e5f").unwrap(),
            ),
            ..LaunchSettings::default()
        };
        super::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("E621E1F8-C36C-495A-93FC-0C247A3E6E5F"),
            "the uuid must be upper case: {text}"
        );
    }

    #[test]
    fn leaves_the_default_runtime_id_out_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        super::SettingsStore::new(path.clone())
            .save(&LaunchSettings::default())
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("defaultRuntimeID"),
            "the key must be left out while no runtime is picked: {text}"
        );
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.default_runtime_id, None);
    }

    #[test]
    fn accepts_lower_case_uuids_on_the_way_in() {
        let raw = json!({
            "configurationVersion": 5,
            "defaultRuntimeID": "e621e1f8-c36c-495a-93fc-0c247a3e6e5f",
            "defaultPluginIDs": ["11111111-1111-1111-1111-111111111111"]
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(
            migrated.default_runtime_id,
            Some(Uuid::parse_str("e621e1f8-c36c-495a-93fc-0c247a3e6e5f").unwrap())
        );
        assert_eq!(
            migrated.default_plugin_ids,
            vec![Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap()]
        );
    }

    #[test]
    fn writes_the_proxy_port_as_a_number() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        super::SettingsStore::new(path.clone())
            .save(&LaunchSettings::default())
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"presetProxyPort\": 8083"),
            "the port must be a json number: {text}"
        );
    }

    #[test]
    fn keeps_the_proxy_password_out_of_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let settings = LaunchSettings {
            proxy_password: Some("s3cret".into()),
            ..LaunchSettings::default()
        };
        super::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("s3cret"), "the password leaked: {text}");
        assert!(!text.contains("proxyPassword"), "the key leaked: {text}");

        let credential = credential_path(dir.path());
        assert!(credential.exists(), "the credential file must be written");
        assert_eq!(fs::read_to_string(&credential).unwrap(), "s3cret");
        assert_eq!(mode_of(&credential), 0o600);

        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn never_reads_the_proxy_password_from_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::write(
            &path,
            r#"{"configurationVersion":5,"proxyPassword":"leaked"}"#,
        )
        .unwrap();
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_password, None);
    }

    #[test]
    fn merges_the_stored_password_when_the_settings_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(credential_path(dir.path()), "s3cret").unwrap();
        let loaded = super::SettingsStore::load(settings_path(dir.path())).unwrap();
        assert_eq!(loaded.proxy_password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn merges_the_stored_password_when_the_settings_file_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::write(&path, "{not json").unwrap();
        fs::write(credential_path(dir.path()), "s3cret").unwrap();
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn reports_an_error_when_the_credential_file_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the place of the credential file cannot be read:
        // the password is not missing, the file is broken.
        fs::create_dir(credential_path(dir.path())).unwrap();
        let error = super::SettingsStore::load(settings_path(dir.path())).unwrap_err();
        match error {
            super::SettingsError::Read { path, .. } => {
                assert_eq!(path, credential_path(dir.path()));
            }
            other => panic!("an unreadable credential file must be reported, got {other:?}"),
        }
    }

    #[test]
    fn keeps_the_stored_password_when_the_settings_carry_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let store = super::SettingsStore::new(path.clone());
        let stored = LaunchSettings {
            proxy_password: Some("s3cret".into()),
            ..LaunchSettings::default()
        };
        store.save(&stored).unwrap();
        // A settings object that was never read back does not know the
        // password, so saving it must not destroy the stored one.
        store.save(&LaunchSettings::default()).unwrap();
        assert_eq!(
            fs::read_to_string(credential_path(dir.path())).unwrap(),
            "s3cret"
        );
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn clears_the_stored_password_when_the_settings_carry_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let store = super::SettingsStore::new(path.clone());
        let stored = LaunchSettings {
            proxy_password: Some("s3cret".into()),
            ..LaunchSettings::default()
        };
        store.save(&stored).unwrap();
        let cleared = LaunchSettings {
            proxy_password: Some(String::new()),
            ..LaunchSettings::default()
        };
        store.save(&cleared).unwrap();
        assert!(
            !credential_path(dir.path()).exists(),
            "the cleared password must be gone"
        );
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_password, None);
    }

    #[test]
    fn creates_the_settings_file_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        super::SettingsStore::new(path.clone())
            .save(&LaunchSettings::default())
            .unwrap();
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn migrates_a_v3_file_without_losing_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::write(
            &path,
            r#"{"configurationVersion":3,"proxyServer":"http://127.0.0.1:9000"}"#,
        )
        .unwrap();
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.proxy_server, "http://127.0.0.1:9000");
        assert_eq!(loaded.debug_port, 9222);
        assert_eq!(loaded.configuration_version, super::CONFIGURATION_VERSION);
        assert!(loaded.ignore_certificate_errors);
    }

    #[test]
    fn keeps_the_certificate_choice_of_a_current_file() {
        let raw = json!({"configurationVersion": 5, "ignoreCertificateErrors": false});
        assert!(!LaunchSettings::migrate(raw).ignore_certificate_errors);
        let raw = json!({"configurationVersion": 2, "ignoreCertificateErrors": false});
        assert!(!LaunchSettings::migrate(raw).ignore_certificate_errors);
    }

    #[test]
    fn keeps_user_values_during_the_migration() {
        let raw = json!({
            "configurationVersion": 1,
            "homeURL": "https://example.com/start",
            "recentProxyPresets": [{
                "id": "11111111-1111-1111-1111-111111111111",
                "server": "http://127.0.0.1:8080",
                "remark": "lab",
                "username": "alice",
                "password": "pw",
                "lastUsedAt": "2026-12-11T13:24:00Z"
            }]
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.home_url, "https://example.com/start");
        assert_eq!(migrated.recent_proxy_presets.len(), 1);
        let preset = &migrated.recent_proxy_presets[0];
        assert_eq!(preset.server, "http://127.0.0.1:8080");
        assert_eq!(preset.remark, "lab");
        assert_eq!(preset.username, "alice");
        assert_eq!(preset.password, "pw");
        assert_eq!(preset.last_used_at, stamp());
    }

    #[test]
    fn splits_the_legacy_preset_proxy_server() {
        let raw =
            json!({"configurationVersion": 1, "presetProxyServer": "https://example.com:9000"});
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.preset_proxy_scheme, super::ProxyScheme::Https);
        assert_eq!(migrated.preset_proxy_host, "example.com");
        assert_eq!(migrated.preset_proxy_port, 9000);
        assert_eq!(migrated.preset_proxy_server, "https://example.com:9000");
    }

    #[test]
    fn splits_an_ipv6_legacy_proxy_server() {
        let raw = json!({"presetProxyServer": "http://[::1]:8080"});
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.preset_proxy_host, "::1");
        assert_eq!(migrated.preset_proxy_port, 8080);
        assert_eq!(migrated.preset_proxy_server, "http://[::1]:8080");
    }

    #[test]
    fn prefers_the_split_proxy_keys_over_the_legacy_string() {
        let raw = json!({
            "presetProxyServer": "http://legacy.example:1",
            "presetProxyScheme": "https",
            "presetProxyHost": "new.example",
            "presetProxyPort": 8443
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.preset_proxy_scheme, super::ProxyScheme::Https);
        assert_eq!(migrated.preset_proxy_host, "new.example");
        assert_eq!(migrated.preset_proxy_port, 8443);
        assert_eq!(migrated.preset_proxy_server, "https://new.example:8443");
    }

    #[test]
    fn falls_back_to_the_default_address_for_a_malformed_host() {
        let raw = json!({
            "configurationVersion": 5,
            "presetProxyHost": "a:b",
            "presetProxyPort": 8083
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.preset_proxy_host, "a:b");
        assert_eq!(migrated.preset_proxy_server, "http://127.0.0.1:8083");
    }

    #[test]
    fn builds_the_address_of_an_ipv6_host() {
        let raw = json!({
            "configurationVersion": 5,
            "presetProxyHost": "::1",
            "presetProxyPort": 8080
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.preset_proxy_host, "::1");
        assert_eq!(migrated.preset_proxy_server, "http://[::1]:8080");
    }

    #[test]
    fn backs_up_a_corrupt_file_and_returns_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::write(&path, "{not json").unwrap();
        let before = Utc::now().timestamp();
        let loaded = super::SettingsStore::load(path).unwrap();
        let after = Utc::now().timestamp();
        assert_eq!(loaded, LaunchSettings::default());
        let backups: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("settings.json.corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "the corrupt file must be backed up");
        let stamp = corrupt_backup_timestamp(&backups[0]);
        assert!(
            stamp >= before && stamp <= after,
            "the backup must carry the time of the backup: {stamp} is not between {before} and {after}"
        );
    }

    #[test]
    fn returns_the_defaults_when_the_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = super::SettingsStore::load(settings_path(dir.path())).unwrap();
        assert_eq!(loaded, LaunchSettings::default());
    }

    #[test]
    fn reports_an_io_error_when_the_file_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::create_dir(&path).unwrap();
        assert!(super::SettingsStore::load(path).is_err());
    }

    #[test]
    fn ignores_unknown_keys() {
        let raw = json!({
            "configurationVersion": 5,
            "dockBadge": "C",
            "somethingNew": {"a": 1}
        });
        let migrated = LaunchSettings::migrate(raw);
        assert_eq!(migrated.configuration_version, super::CONFIGURATION_VERSION);
        assert_eq!(migrated.home_url, "chrome://newtab");
    }

    #[test]
    fn normalizes_a_newer_configuration_version() {
        let raw = json!({"configurationVersion": 9});
        assert_eq!(
            LaunchSettings::migrate(raw).configuration_version,
            super::CONFIGURATION_VERSION
        );
    }

    #[test]
    fn round_trips_a_proxy_preset() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let mut settings = LaunchSettings::default();
        settings.recent_proxy_presets.push(super::ProxyPreset {
            id: Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap(),
            server: "http://127.0.0.1:8080".into(),
            remark: "lab".into(),
            username: "alice".into(),
            password: "pw".into(),
            last_used_at: stamp(),
        });
        super::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"lastUsedAt\""), "unexpected file: {text}");
        let loaded = super::SettingsStore::load(path).unwrap();
        assert_eq!(loaded.recent_proxy_presets, settings.recent_proxy_presets);
    }

    #[test]
    fn writes_the_last_used_timestamp_in_the_macos_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path(dir.path());
        let mut settings = LaunchSettings::default();
        settings.recent_proxy_presets.push(super::ProxyPreset {
            id: Uuid::parse_str("22222222-2222-2222-2222-222222222222").unwrap(),
            server: "http://127.0.0.1:8080".into(),
            remark: "lab".into(),
            username: "alice".into(),
            password: "pw".into(),
            last_used_at: stamp(),
        });
        super::SettingsStore::new(path.clone())
            .save(&settings)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\"lastUsedAt\": \"2026-12-11T13:24:00Z\""),
            "unexpected file: {text}"
        );
    }
}

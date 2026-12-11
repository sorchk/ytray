//! Filesystem layout for the Linux desktop build.
//!
//! Every artefact the application owns lives underneath two XDG roots:
//!
//! * `XDG_CONFIG_HOME` (default `~/.config`) holds user configuration and the
//!   autostart entry.
//! * `XDG_DATA_HOME` (default `~/.local/share`) holds mutable state: browser
//!   profiles, runtime installs and diagnostic logs.
//!
//! The XDG Base Directory specification requires absolute paths and treats an
//! empty environment variable as unset; both rules are honoured here so the
//! resolved layout never depends on the process working directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Directory name used underneath both XDG roots.
const APP_DIR: &str = "ytray";

/// Legacy, pre-XDG application directory, relative to the user's home.
const LEGACY_DIR: &str = ".ytray";

/// The absolute location of every file and directory the application owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// `<config_home>/ytray` — user configuration.
    pub config_dir: PathBuf,
    /// `<data_home>/ytray` — mutable state.
    pub data_dir: PathBuf,
    /// `<config_dir>/settings.json` — persisted settings.
    pub settings_file: PathBuf,
    /// `<data_dir>/instances.json` — persisted browser instances.
    pub instances_file: PathBuf,
    /// `<data_dir>/Profiles` — per-instance browser profiles.
    pub profiles_dir: PathBuf,
    /// `<data_dir>/Runtimes` — downloaded browser runtimes.
    pub runtimes_dir: PathBuf,
    /// `<data_dir>/logs` — diagnostic logs.
    pub logs_dir: PathBuf,
    /// `<data_dir>/token` — MCP bearer token.
    pub token_file: PathBuf,
    /// `<config_home>/autostart/ytray.desktop` — desktop autostart entry.
    pub autostart_file: PathBuf,
}

impl AppPaths {
    /// Resolve the layout from explicit XDG roots.
    ///
    /// `config_home` and `data_home` are the XDG overrides. Per the XDG Base
    /// Directory specification an override that is empty or relative is
    /// invalid and the default location under `home` is used instead.
    pub fn resolve(config_home: Option<&Path>, data_home: Option<&Path>, home: &Path) -> AppPaths {
        let config_home = xdg_root(config_home, home.join(".config"));
        let data_home = xdg_root(data_home, home.join(".local").join("share"));

        let config_dir = config_home.join(APP_DIR);
        let data_dir = data_home.join(APP_DIR);

        AppPaths {
            settings_file: config_dir.join("settings.json"),
            instances_file: data_dir.join("instances.json"),
            profiles_dir: data_dir.join("Profiles"),
            runtimes_dir: data_dir.join("Runtimes"),
            logs_dir: data_dir.join("logs"),
            token_file: data_dir.join("token"),
            autostart_file: config_home.join("autostart").join("ytray.desktop"),
            config_dir,
            data_dir,
        }
    }

    /// Resolve the layout from the process environment.
    ///
    /// Reads `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `HOME`. When `HOME` is
    /// unset the filesystem root is used so that every resolved path stays
    /// absolute.
    pub fn from_env() -> AppPaths {
        Self::from_env_with(|key| std::env::var_os(key))
    }

    /// Resolve the layout from an injectable environment lookup.
    ///
    /// `get` yields the raw value of an environment variable, or `None` when
    /// the variable is unset. Injecting the lookup keeps the resolution rules
    /// testable without mutating the process environment.
    fn from_env_with(get: impl Fn(&str) -> Option<OsString>) -> AppPaths {
        let config_home = env_path(get("XDG_CONFIG_HOME"));
        let data_home = env_path(get("XDG_DATA_HOME"));
        let home = env_path(get("HOME")).unwrap_or_else(|| PathBuf::from("/"));
        Self::resolve(config_home.as_deref(), data_home.as_deref(), &home)
    }

    /// The legacy, pre-XDG application directory: `~/.ytray`.
    pub fn legacy_dir(home: &Path) -> PathBuf {
        home.join(LEGACY_DIR)
    }

    /// Whether data still has to be moved out of the legacy `~/.ytray`
    /// directory.
    ///
    /// True only while the legacy directory exists and the new settings file
    /// has not been written yet.
    pub fn needs_legacy_migration(&self, home: &Path) -> bool {
        Self::legacy_dir(home).exists() && !self.settings_file.exists()
    }
}

/// Read an environment value as a path, treating an empty value as unset.
fn env_path(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// The effective XDG root: the override when it is a usable absolute path,
/// the default location otherwise.
fn xdg_root(override_dir: Option<&Path>, default: PathBuf) -> PathBuf {
    match override_dir {
        Some(path) if !path.as_os_str().is_empty() && path.is_absolute() => path.to_path_buf(),
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::AppPaths;
    use std::ffi::OsString;
    use std::path::Path;

    #[test]
    fn resolves_xdg_defaults() {
        let paths = AppPaths::resolve(None, None, Path::new("/home/u"));
        assert_eq!(paths.config_dir, Path::new("/home/u/.config/ytray"));
        assert_eq!(paths.data_dir, Path::new("/home/u/.local/share/ytray"));
        assert_eq!(paths.logs_dir, Path::new("/home/u/.local/share/ytray/logs"));
        assert_eq!(
            paths.profiles_dir,
            Path::new("/home/u/.local/share/ytray/Profiles")
        );
        assert_eq!(
            paths.runtimes_dir,
            Path::new("/home/u/.local/share/ytray/Runtimes")
        );
        assert_eq!(
            paths.settings_file,
            Path::new("/home/u/.config/ytray/settings.json")
        );
        assert_eq!(
            paths.instances_file,
            Path::new("/home/u/.local/share/ytray/instances.json")
        );
        assert_eq!(
            paths.autostart_file,
            Path::new("/home/u/.config/autostart/ytray.desktop")
        );
    }

    #[test]
    fn honours_xdg_overrides() {
        let paths = AppPaths::resolve(
            Some(Path::new("/x/cfg")),
            Some(Path::new("/x/data")),
            Path::new("/home/u"),
        );
        assert_eq!(paths.settings_file, Path::new("/x/cfg/ytray/settings.json"));
        assert_eq!(paths.runtimes_dir, Path::new("/x/data/ytray/Runtimes"));
    }

    #[test]
    fn detects_legacy_directory() {
        let paths = AppPaths::resolve(None, None, Path::new("/home/u"));
        assert!(!paths.needs_legacy_migration(Path::new("/home/u")));
    }

    #[test]
    fn detects_legacy_directory_while_settings_are_missing() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let home = tmp.path();
        std::fs::create_dir_all(AppPaths::legacy_dir(home)).expect("create legacy dir");

        let paths = AppPaths::resolve(None, None, home);
        assert!(paths.needs_legacy_migration(home));

        // Once the new settings file exists there is nothing left to migrate.
        std::fs::create_dir_all(&paths.config_dir).expect("create config dir");
        std::fs::write(&paths.settings_file, "{}").expect("write settings file");
        assert!(!paths.needs_legacy_migration(home));
    }

    #[test]
    fn treats_empty_xdg_overrides_as_unset() {
        let paths = AppPaths::resolve(
            Some(Path::new("")),
            Some(Path::new("")),
            Path::new("/home/u"),
        );
        assert_eq!(paths.config_dir, Path::new("/home/u/.config/ytray"));
        assert_eq!(paths.data_dir, Path::new("/home/u/.local/share/ytray"));
    }

    #[test]
    fn ignores_relative_xdg_overrides() {
        let paths = AppPaths::resolve(
            Some(Path::new("rel/cfg")),
            Some(Path::new("rel/data")),
            Path::new("/home/u"),
        );
        assert_eq!(paths.config_dir, Path::new("/home/u/.config/ytray"));
        assert_eq!(paths.data_dir, Path::new("/home/u/.local/share/ytray"));
    }

    #[test]
    fn legacy_dir_points_at_dot_ytray() {
        assert_eq!(
            AppPaths::legacy_dir(Path::new("/home/u")),
            Path::new("/home/u/.ytray")
        );
    }

    #[test]
    fn from_env_reads_the_xdg_variables() {
        let env = |key: &str| match key {
            "XDG_CONFIG_HOME" => Some(OsString::from("/x/cfg")),
            "XDG_DATA_HOME" => Some(OsString::from("/x/data")),
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let paths = AppPaths::from_env_with(env);
        assert_eq!(paths.config_dir, Path::new("/x/cfg/ytray"));
        assert_eq!(paths.data_dir, Path::new("/x/data/ytray"));
        assert_eq!(paths.settings_file, Path::new("/x/cfg/ytray/settings.json"));
        assert_eq!(paths.runtimes_dir, Path::new("/x/data/ytray/Runtimes"));
        assert_eq!(
            paths.instances_file,
            Path::new("/x/data/ytray/instances.json")
        );
        assert_eq!(
            paths.autostart_file,
            Path::new("/x/cfg/autostart/ytray.desktop")
        );
    }

    #[test]
    fn from_env_reads_home_when_the_xdg_variables_are_unset() {
        let env = |key: &str| match key {
            "HOME" => Some(OsString::from("/home/u")),
            _ => None,
        };
        let paths = AppPaths::from_env_with(env);
        assert_eq!(paths.config_dir, Path::new("/home/u/.config/ytray"));
        assert_eq!(paths.data_dir, Path::new("/home/u/.local/share/ytray"));
    }

    #[test]
    fn from_env_without_any_environment_stays_absolute() {
        // Neither the XDG overrides nor HOME are available: the layout must
        // still be absolute instead of hanging off the working directory.
        let paths = AppPaths::from_env_with(|_| None);
        assert!(paths.config_dir.is_absolute());
        assert!(paths.data_dir.is_absolute());
        assert!(paths.config_dir.ends_with("ytray"));
        assert!(paths.data_dir.ends_with("ytray"));
    }

    #[test]
    fn from_env_uses_the_process_environment() {
        // Smoke test for the real environment lookup: the layout must be
        // well-formed whatever the process environment holds.
        let paths = AppPaths::from_env();
        assert!(paths.config_dir.ends_with("ytray"));
        assert!(paths.data_dir.ends_with("ytray"));
        assert!(paths.settings_file.starts_with(&paths.config_dir));
        assert!(paths.instances_file.starts_with(&paths.data_dir));
    }
}

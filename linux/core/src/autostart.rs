//! XDG autostart management for the Linux desktop build.
//!
//! The desktop entry is a plain text file in `<config_home>/autostart`, the
//! location the XDG Base Directory specification reserves for applications
//! that start with the session.
//!
//! This module holds the whole behaviour so that it can be tested without a
//! desktop session: the entry is written and removed, and the state of the
//! entry is reported.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fsutil;
use crate::paths::AppPaths;

/// The desktop entry file of the application.
pub const DESKTOP_ENTRY_NAME: &str = "ytray.desktop";

/// The mode of the directory that holds the entry.
///
/// The directory has to be readable by the desktop session, unlike the
/// private directories of the application itself.
const AUTOSTART_DIR_MODE: u32 = 0o755;

/// The mode of the entry itself: readable by the desktop session.
const AUTOSTART_FILE_MODE: u32 = 0o644;

/// The current state of the desktop autostart entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartState {
    /// The entry exists and is enabled.
    Enabled,
    /// The entry does not exist: the application does not start with the session.
    Disabled,
    /// The state cannot be determined, for example because the configuration
    /// directory cannot be created or written.
    Unavailable,
}

/// An error of the autostart management.
#[derive(Debug, thiserror::Error)]
pub enum AutostartError {
    /// A path that has to be absolute is not.
    #[error("the path is not absolute: {0}")]
    NotAbsolute(PathBuf),
    /// The directory that holds the entry could not be created.
    #[error("failed to create the autostart directory {path}: {source}")]
    CreateDirectory {
        /// The directory that could not be created.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
    /// The permissions of a path could not be changed.
    #[error("failed to set the permissions of {path}: {source}")]
    Permissions {
        /// The path whose permissions could not be changed.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
    /// The entry could not be written.
    #[error("failed to write the autostart entry {path}: {source}")]
    Write {
        /// The entry that could not be written.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
    /// The entry could not be removed.
    #[error("failed to remove the autostart entry {path}: {source}")]
    Remove {
        /// The entry that could not be removed.
        path: PathBuf,
        /// The underlying I/O failure.
        source: std::io::Error,
    },
}

/// The content of the desktop entry for `executable`.
///
/// The content is fixed so that it can be compared literally, across the
/// platforms of the application. The `Exec=` value is quoted, as the desktop
/// entry specification asks for a path that holds reserved characters.
pub fn desktop_entry_contents(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=YTray\n\
         Comment=YTray browser manager\n\
         Exec=\"{}\"\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        executable.display()
    )
}

/// The current state of the autostart entry.
///
/// The entry exists: it is enabled. The entry is missing: it is disabled as
/// long as its directory can be created or is writable. Every other I/O
/// failure leaves the state unknown.
pub fn autostart_state(paths: &AppPaths) -> AutostartState {
    let entry = &paths.autostart_file;
    match fs::metadata(entry) {
        Ok(metadata) => {
            if metadata.is_file() {
                AutostartState::Enabled
            } else {
                AutostartState::Unavailable
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(directory) = entry.parent() else {
                return AutostartState::Unavailable;
            };
            if directory.as_os_str().is_empty() {
                return AutostartState::Unavailable;
            }
            // The writability of the directory is probed, not guessed from
            // its permissions: the mode of a directory says nothing about
            // the rights of the user that owns it.
            match ensure_autostart_dir(directory) {
                Ok(()) if directory_is_writable(directory) => AutostartState::Disabled,
                _ => AutostartState::Unavailable,
            }
        }
        Err(_) => AutostartState::Unavailable,
    }
}

/// Turn the autostart entry on or off.
///
/// Turning it on writes the entry for `executable`, turning it off removes
/// it. A missing entry counts as turned off, so turning it off twice is not
/// an error.
pub fn set_autostart(
    paths: &AppPaths,
    enabled: bool,
    executable: &Path,
) -> Result<(), AutostartError> {
    let entry = &paths.autostart_file;
    if !entry.is_absolute() {
        return Err(AutostartError::NotAbsolute(entry.clone()));
    }
    if enabled {
        if !executable.is_absolute() {
            return Err(AutostartError::NotAbsolute(executable.to_path_buf()));
        }
        let directory = entry
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| AutostartError::NotAbsolute(entry.clone()))?;
        ensure_autostart_dir(directory).map_err(|source| AutostartError::CreateDirectory {
            path: directory.to_path_buf(),
            source,
        })?;
        fsutil::restrict_permissions(directory, AUTOSTART_DIR_MODE).map_err(|source| {
            AutostartError::Permissions {
                path: directory.to_path_buf(),
                source,
            }
        })?;

        let contents = desktop_entry_contents(executable);
        fsutil::write_private_atomic(entry, contents.as_bytes(), DESKTOP_ENTRY_NAME).map_err(
            |source| AutostartError::Write {
                path: entry.clone(),
                source,
            },
        )?;
        // The atomic write leaves a file with owner only permissions, the
        // desktop session has to be able to read the entry.
        fsutil::restrict_permissions(entry, AUTOSTART_FILE_MODE).map_err(|source| {
            AutostartError::Permissions {
                path: entry.clone(),
                source,
            }
        })?;
        Ok(())
    } else {
        match fs::remove_file(entry) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(AutostartError::Remove {
                path: entry.clone(),
                source,
            }),
        }
    }
}

/// Create the directory that holds the entry, when it is missing.
///
/// The directory is created with the mode of the other readable directories
/// of the desktop session, not with the private mode of the application: the
/// desktop has to be able to find the entry.
fn ensure_autostart_dir(directory: &Path) -> io::Result<()> {
    if directory.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(AUTOSTART_DIR_MODE);
    builder.create(directory)?;
    fsutil::restrict_permissions(directory, AUTOSTART_DIR_MODE)
}

/// Whether a file can be created in `directory`.
///
/// The check is a probe: a file with a unique name is created and removed
/// again. The mode of the directory alone would not answer the question,
/// because it does not tell whether the user may write in it.
fn directory_is_writable(directory: &Path) -> bool {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let probe = directory.join(format!(
        ".ytray-autostart-probe-{}-{stamp}",
        std::process::id()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// The paths of a temporary home directory.
    fn temporary_paths() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().expect("temporary directory");
        let paths = AppPaths::resolve(None, None, tmp.path());
        (tmp, paths)
    }

    /// The names of the files of a directory.
    fn names_of(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// The mode of a path.
    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn desktop_entry_contents_match_the_template() {
        let contents = desktop_entry_contents(Path::new("/opt/ytray/ytray"));

        assert_eq!(
            contents,
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=YTray\n\
             Comment=YTray browser manager\n\
             Exec=\"/opt/ytray/ytray\"\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n"
        );
    }

    #[test]
    fn the_written_entry_matches_the_generated_contents() {
        let (_tmp, paths) = temporary_paths();
        let executable = Path::new("/opt/ytray/ytray");

        set_autostart(&paths, true, executable).expect("enable autostart");

        let written = fs::read_to_string(&paths.autostart_file).expect("read the entry");
        assert_eq!(written, desktop_entry_contents(executable));
    }

    #[test]
    fn an_enabled_entry_is_reported_as_enabled() {
        let (_tmp, paths) = temporary_paths();

        set_autostart(&paths, true, Path::new("/opt/ytray/ytray")).expect("enable autostart");

        assert_eq!(autostart_state(&paths), AutostartState::Enabled);
    }

    #[test]
    fn a_disabled_entry_is_removed_and_reported_as_disabled() {
        let (_tmp, paths) = temporary_paths();
        set_autostart(&paths, true, Path::new("/opt/ytray/ytray")).expect("enable autostart");

        set_autostart(&paths, false, Path::new("/opt/ytray/ytray")).expect("disable autostart");

        assert!(!paths.autostart_file.exists());
        assert_eq!(autostart_state(&paths), AutostartState::Disabled);
    }

    #[test]
    fn disabling_a_missing_entry_succeeds() {
        let (_tmp, paths) = temporary_paths();

        set_autostart(&paths, false, Path::new("/opt/ytray/ytray")).expect("disable autostart");

        assert!(!paths.autostart_file.exists());
        assert_eq!(autostart_state(&paths), AutostartState::Disabled);
    }

    #[test]
    fn a_relative_executable_is_rejected_without_creating_a_file() {
        let (_tmp, paths) = temporary_paths();

        let error = set_autostart(&paths, true, Path::new("relative/ytray"))
            .expect_err("a relative executable must be rejected");

        assert!(matches!(error, AutostartError::NotAbsolute(_)));
        assert!(!paths.autostart_file.exists());
        assert!(
            !paths.autostart_file.parent().unwrap().exists(),
            "no directory must be created for a rejected executable"
        );
    }

    #[test]
    fn enabling_twice_is_idempotent_and_leaves_no_temporary_file() {
        let (_tmp, paths) = temporary_paths();
        let executable = Path::new("/opt/ytray/ytray");

        set_autostart(&paths, true, executable).expect("enable autostart");
        let first = fs::read_to_string(&paths.autostart_file).expect("read the entry");
        set_autostart(&paths, true, executable).expect("enable autostart again");
        let second = fs::read_to_string(&paths.autostart_file).expect("read the entry");

        assert_eq!(first, second);
        assert_eq!(
            names_of(paths.autostart_file.parent().unwrap()),
            vec![DESKTOP_ENTRY_NAME.to_string()],
            "the directory must hold the entry and nothing else"
        );
    }

    #[test]
    fn the_entry_is_readable_by_the_desktop_session() {
        let (_tmp, paths) = temporary_paths();

        set_autostart(&paths, true, Path::new("/opt/ytray/ytray")).expect("enable autostart");

        assert_eq!(mode_of(&paths.autostart_file), 0o644);
        assert_eq!(
            mode_of(paths.autostart_file.parent().unwrap()),
            0o755,
            "the directory of the entry must be readable by the desktop session"
        );
    }

    #[test]
    fn the_entry_lives_in_the_autostart_directory_of_the_config_home() {
        let tmp = tempfile::tempdir().expect("temporary directory");
        let paths = AppPaths::resolve(None, None, tmp.path());

        assert_eq!(
            paths.autostart_file,
            tmp.path()
                .join(".config")
                .join("autostart")
                .join("ytray.desktop")
        );
        assert!(
            !paths.autostart_file.starts_with(&paths.config_dir),
            "the entry must not live under the configuration directory of the application"
        );
    }

    #[test]
    fn an_unusable_configuration_directory_is_reported_as_unavailable() {
        let tmp = tempfile::tempdir().expect("temporary directory");
        // A file where the configuration home belongs: the directory of the
        // entry can never be created.
        let config_home = tmp.path().join(".config");
        fs::write(&config_home, b"not a directory").expect("write the blocking file");
        let paths = AppPaths::resolve(Some(&config_home), None, tmp.path());

        assert_eq!(autostart_state(&paths), AutostartState::Unavailable);
    }

    #[test]
    fn a_missing_entry_in_a_writable_directory_is_disabled() {
        let (_tmp, paths) = temporary_paths();

        assert_eq!(autostart_state(&paths), AutostartState::Disabled);
    }

    #[test]
    fn an_existing_private_directory_is_made_readable() {
        let tmp = tempfile::tempdir().expect("temporary directory");
        // The directory of the entry already exists, but only its owner may
        // read it: the desktop session would not find the entry in it.
        let directory = tmp.path().join("autostart");
        fs::create_dir(&directory).expect("create the autostart directory");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .expect("make the autostart directory private");
        let paths = AppPaths::resolve(Some(tmp.path()), None, tmp.path());
        let executable = Path::new("/opt/ytray/ytray");

        set_autostart(&paths, true, executable).expect("enable autostart");

        assert_eq!(
            mode_of(&directory),
            0o755,
            "the existing directory must be made readable by the desktop session"
        );
        assert_eq!(
            mode_of(&paths.autostart_file),
            0o644,
            "the entry must be readable by the desktop session"
        );
        assert_eq!(
            fs::read_to_string(&paths.autostart_file).expect("read the entry"),
            desktop_entry_contents(executable)
        );
    }

    #[test]
    fn a_blocked_path_reports_the_state_as_unavailable() {
        let tmp = tempfile::tempdir().expect("temporary directory");
        // A file where the configuration home belongs: the directory of the
        // entry can never be reached, so the state is unknown.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, b"not a directory").expect("write the blocking file");
        let paths = AppPaths::resolve(Some(&blocker), None, tmp.path());

        assert_eq!(autostart_state(&paths), AutostartState::Unavailable);
        assert!(
            !paths.autostart_file.exists(),
            "no entry may exist behind the blocking file"
        );
    }

    #[test]
    fn an_unwritable_directory_is_detected_by_the_probe() {
        // /proc/self is not a regular filesystem: a file cannot be created in
        // it, whoever the user is, so the probe has to report it as
        // unwritable.
        assert!(
            !directory_is_writable(Path::new("/proc/self")),
            "the probe must reject a directory that cannot be written in"
        );
        // A temporary directory is writable, as the control case.
        let tmp = tempfile::tempdir().expect("temporary directory");
        assert!(
            directory_is_writable(tmp.path()),
            "the probe must accept a writable directory"
        );
    }

    #[test]
    fn the_executable_of_a_relative_path_is_never_written() {
        let (_tmp, paths) = temporary_paths();
        let executable: PathBuf = PathBuf::from("ytray");

        assert!(set_autostart(&paths, true, &executable).is_err());
        assert!(!paths.autostart_file.exists());
    }
}

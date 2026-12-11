//! Shared filesystem helpers for the private files of the Linux build.
//!
//! The settings file, the credential file and the instance file are all
//! written the same way: the content goes to a temporary file in the same
//! directory that is renamed over the target, the file is created with mode
//! `0600` and the directory that holds it with mode `0700`. The helpers
//! live here, so the behaviour is defined once and every store writes its
//! file the same way.
//!
//! The rules the helpers follow:
//!
//! * A write is atomic: the content goes to a temporary file in the same
//!   directory that is renamed over the target, so a crash cannot leave a
//!   half written file behind.
//! * A temporary file is *created*, never opened: an existing file is never
//!   truncated, so a file that holds a secret cannot be clobbered by a
//!   process that picked the same name. A name that is taken is skipped and
//!   the next one is tried, up to [`TEMPORARY_FILE_ATTEMPTS`] names.
//! * The file is written with owner only permissions (`0600`) and the
//!   directory with owner only permissions (`0700`). The mode of a file is
//!   filtered through the process umask when it is created, so it is set
//!   explicitly afterwards as well.
//! * The failure of a permission change is reported: a file that cannot be
//!   made private is not used.
//!
//! The helpers report an I/O failure as a [`std::io::Error`]. Every store
//! maps that failure into its own error type, so the message a store shows
//! stays its own.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::Utc;

/// Mode of a private file: readable and writable by the owner only.
///
/// The macOS app writes its state with the same mode
/// (`darwin/Sources/YTray/InstanceStore.swift:1038`).
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// Mode of a private directory: the owner only.
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// The number of names that are tried for a temporary file.
const TEMPORARY_FILE_ATTEMPTS: u32 = 32;

/// Write a file with owner only permissions, atomically.
///
/// The content goes to a temporary file in the same directory that is
/// renamed over the target, so a crash cannot leave a half written file
/// behind. The directory of the target is created when it is missing.
///
/// `fallback_name` is the name of the target when the path carries no name
/// of its own; the temporary file is named after the target.
pub fn write_private_atomic(path: &Path, contents: &[u8], fallback_name: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_private_dir(parent)?;
        }
    }
    let (temporary, mut file) = create_temporary_file(path, fallback_name)?;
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
    written
}

/// Create the temporary file a private file is written to.
///
/// The file is created, never opened: an existing file is never truncated,
/// so a file that holds a secret cannot be clobbered by a process that
/// picked the same name. A name that is taken is skipped.
pub fn create_temporary_file(path: &Path, fallback_name: &str) -> io::Result<(PathBuf, File)> {
    for counter in 0..TEMPORARY_FILE_ATTEMPTS {
        let candidate = temporary_path_for(path, counter, fallback_name);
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

/// The path of the temporary file a private file is written to.
///
/// The name carries the process id and the time, so two processes rarely
/// pick the same name. `counter` separates the names of one process.
pub fn temporary_path_for(path: &Path, counter: u32, fallback_name: &str) -> PathBuf {
    let name = file_name_of(path, fallback_name);
    let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    path.with_file_name(format!(
        "{name}.tmp-{}-{stamp}-{counter}",
        std::process::id()
    ))
}

/// Create a directory with owner only permissions.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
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
pub fn create_private_file(path: &Path) -> io::Result<File> {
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
/// The error of the change is reported: a file that cannot be made private
/// is not used, neither for the settings nor for the credential.
pub fn restrict_permissions(path: &Path, mode: u32) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if metadata.permissions().mode() & 0o777 != mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// The name of a file, with a fallback for a path without a name.
///
/// `fallback_name` is the name of the file the caller expects, for example
/// `settings.json`.
pub fn file_name_of(path: &Path, fallback_name: &str) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| fallback_name.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::{
        create_private_dir, create_private_file, file_name_of, restrict_permissions,
        temporary_path_for, write_private_atomic, PRIVATE_DIR_MODE, PRIVATE_FILE_MODE,
    };

    /// The mode of a path.
    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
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

    #[test]
    fn writes_the_file_and_leaves_no_temporary_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        write_private_atomic(&path, b"first", "state.json").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        assert_eq!(
            names_of(dir.path()),
            vec!["state.json".to_string()],
            "the temporary file must be renamed over the target"
        );
    }

    #[test]
    fn replaces_the_content_of_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_private_atomic(&path, b"first", "state.json").unwrap();

        write_private_atomic(&path, b"second", "state.json").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "second",
            "the file must hold the new content and nothing else"
        );
        assert_eq!(names_of(dir.path()), vec!["state.json".to_string()]);
    }

    #[test]
    fn creates_the_directory_of_the_file_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        let path = nested.join("state.json");

        write_private_atomic(&path, b"content", "state.json").unwrap();

        assert_eq!(mode_of(&nested), PRIVATE_DIR_MODE);
        assert_eq!(mode_of(&path), PRIVATE_FILE_MODE);
    }

    #[test]
    fn the_written_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        write_private_atomic(&path, b"content", "state.json").unwrap();

        assert_eq!(
            mode_of(&path),
            0o600,
            "the file must not be readable by other users"
        );
    }

    #[test]
    fn a_created_file_is_never_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        fs::write(&path, b"keep me").unwrap();

        let error = create_private_file(&path).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "keep me",
            "an existing file must never be truncated"
        );
    }

    #[test]
    fn a_created_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");

        let file = create_private_file(&path).unwrap();
        drop(file);

        assert_eq!(mode_of(&path), PRIVATE_FILE_MODE);
    }

    #[test]
    fn a_created_directory_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");

        create_private_dir(&nested).unwrap();

        assert_eq!(mode_of(&nested), PRIVATE_DIR_MODE);
    }

    #[test]
    fn an_existing_directory_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        fs::create_dir(&nested).unwrap();

        create_private_dir(&nested).unwrap();

        assert!(nested.is_dir());
    }

    #[test]
    fn narrows_the_permissions_of_a_wide_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        fs::write(&path, b"content").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        restrict_permissions(&path, PRIVATE_FILE_MODE).unwrap();

        assert_eq!(mode_of(&path), PRIVATE_FILE_MODE);
    }

    #[test]
    fn the_temporary_name_carries_the_process_id_and_the_counter() {
        let path = Path::new("/tmp/state.json");

        let name = temporary_path_for(path, 3, "state.json")
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        assert!(name.starts_with("state.json.tmp-"), "{name}");
        assert!(name.ends_with("-3"), "{name}");
    }

    #[test]
    fn the_fallback_name_is_used_for_a_path_without_a_name() {
        assert_eq!(
            file_name_of(Path::new("/tmp/state.json"), "x.json"),
            "state.json"
        );
        assert_eq!(
            file_name_of(Path::new("/"), "instances.json"),
            "instances.json"
        );
    }
}

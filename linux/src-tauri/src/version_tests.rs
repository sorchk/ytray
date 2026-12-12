//! The version of the shell is the version of the repository.
//!
//! The `VERSION` file of the repository root is the single source of truth:
//! the release pipeline names the assets after it, the download page lists it
//! and the updater compares against it. If the shell reports a different
//! version, the updater can offer the same release again and the assets carry
//! a version that the binary does not know. These tests read the file again at
//! test time, so a drift between the file and the binary is caught by the
//! test suite instead of by a user.

use std::path::Path;

/// The version of the repository root, read again at test time.
fn repository_version() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../VERSION");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read the version file {}: {error}", path.display()))
        .trim()
        .to_string()
}

#[test]
fn the_shell_reports_the_version_of_the_repository() {
    assert_eq!(
        crate::VERSION,
        repository_version(),
        "the version of the shell must be the version of the repository"
    );
}

#[test]
fn the_version_is_a_release_version() {
    let version = repository_version();
    assert!(!version.is_empty(), "the version file must not be empty");
    assert!(
        !version.contains(char::is_whitespace),
        "the version {version:?} must not hold whitespace"
    );
    let core: Vec<&str> = version.split(['-', '.']).collect();
    assert!(
        core.len() >= 3,
        "the version {version:?} must hold three numbers"
    );
    for number in core.iter().take(3) {
        assert!(
            !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()),
            "the version {version:?} must hold three numbers"
        );
    }
}

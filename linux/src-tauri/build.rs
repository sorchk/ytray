use std::path::PathBuf;

/// The version of the application.
///
/// The version lives in the `VERSION` file of the repository root, because
/// that file is the one the release pipeline, the download page and the
/// updater compare against. The shell must not carry a second version of its
/// own, so the file is read here and injected into the crate as
/// `YTRAY_VERSION`.
fn emit_the_version() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // The manifest directory is `linux/src-tauri`, so the version file of the
    // repository root is two levels up.
    let version_file = manifest.join("../../VERSION");
    println!("cargo:rerun-if-changed={}", version_file.display());

    let raw = std::fs::read_to_string(&version_file).unwrap_or_else(|error| {
        panic!(
            "cannot read the version file {}: {error}\n\
             The version of the shell is the version of the repository, so the \
             build stops here instead of shipping a binary that reports the \
             wrong version.",
            version_file.display()
        )
    });
    let version = raw.trim();
    if !is_a_release_version(version) {
        panic!(
            "the version file {} does not hold a release version: {version:?}\n\
             The build stops here instead of shipping a binary that reports the \
             wrong version.",
            version_file.display()
        );
    }
    println!("cargo:rustc-env=YTRAY_VERSION={version}");
}

/// The shape of a release version.
///
/// The rule is the one of `script/package-macos.sh`:
/// `major.minor.patch` with an optional `-suffix` or `.suffix`.
fn is_a_release_version(version: &str) -> bool {
    let Some(suffix) = split_the_core(version) else {
        return false;
    };
    if suffix.is_empty() {
        return true;
    }
    let mut characters = suffix.chars();
    let separator = characters.next().unwrap_or_default();
    if separator != '-' && separator != '.' {
        return false;
    }
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    characters.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// Split a version into the three numbers of the core and the suffix.
///
/// `1.2.3` has no suffix, `1.2.3-rc1` has the suffix `-rc1` and
/// `1.2.3.4` has the suffix `.4`.
fn split_the_core(version: &str) -> Option<&str> {
    let mut rest = version;
    for index in 0..3 {
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            return None;
        }
        rest = &rest[digits..];
        if index < 2 {
            if !rest.starts_with('.') {
                return None;
            }
            rest = &rest[1..];
        }
    }
    Some(rest)
}

fn main() {
    emit_the_version();
    tauri_build::build()
}

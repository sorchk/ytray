//! Rotating diagnostic log for the Linux desktop build.
//!
//! The log is a directory of daily files, `<root>/ytray-YYYY-MM-DD.log`, with
//! one event per line:
//!
//! ```text
//! 2026-12-11T12:00:00Z [info] mcp.start listening on http://127.0.0.1:19222/mcp
//! ```
//!
//! The rules the rest of the application may rely on:
//!
//! * Timestamps are UTC and carry the `Z` suffix.
//! * The level is `info` or `error`, in brackets, followed by the event name
//!   and the message.
//! * One event is one line: embedded newlines are flattened to spaces, so a
//!   message can never forge a second log entry.
//! * Writing is best effort. A log that cannot be written is dropped
//!   silently — diagnostics must never take the caller down.
//! * The log directory is created with mode `0700` and the daily log files
//!   with mode `0600`: a diagnostic log names files, hosts and profiles, so
//!   it stays private to its owner.
//! * Credential material (URL user info, `authorization` headers and
//!   `password` / `token` / `secret` values) is redacted before it reaches the
//!   file, so the "no private keys, tokens or proxy passwords in the log" rule
//!   holds even when a caller is careless.
//!
//! Rotation deletes the daily files that are older than the retention window
//! (14 days by default). Files that do not look like a daily log file are
//! left alone.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::{NaiveDate, TimeDelta, Utc};
use serde::Serialize;

/// Number of days kept when no explicit retention window is given.
const DEFAULT_DAYS_TO_KEEP: usize = 14;

/// Prefix of every daily log file name.
const FILE_PREFIX: &str = "ytray-";

/// Suffix of every daily log file name.
const FILE_SUFFIX: &str = ".log";

/// Date layout used inside the daily log file names.
const FILE_DATE_FORMAT: &str = "%Y-%m-%d";

/// Timestamp layout used at the start of every log line (UTC, `Z` suffix).
const LINE_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%SZ";

/// Keywords whose assigned value is credential material. The value ends at
/// the next separator character.
const SECRET_KEYS: [&str; 5] = ["password", "passwd", "pwd", "token", "secret"];

/// Keywords whose value is credential material, in the shape of an HTTP
/// header value: a single word, optionally followed by the secret word of a
/// credential scheme (`Bearer <token>`).
const SECRET_HEADERS: [&str; 2] = ["proxy-authorization", "authorization"];

/// Placeholder written instead of credential material.
const REDACTED: &str = "***";

/// Mode of the daily log files: readable and writable by the owner only.
///
/// The macOS logger creates its log file with `0o600` as well
/// (`darwin/Sources/YTray/DiagnosticLog.swift`): a diagnostic log names
/// files, hosts and profiles, so it must not be readable by other users.
const LOG_FILE_MODE: u32 = 0o600;

/// Mode of the log directory: the owner only.
const LOG_DIR_MODE: u32 = 0o700;

/// Credential schemes whose value is a scheme word plus a secret word.
const CREDENTIAL_SCHEMES: [&str; 5] = ["bearer", "basic", "digest", "token", "apikey"];

/// One event read back from the diagnostic log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticEntry {
    /// The UTC timestamp of the event, as written in the log.
    pub timestamp: String,
    /// The level of the event: `info` or `error`.
    pub level: String,
    /// The name of the event.
    pub event: String,
    /// The message of the event.
    pub message: String,
}

/// A rotating, daily diagnostic log.
///
/// The log owns no file handle: every event is appended to the file of the
/// current UTC day, so the logs stay readable and copyable while the
/// application runs.
#[derive(Debug, Clone)]
pub struct DiagnosticLog {
    root: PathBuf,
    days_to_keep: usize,
}

impl DiagnosticLog {
    /// Create a log that keeps the last 14 days.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::new_with_retention(root, DEFAULT_DAYS_TO_KEEP)
    }

    /// Create a log with an explicit retention window.
    ///
    /// `days_to_keep` counts the days kept *in addition to* today: with the
    /// default of 14 the log holds today's file plus the 14 previous days.
    pub fn new_with_retention(root: impl Into<PathBuf>, days_to_keep: usize) -> Self {
        DiagnosticLog {
            root: root.into(),
            days_to_keep,
        }
    }

    /// Append an informational event.
    ///
    /// Failures are ignored on purpose: a log that cannot be written must not
    /// break the workflow that produced the event.
    pub fn info(&self, event: &str, message: impl AsRef<str>) {
        self.write("info", event, message.as_ref());
    }

    /// Append an error event.
    ///
    /// Failures are ignored on purpose, like [`DiagnosticLog::info`].
    pub fn error(&self, event: &str, error: impl AsRef<str>) {
        self.write("error", event, error.as_ref());
    }

    /// Read the most recent events, newest first.
    ///
    /// The log is read from the current day backwards, one daily file at a
    /// time, and the events of the current day come first. Within a file the
    /// lines are read from the bottom up, so the newest event of the whole
    /// log is the first entry of the result.
    ///
    /// * A limit of zero reads nothing and yields an empty list.
    /// * A file that cannot be read is treated as a file without content.
    /// * A line that cannot be parsed is skipped: a broken line never
    ///   becomes an event and never fails the read.
    /// * The read stops as soon as the limit is reached, so the older days
    ///   are not touched at all.
    pub fn recent_entries(&self, limit: usize) -> Vec<DiagnosticEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut entries: Vec<DiagnosticEntry> = Vec::new();
        let mut date = Utc::now().date_naive();
        let oldest = self.oldest_kept_date();
        loop {
            if let Ok(text) = fs::read_to_string(self.path_for(date)) {
                let mut of_the_day: Vec<DiagnosticEntry> =
                    text.lines().filter_map(parse_log_line).collect();
                of_the_day.reverse();
                for entry in of_the_day {
                    entries.push(entry);
                    if entries.len() >= limit {
                        return entries;
                    }
                }
            }
            if date <= oldest {
                break;
            }
            let Some(previous) = date.pred_opt() else {
                break;
            };
            date = previous;
        }
        entries
    }

    /// The path of the daily log file of `date`.
    pub fn path_for(&self, date: NaiveDate) -> PathBuf {
        let name = format!(
            "{FILE_PREFIX}{}{FILE_SUFFIX}",
            date.format(FILE_DATE_FORMAT)
        );
        self.root.join(name)
    }

    /// Delete the daily log files that fell out of the retention window.
    ///
    /// Only files named `ytray-<date>.log` are considered; every other entry
    /// of the directory is left untouched. A missing or unreadable directory
    /// is not an error: there is simply nothing to rotate.
    pub fn rotate(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let cutoff = self.oldest_kept_date();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(date) = parse_log_date(name) else {
                continue;
            };
            if date < cutoff {
                // A file that cannot be removed is retried on the next rotation.
                let _ = fs::remove_file(&path);
            }
        }
    }

    /// The oldest date that is still inside the retention window.
    fn oldest_kept_date(&self) -> NaiveDate {
        let days = i64::try_from(self.days_to_keep).unwrap_or(i64::MAX);
        let delta = TimeDelta::try_days(days).unwrap_or(TimeDelta::MAX);
        Utc::now()
            .date_naive()
            .checked_sub_signed(delta)
            // A window that reaches beyond the calendar keeps everything.
            .unwrap_or(NaiveDate::MIN)
    }

    /// Append one event to the log file of the current UTC day.
    fn write(&self, level: &str, event: &str, message: &str) {
        let now = Utc::now();
        // The event name comes from a fixed vocabulary and is never redacted,
        // but it is flattened as well so that one event is always one line.
        let event = event.replace(['\r', '\n'], " ");
        let message = sanitize(message);
        let line = format!(
            "{} [{level}] {event} {message}\n",
            now.format(LINE_TIMESTAMP_FORMAT)
        );
        let path = self.path_for(now.date_naive());
        // Diagnostics are best effort: a failure here must never reach the
        // caller that produced the event.
        let _ = append_line(&path, &line);
    }
}

/// Append `line` to `path`, creating the log directory when it is missing.
fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            create_log_dir(parent)?;
        }
    }
    let mut file = open_log_file(path)?;
    file.write_all(line.as_bytes())
}

/// Create the log directory, readable by its owner only.
fn create_log_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(LOG_DIR_MODE);
    builder.create(path)?;
    // `mode` only applies to directories that this call creates and it is
    // filtered through the process umask, so the mode of the log directory
    // itself is set explicitly.
    restrict_path_permissions(path, LOG_DIR_MODE);
    Ok(())
}

/// Open the daily log file for appending, with owner-only permissions.
fn open_log_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    options.mode(LOG_FILE_MODE);
    let file = options.open(path)?;
    // `mode` only applies to a file that this call creates and it is
    // filtered through the process umask, so the mode of the log file is set
    // explicitly as well: a file that already exists must never keep a wider
    // mode than the owner-only one.
    if let Ok(metadata) = file.metadata() {
        if metadata.permissions().mode() & 0o777 != LOG_FILE_MODE {
            let _ = file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE));
        }
    }
    Ok(file)
}

/// Restrict `path` to `mode` when it is wider.
fn restrict_path_permissions(path: &Path, mode: u32) {
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.permissions().mode() & 0o777 != mode {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        }
    }
}

/// Parse one line of a daily log file.
///
/// The line has the shape `<timestamp> [<level>] <event> <message>`. The
/// timestamp and the level are cut apart at the first `" ["`, the level ends
/// at the first `"]"`, and the rest is cut at its first space into the event
/// name and the message.
///
/// Returns `None` for a line that does not have that shape: a broken line
/// is skipped, never reported and never guessed at.
fn parse_log_line(line: &str) -> Option<DiagnosticEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    let (timestamp, rest) = line.split_once(" [")?;
    let (level, rest) = rest.split_once(']')?;
    let rest = rest.trim_start();
    let (event, message) = match rest.split_once(' ') {
        Some((event, message)) => (event, message),
        None => (rest, ""),
    };
    if timestamp.is_empty() || level.is_empty() || event.is_empty() {
        return None;
    }
    Some(DiagnosticEntry {
        timestamp: timestamp.to_string(),
        level: level.to_string(),
        event: event.to_string(),
        message: message.to_string(),
    })
}

/// The date encoded in a daily log file name.
///
/// Returns `None` for every name that is not `ytray-<date>.log`.
fn parse_log_date(file_name: &str) -> Option<NaiveDate> {
    let date = file_name
        .strip_prefix(FILE_PREFIX)?
        .strip_suffix(FILE_SUFFIX)?;
    NaiveDate::parse_from_str(date, FILE_DATE_FORMAT).ok()
}

/// Flatten `message` into a single line and redact credential material.
fn sanitize(message: &str) -> String {
    let flattened = message.replace(['\r', '\n'], " ");
    redact_assignments(&redact_url_userinfo(&flattened))
}

/// Replace the user info of every URL in `text` with `***:***`.
fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let Some(relative) = text[index..].find("://") else {
            out.push_str(&text[index..]);
            break;
        };
        let separator = index + relative;
        let authority_start = separator + "://".len();
        let authority_end = text[authority_start..]
            .find(|c: char| c.is_whitespace() || c == '/')
            .map(|offset| authority_start + offset)
            .unwrap_or(text.len());
        let authority = &text[authority_start..authority_end];
        let user_info_end = authority
            .find('@')
            .filter(|at| authority[..*at].contains(':'));
        out.push_str(&text[index..authority_start]);
        match user_info_end {
            Some(at) => {
                out.push_str(REDACTED);
                out.push(':');
                out.push_str(REDACTED);
                index = authority_start + at;
            }
            None => index = authority_start,
        }
    }
    out
}

/// Replace the value of every credential assignment in `text` with `***`.
fn redact_assignments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((index, marker, header)) = find_marker(rest) {
        let marker_end = index + marker.len();
        match value_range(rest, marker_end, header) {
            Some((value_start, value_end)) => {
                out.push_str(&rest[..value_start]);
                out.push_str(REDACTED);
                rest = &rest[value_end..];
            }
            None => {
                // Not an assignment: keep the keyword and look further right.
                out.push_str(&rest[..marker_end]);
                rest = &rest[marker_end..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Find the earliest credential keyword in `text`.
///
/// Returns the offset of the keyword, the keyword itself and whether the
/// keyword is an HTTP header, whose value is a single word instead of an
/// assignment.
fn find_marker(text: &str) -> Option<(usize, &'static str, bool)> {
    let lower = text.to_ascii_lowercase();
    let mut found: Option<(usize, &'static str, bool)> = None;
    for marker in SECRET_KEYS {
        if let Some(index) = lower.find(marker) {
            if found.is_none_or(|(current, _, _)| index < current) {
                found = Some((index, marker, false));
            }
        }
    }
    for marker in SECRET_HEADERS {
        if let Some(index) = lower.find(marker) {
            if found.is_none_or(|(current, _, _)| index < current) {
                found = Some((index, marker, true));
            }
        }
    }
    found
}

/// The range of the value of an assignment that starts at `marker_end`.
///
/// Returns `None` when the keyword is not followed by an assignment.
fn value_range(text: &str, marker_end: usize, header: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut position = marker_end;
    // An optional quote right after the keyword, as in `"token"=`.
    if position < bytes.len() && is_quote(bytes[position]) {
        position += 1;
    }
    // Whitespace around the separator.
    while position < bytes.len() && bytes[position].is_ascii_whitespace() {
        position += 1;
    }
    if position >= bytes.len() || (bytes[position] != b':' && bytes[position] != b'=') {
        return None;
    }
    position += 1;
    while position < bytes.len() && bytes[position].is_ascii_whitespace() {
        position += 1;
    }
    // An optional quote around the value.
    if position < bytes.len() && is_quote(bytes[position]) {
        position += 1;
    }
    let value_start = position;
    if header {
        return header_value_range(text, value_start);
    }
    while position < bytes.len() && !is_value_terminator(bytes[position]) {
        position += 1;
    }
    if position == value_start {
        // Nothing to redact.
        return None;
    }
    Some((value_start, position))
}

/// The range of a header value that starts at `value_start`.
///
/// The value ends at the first whitespace, quote, comma, right brace or
/// bracket, semicolon or the end of the text — never at the end of the
/// message.
///
/// macOS redacts the whole rest of the line for an `authorization` header
/// (`[^\r\n]+`). The Linux log is a general event log: `mcp.request` and the
/// other events carry payloads and follow-up text, so swallowing the tail
/// would destroy the event. The value is therefore bounded here and the rest
/// of the message is kept verbatim.
///
/// A credential is often a scheme word plus a secret word (`Bearer abc`).
/// The word that follows the scheme belongs to the credential and is
/// redacted together with it.
fn header_value_range(text: &str, value_start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut end = value_start;
    while end < bytes.len() && !is_value_terminator(bytes[end]) {
        end += 1;
    }
    if end == value_start {
        // Nothing to redact.
        return None;
    }
    if is_credential_scheme(&text[value_start..end]) {
        let mut next = end;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        let word_start = next;
        while next < bytes.len() && !is_value_terminator(bytes[next]) {
            next += 1;
        }
        if next > word_start {
            end = next;
        }
    }
    Some((value_start, end))
}

/// Whether `word` is a credential scheme that is followed by a secret word.
fn is_credential_scheme(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    CREDENTIAL_SCHEMES.contains(&lower.as_str())
}

/// Whether `byte` quotes a credential value.
fn is_quote(byte: u8) -> bool {
    byte == b'"' || byte == b'\''
}

/// Whether `byte` ends a credential value.
fn is_value_terminator(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b',' | b';' | b']' | b'}' | b'"' | b'\'')
}

#[cfg(test)]
mod tests {
    use super::DiagnosticLog;
    use chrono::{Duration, NaiveDate, Utc};

    #[test]
    fn writes_events_to_daily_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info("mcp.start", "listening on http://127.0.0.1:19222/mcp");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert!(text.contains("[info] mcp.start listening on http://127.0.0.1:19222/mcp"));
        assert!(text.starts_with(&format!("{}T", date.format("%Y-%m-%d"))));
    }

    #[test]
    fn rotation_removes_old_files() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        let old = log.path_for(Utc::now().date_naive() - Duration::days(30));
        std::fs::write(&old, "x").unwrap();
        log.rotate();
        assert!(!old.exists());
    }

    #[test]
    fn rotation_honours_the_retention_window() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new_with_retention(dir.path(), 30);
        let today = Utc::now().date_naive();
        let too_old = log.path_for(today - Duration::days(40));
        let in_window = log.path_for(today - Duration::days(20));
        let on_the_boundary = log.path_for(today - Duration::days(30));
        for file in [&too_old, &in_window, &on_the_boundary] {
            std::fs::write(file, "x").unwrap();
        }
        log.rotate();
        assert!(!too_old.exists(), "older than the window must be removed");
        assert!(in_window.exists(), "inside the window must survive");
        assert!(
            on_the_boundary.exists(),
            "the oldest day of the window must survive"
        );
    }

    #[test]
    fn error_events_use_the_error_level_and_a_utc_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.error("mcp.start", "listener failed to bind");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert!(text.contains("[error] mcp.start listener failed to bind"));
        let stamp = text.split_whitespace().next().unwrap();
        assert_eq!(stamp.len(), 20, "unexpected timestamp: {stamp}");
        assert!(stamp.ends_with('Z'), "the timestamp must be UTC: {stamp}");
        assert!(
            stamp.starts_with(&date.format("%Y-%m-%d").to_string()),
            "the timestamp must be today's UTC date: {stamp}"
        );
        let parsed = chrono::DateTime::parse_from_rfc3339(stamp).expect("rfc3339 timestamp");
        assert_eq!(parsed.offset().local_minus_utc(), 0);
    }

    #[test]
    fn path_for_uses_the_frozen_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        let date = NaiveDate::from_ymd_opt(2026, 12, 11).expect("valid date");
        assert_eq!(
            log.path_for(date).file_name(),
            Some(std::ffi::OsStr::new("ytray-2026-12-11.log"))
        );
        assert_eq!(
            log.path_for(date),
            dir.path().join("ytray-2026-12-11.log"),
            "the daily log lives directly in the log root"
        );
    }

    #[test]
    fn events_are_appended_and_never_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info("mcp.start", "listening on http://127.0.0.1:19222/mcp");
        log.info("mcp.request", "tool call answered");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "both events must be in the file: {text}");
        assert!(lines[0].contains("[info] mcp.start listening on"), "{text}");
        assert!(
            lines[1].contains("[info] mcp.request tool call answered"),
            "{text}"
        );
    }

    #[test]
    fn the_log_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info("mcp.start", "listening on http://127.0.0.1:19222/mcp");
        let mode = std::fs::metadata(log.path_for(Utc::now().date_naive()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the log file must not be readable by others");
    }

    #[test]
    fn an_existing_log_file_is_not_widened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        let path = log.path_for(Utc::now().date_naive());
        std::fs::write(&path, "old line\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        log.info("mcp.start", "listening on http://127.0.0.1:19222/mcp");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the log file must not stay readable by others");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("old line\n"),
            "the file must not be truncated"
        );
    }

    #[test]
    fn the_log_directory_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("logs");
        let log = DiagnosticLog::new(&root);
        log.info("mcp.start", "listening on http://127.0.0.1:19222/mcp");
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "the log directory must not be readable by others"
        );
    }

    #[test]
    fn rotation_only_touches_daily_log_files() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        let foreign = dir.path().join("notes.txt");
        let unparsable = dir.path().join("ytray-not-a-date.log");
        let wrong_shape = dir.path().join("ytray.log");
        let old_log = log.path_for(Utc::now().date_naive() - Duration::days(90));
        for file in [&foreign, &unparsable, &wrong_shape, &old_log] {
            std::fs::write(file, "x").unwrap();
        }
        log.rotate();
        assert!(!old_log.exists(), "the expired daily log must be removed");
        assert!(foreign.exists(), "a foreign file must survive");
        assert!(unparsable.exists(), "a file without a date must survive");
        assert!(wrong_shape.exists(), "a file without a date must survive");
    }

    #[test]
    fn logging_creates_the_log_directory_on_demand() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("nested").join("logs");
        let log = DiagnosticLog::new(&root);
        log.info("app.startup", "diagnostics ready");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert!(text.contains("[info] app.startup diagnostics ready"));
    }

    #[test]
    fn logging_to_an_unusable_location_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "x").unwrap();
        let log = DiagnosticLog::new(&blocker);
        // Neither call may panic or report an error.
        log.info("app.startup", "diagnostics ready");
        log.error("app.startup", "boom");
        assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
    }

    #[test]
    fn credential_material_is_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info(
            "proxy.check",
            "using http://alice:s3cret@127.0.0.1:8080 with token=abc123",
        );
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert!(!text.contains("s3cret"), "the password leaked: {text}");
        assert!(!text.contains("abc123"), "the token leaked: {text}");
        assert!(
            text.contains("***"),
            "the redaction marker is missing: {text}"
        );
    }

    #[test]
    fn messages_stay_on_a_single_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info("app.startup", "first line\nforged line");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert_eq!(
            text.lines().count(),
            1,
            "an event must stay one line: {text}"
        );
        assert!(text.contains("first line forged line"));
    }

    #[test]
    fn an_event_name_cannot_forge_a_second_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = DiagnosticLog::new(dir.path());
        log.info("app.startup\nforged", "hello");
        let date = Utc::now().date_naive();
        let text = std::fs::read_to_string(log.path_for(date)).unwrap();
        assert_eq!(
            text.lines().count(),
            1,
            "an event must stay one line: {text}"
        );
        assert!(text.contains("[info] app.startup forged hello"));
    }

    #[test]
    fn the_log_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DiagnosticLog>();
    }

    #[test]
    fn redacts_header_and_json_credentials() {
        assert_eq!(
            super::sanitize("authorization: Bearer topsecret"),
            "authorization: ***"
        );
        assert_eq!(
            super::sanitize("{\"token\": \"topsecret\"}"),
            "{\"token\": \"***\"}"
        );
        assert_eq!(
            super::sanitize("password=hunter2, host=127.0.0.1"),
            "password=***, host=127.0.0.1"
        );
    }

    #[test]
    fn a_header_value_does_not_swallow_the_rest_of_the_message() {
        assert_eq!(
            super::sanitize(
                "mcp.request upstream returned 401 (authorization: Bearer abc, retrying in 5s)"
            ),
            "mcp.request upstream returned 401 (authorization: ***, retrying in 5s)"
        );
        assert_eq!(
            super::sanitize("authorization: Bearer abc"),
            "authorization: ***"
        );
        assert_eq!(
            super::sanitize("proxy-authorization: Basic dXNlcg== sent"),
            "proxy-authorization: *** sent"
        );
    }

    #[test]
    fn a_header_value_does_not_swallow_a_json_payload() {
        assert_eq!(
            super::sanitize("{\"authorization\": \"Bearer xyz\", \"method\": \"GET\"}"),
            "{\"authorization\": \"***\", \"method\": \"GET\"}"
        );
        assert_eq!(
            super::sanitize("{\"url\": \"http://host/mcp\", \"authorization\": \"Bearer xyz\"}"),
            "{\"url\": \"http://host/mcp\", \"authorization\": \"***\"}"
        );
    }

    #[test]
    fn keeps_benign_messages_untouched() {
        assert_eq!(
            super::sanitize("listening on http://127.0.0.1:19222/mcp"),
            "listening on http://127.0.0.1:19222/mcp"
        );
        assert_eq!(
            super::sanitize("reading the token file"),
            "reading the token file"
        );
        assert_eq!(
            super::sanitize("tokenizer=1 is not a credential"),
            "tokenizer=1 is not a credential"
        );
    }
}

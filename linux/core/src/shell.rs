//! The application shell logic that the Tauri layer drives.
//!
//! The Tauri front end only converts arguments, schedules threads and paints
//! widgets. Every decision that can be tested lives here, in the core crate,
//! so that `cargo test -p ytray-core` covers it on a machine that cannot
//! build the desktop shell at all.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

use crate::autostart::AutostartState;
use crate::diagnostics::{DiagnosticEntry, DiagnosticLog};
use crate::instances::{BrowserInstance, InstanceStatus, InstanceStore};
use crate::manager::{InstanceManager, OpenOutcome, OpenRequest};
use crate::paths::AppPaths;
use crate::runtime::discovery::BrowserRuntime;
use crate::settings::{LaunchSettings, SettingsStore};

/// How long a browser gets to shut down before it is killed.
///
/// The value is the ten seconds the macOS build waits when an instance is
/// stopped.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything the shell needs to answer a command.
pub struct AppState {
    /// The paths of the application.
    pub paths: AppPaths,
    /// The persisted settings.
    pub settings: SettingsStore,
    /// The persisted browser instances.
    pub instances: Arc<InstanceStore>,
    /// The diagnostic log.
    pub diagnostics: Arc<DiagnosticLog>,
    /// The manager that starts, stops and focuses the browser instances.
    pub manager: Arc<InstanceManager>,
}

impl AppState {
    /// Build the state for an explicit layout.
    pub fn new(paths: AppPaths) -> anyhow::Result<Self> {
        let store = Arc::new(InstanceStore::load(&paths.instances_file)?);
        let settings = SettingsStore::new(paths.settings_file.clone());
        let diagnostics = Arc::new(DiagnosticLog::new(paths.logs_dir.clone()));
        let manager = InstanceManager::new(
            paths.clone(),
            store.clone(),
            settings.clone(),
            diagnostics.clone(),
        );
        Ok(Self {
            paths,
            settings,
            instances: store,
            diagnostics,
            manager,
        })
    }

    /// Build the state from the process environment.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::new(AppPaths::from_env())
    }
}

/// The browsers this host can start, in discovery order.
pub async fn list_runtimes(state: &AppState) -> Vec<BrowserRuntime> {
    state.manager.runtimes().await
}

/// The running instances, or the whole history when `include_history`.
pub fn list_instances(state: &AppState, include_history: bool) -> Vec<BrowserInstance> {
    state.manager.list(include_history)
}

/// Start a new instance, or restore a history one.
///
/// The error of the manager is kept and given the context `open instance`, so
/// that the front end can tell a refused request from a failed launch
/// without losing the reason the manager gave.
pub async fn open_instance(state: &AppState, request: OpenRequest) -> anyhow::Result<OpenOutcome> {
    state
        .manager
        .open(request)
        .await
        .with_context(|| "open instance")
}

/// Stop an instance.
///
/// The browser gets ten seconds to shut down before it is killed; the value
/// is the macOS default wait of the stop command.
pub async fn stop_instance(state: &AppState, id: &str) -> anyhow::Result<()> {
    state.manager.stop(id, STOP_TIMEOUT).await
}

/// Bring the window of a running instance to the front.
pub async fn focus_instance(state: &AppState, id: &str) -> anyhow::Result<()> {
    state.manager.focus(id).await
}

/// The settings the application starts with.
pub fn get_settings(state: &AppState) -> anyhow::Result<LaunchSettings> {
    Ok(state.settings.read()?)
}

/// Store the settings.
pub fn save_settings(state: &AppState, settings: &LaunchSettings) -> anyhow::Result<()> {
    state.settings.save(settings)?;
    Ok(())
}

/// Whether the application starts with the desktop session.
pub fn autostart_state(state: &AppState) -> AutostartState {
    crate::autostart::autostart_state(&state.paths)
}

/// Start the application with the desktop session, or stop doing so.
///
/// The executable that is written into the desktop entry is the one of the
/// running process; see [`current_executable`]. The state that is returned is
/// the one that was read back from the disk, never a hard coded answer.
pub fn set_autostart(state: &AppState, enabled: bool) -> anyhow::Result<AutostartState> {
    set_autostart_with_executable(state, enabled, &current_executable())
}

/// Start the application with the desktop session, or stop doing so.
///
/// The executable is an argument, so that the tests do not have to depend on
/// the path of the test binary.
pub fn set_autostart_with_executable(
    state: &AppState,
    enabled: bool,
    executable: &Path,
) -> anyhow::Result<AutostartState> {
    crate::autostart::set_autostart(&state.paths, enabled, executable)?;
    Ok(crate::autostart::autostart_state(&state.paths))
}

/// The most recent diagnostic events, newest first.
pub fn recent_diagnostics(state: &AppState, limit: usize) -> Vec<DiagnosticEntry> {
    state.diagnostics.recent_entries(limit)
}

/// The absolute path of the running executable.
///
/// `/proc/self/exe` is the Linux answer to macOS's `Bundle.main.executableURL`.
/// The path is handed to the autostart writer through
/// [`set_autostart_with_executable`], so that the tests can replace it with
/// a path of their own instead of depending on the path of the test binary.
///
/// When neither `/proc/self/exe` nor `/proc/self/cmdline` can be read the
/// fallback `/usr/bin/ytray` is returned: the autostart writer then refuses
/// the path and the failure is reported, which is better than a panic.
pub fn current_executable() -> PathBuf {
    if let Ok(path) = std::fs::read_link("/proc/self/exe") {
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Ok(raw) = std::fs::read("/proc/self/cmdline") {
        if let Some(first) = raw.split(|byte| *byte == 0).find(|part| !part.is_empty()) {
            if let Ok(text) = String::from_utf8(first.to_vec()) {
                if !text.is_empty() {
                    return PathBuf::from(text);
                }
            }
        }
    }
    PathBuf::from("/usr/bin/ytray")
}

/// What a tray menu entry does when it is picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// Start a browser without the configured proxy.
    LaunchWithoutProxy,
    /// Start a browser through the configured proxy preset.
    LaunchWithProxy,
    /// Show the instance manager window.
    ShowManager,
    /// Open the diagnostic log directory.
    OpenDiagnostics,
    /// Check for an update, or install the one that is available.
    CheckUpdate,
    /// Quit the application.
    Quit,
    /// A separator between groups of entries.
    Separator,
}

/// One entry of the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuEntry {
    /// The text of the entry.
    pub label: String,
    /// What the entry does.
    pub action: TrayAction,
    /// Whether the entry can be picked.
    pub enabled: bool,
}

/// Build the tray menu.
///
/// The wording follows the macOS status item menu
/// (`darwin/Sources/YTray/AppController.swift`, `showContextMenu`).
pub fn build_tray_menu(launching: bool, update_available: Option<&str>) -> Vec<TrayMenuEntry> {
    let launch_label = if launching {
        "正在启动浏览器…".to_string()
    } else {
        "无代理启动".to_string()
    };
    let update_label = match update_available {
        Some(version) => format!("安装 YTray v{version}…"),
        None => "检查 YTray 更新…".to_string(),
    };
    vec![
        TrayMenuEntry {
            label: launch_label,
            action: TrayAction::LaunchWithoutProxy,
            enabled: !launching,
        },
        TrayMenuEntry {
            label: "使用 HTTP 代理启动".to_string(),
            action: TrayAction::LaunchWithProxy,
            enabled: !launching,
        },
        TrayMenuEntry {
            label: "全部管理".to_string(),
            action: TrayAction::ShowManager,
            enabled: true,
        },
        TrayMenuEntry {
            label: "打开诊断日志".to_string(),
            action: TrayAction::OpenDiagnostics,
            enabled: true,
        },
        TrayMenuEntry {
            label: update_label,
            action: TrayAction::CheckUpdate,
            enabled: true,
        },
        TrayMenuEntry {
            label: "-".to_string(),
            action: TrayAction::Separator,
            enabled: false,
        },
        TrayMenuEntry {
            label: "退出 YTray".to_string(),
            action: TrayAction::Quit,
            enabled: true,
        },
    ]
}

/// The number the tray button shows next to the icon.
pub fn running_instance_count(instances: &[BrowserInstance]) -> usize {
    instances
        .iter()
        .filter(|instance| instance.status == InstanceStatus::Running)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    use chrono::Utc;
    use tempfile::tempdir;

    /// The layout of a throw away installation.
    fn test_paths(root: &Path) -> AppPaths {
        AppPaths::resolve(
            Some(&root.join("config")),
            Some(&root.join("data")),
            &root.join("home"),
        )
    }

    /// A state that lives in a throw away directory.
    fn test_state() -> (tempfile::TempDir, AppState) {
        let temp = tempdir().expect("a temporary directory");
        let paths = test_paths(temp.path());
        let state = AppState::new(paths).expect("the state of a fresh installation");
        (temp, state)
    }

    #[test]
    fn an_app_state_can_be_built_on_an_empty_directory() {
        let (_temp, state) = test_state();
        assert!(!state.paths.instances_file.exists());
        assert!(state.instances.list().is_empty());
        assert_eq!(
            get_settings(&state).expect("the default settings"),
            LaunchSettings::default()
        );
    }

    #[test]
    fn the_app_state_uses_the_paths_it_was_given() {
        let temp = tempdir().expect("a temporary directory");
        let paths = test_paths(temp.path());
        let state = AppState::new(paths.clone()).expect("the state");
        assert_eq!(state.paths, paths);
        assert_eq!(state.instances.path(), paths.instances_file.as_path());
    }

    #[test]
    fn the_list_of_instances_can_include_the_history() {
        let (_temp, state) = test_state();
        let mut running = BrowserInstance::sample("11111111-1111-4111-8111-111111111111");
        running.identity_badge = "A".to_string();
        let mut stopped = BrowserInstance::sample("22222222-2222-4222-8222-222222222222");
        stopped.identity_badge = "B".to_string();
        stopped.status = InstanceStatus::Stopped;
        state
            .instances
            .upsert(running)
            .expect("the running instance");
        state
            .instances
            .upsert(stopped)
            .expect("the stopped instance");

        let running_only = list_instances(&state, false);
        assert_eq!(running_only.len(), 1);
        assert_eq!(running_only[0].identity_badge, "A");
        let with_history = list_instances(&state, true);
        assert_eq!(with_history.len(), 2);
    }

    #[tokio::test]
    async fn the_runtimes_are_listed() {
        let (_temp, state) = test_state();
        let runtimes = list_runtimes(&state).await;
        // The host may have no browser installed at all, so the list may well
        // be empty; what it must not be is a runtime without an identity.
        assert!(runtimes.iter().all(|runtime| !runtime.id.is_empty()));
    }

    #[test]
    fn the_settings_round_trip_through_the_state() {
        let (_temp, state) = test_state();
        let mut settings = get_settings(&state).expect("the default settings");
        settings.debug_port = 9333;
        settings.home_url = "https://example.com".to_string();
        save_settings(&state, &settings).expect("the saved settings");
        assert_eq!(get_settings(&state).expect("the stored settings"), settings);
    }

    #[test]
    fn the_autostart_state_follows_the_desktop_file() {
        let (_temp, state) = test_state();
        assert_eq!(autostart_state(&state), AutostartState::Disabled);
    }

    #[test]
    fn the_autostart_can_be_enabled_with_an_explicit_executable() {
        let (_temp, state) = test_state();
        let executable = Path::new("/opt/ytray/ytray");
        let state_after =
            set_autostart_with_executable(&state, true, executable).expect("the enabled autostart");
        assert_eq!(state_after, AutostartState::Enabled);
        assert_eq!(autostart_state(&state), AutostartState::Enabled);
        assert!(state.paths.autostart_file.exists());
        let contents = fs::read_to_string(&state.paths.autostart_file).expect("the desktop entry");
        assert!(
            contents.contains("Exec=\"/opt/ytray/ytray\""),
            "the desktop entry names the executable: {contents}"
        );

        let state_after = set_autostart_with_executable(&state, false, executable)
            .expect("the disabled autostart");
        assert_eq!(state_after, AutostartState::Disabled);
        assert_eq!(autostart_state(&state), AutostartState::Disabled);
        assert!(!state.paths.autostart_file.exists());
    }

    #[test]
    fn the_tray_menu_lists_the_expected_entries() {
        let menu = build_tray_menu(false, None);
        assert_eq!(menu.len(), 7);
        let labels: Vec<&str> = menu.iter().map(|entry| entry.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "无代理启动",
                "使用 HTTP 代理启动",
                "全部管理",
                "打开诊断日志",
                "检查 YTray 更新…",
                "-",
                "退出 YTray",
            ]
        );
        let actions: Vec<TrayAction> = menu.iter().map(|entry| entry.action.clone()).collect();
        assert_eq!(
            actions,
            vec![
                TrayAction::LaunchWithoutProxy,
                TrayAction::LaunchWithProxy,
                TrayAction::ShowManager,
                TrayAction::OpenDiagnostics,
                TrayAction::CheckUpdate,
                TrayAction::Separator,
                TrayAction::Quit,
            ]
        );
        assert!(menu[0].enabled);
        assert!(menu[1].enabled);
        assert!(menu[2].enabled);
        assert!(menu[3].enabled);
        assert!(menu[4].enabled);
        assert!(!menu[5].enabled);
        assert!(menu[6].enabled);
    }

    #[test]
    fn the_tray_menu_disables_the_launch_entries_while_launching() {
        let menu = build_tray_menu(true, None);
        assert_eq!(menu.len(), 7);
        assert_eq!(menu[0].label, "正在启动浏览器…");
        assert_eq!(menu[0].action, TrayAction::LaunchWithoutProxy);
        assert!(!menu[0].enabled);
        assert!(!menu[1].enabled);
        assert!(menu[2].enabled);
    }

    #[test]
    fn the_tray_menu_offers_the_available_update() {
        let menu = build_tray_menu(false, Some("1.2.3"));
        assert_eq!(menu.len(), 7);
        assert_eq!(menu[4].label, "安装 YTray v1.2.3…");
        assert_eq!(menu[4].action, TrayAction::CheckUpdate);
    }

    #[test]
    fn the_running_instance_count_ignores_the_stopped_instances() {
        let mut running = BrowserInstance::sample("11111111-1111-4111-8111-111111111111");
        running.identity_badge = "A".to_string();
        let mut stopped = BrowserInstance::sample("22222222-2222-4222-8222-222222222222");
        stopped.identity_badge = "B".to_string();
        stopped.status = InstanceStatus::Stopped;
        assert_eq!(running_instance_count(&[running, stopped]), 1);
        assert_eq!(running_instance_count(&[]), 0);
    }

    #[test]
    fn the_recent_diagnostics_are_returned_newest_first() {
        let (_temp, state) = test_state();
        state
            .diagnostics
            .info("mcp.start", "the MCP listener is up");
        state.diagnostics.error("mcp.fail", "the MCP listener died");
        let entries = recent_diagnostics(&state, 10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].level, "error");
        assert_eq!(entries[0].event, "mcp.fail");
        assert_eq!(entries[0].message, "the MCP listener died");
        assert_eq!(entries[1].level, "info");
        assert_eq!(entries[1].event, "mcp.start");
        assert_eq!(entries[1].message, "the MCP listener is up");
        assert!(entries[0].timestamp.ends_with('Z'));
        assert!(recent_diagnostics(&state, 0).is_empty());
    }

    #[test]
    fn the_malformed_diagnostic_lines_are_skipped() {
        let (_temp, state) = test_state();
        state
            .diagnostics
            .info("mcp.start", "the MCP listener is up");
        let path = state.diagnostics.path_for(Utc::now().date_naive());
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("the log file");
        use std::io::Write;
        file.write_all(b"not a log line\n")
            .expect("the broken line");
        drop(file);

        let entries = recent_diagnostics(&state, 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event, "mcp.start");
        assert_eq!(entries[0].message, "the MCP listener is up");
    }

    #[test]
    fn the_current_executable_is_an_absolute_path() {
        let executable = current_executable();
        assert!(
            executable.is_absolute(),
            "the executable path is absolute: {executable:?}"
        );
        assert!(
            executable.starts_with("/"),
            "the executable path starts at the root: {executable:?}"
        );
    }

    #[tokio::test]
    async fn an_unknown_instance_can_be_stopped() {
        let (_temp, state) = test_state();
        stop_instance(&state, "11111111-1111-4111-8111-111111111111")
            .await
            .expect("stopping an unknown instance succeeds");
    }

    #[tokio::test]
    async fn focusing_an_unknown_instance_fails() {
        let (_temp, state) = test_state();
        let error = focus_instance(&state, "not-a-uuid")
            .await
            .expect_err("focusing an unknown instance fails");
        assert!(
            error.to_string().contains("not a valid id"),
            "the error names the bad id: {error}"
        );
    }

    #[tokio::test]
    async fn a_conflicting_open_request_is_refused() {
        let (_temp, state) = test_state();
        let request = OpenRequest {
            instance_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            url: Some("https://example.com".to_string()),
            ..OpenRequest::default()
        };
        let error = open_instance(&state, request)
            .await
            .expect_err("the conflicting request is refused");
        let chain: Vec<String> = error.chain().map(|cause| cause.to_string()).collect();
        assert!(
            chain.iter().any(|cause| cause.contains("instance_id")),
            "the error names the conflicting option: {chain:?}"
        );
    }

    #[test]
    fn the_state_reads_the_settings_file_of_the_paths() {
        let temp = tempdir().expect("a temporary directory");
        let paths = test_paths(temp.path());
        let state = AppState::new(paths.clone()).expect("the state");
        assert_eq!(state.settings.path(), paths.settings_file.as_path());
        assert_eq!(
            state
                .diagnostics
                .path_for(chrono::Utc::now().date_naive())
                .parent(),
            Some(paths.logs_dir.as_path())
        );
    }

    #[test]
    fn a_fresh_installation_has_no_instances() {
        let (_temp, state) = test_state();
        assert!(list_instances(&state, false).is_empty());
        assert!(list_instances(&state, true).is_empty());
        assert_eq!(running_instance_count(&list_instances(&state, true)), 0);
    }

    #[test]
    fn the_autostart_refuses_a_relative_executable() {
        let (_temp, state) = test_state();
        let error = set_autostart_with_executable(&state, true, Path::new("relative/ytray"))
            .expect_err("a relative executable is refused");
        assert!(
            error.to_string().contains("absolute"),
            "the error names the reason: {error}"
        );
        assert!(!state.paths.autostart_file.exists());
    }

    #[test]
    fn the_recent_diagnostics_stop_at_the_limit() {
        let (_temp, state) = test_state();
        state.diagnostics.info("mcp.first", "the first event");
        state.diagnostics.info("mcp.second", "the second event");
        state.diagnostics.info("mcp.third", "the third event");
        let entries = recent_diagnostics(&state, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, "mcp.third");
        assert_eq!(entries[1].event, "mcp.second");
    }

    #[test]
    fn the_tray_menu_keeps_the_update_entry_while_launching() {
        let menu = build_tray_menu(true, Some("2.0.1"));
        assert_eq!(menu.len(), 7);
        assert_eq!(menu[0].label, "正在启动浏览器…");
        assert_eq!(menu[4].label, "安装 YTray v2.0.1…");
        assert!(!menu[0].enabled);
        assert!(!menu[1].enabled);
        assert!(menu[4].enabled);
    }

    #[test]
    fn the_diagnostics_are_written_into_the_log_directory() {
        let (_temp, state) = test_state();
        state
            .diagnostics
            .info("mcp.start", "the MCP listener is up");
        let path = state.diagnostics.path_for(Utc::now().date_naive());
        assert!(path.exists(), "the log file exists: {path:?}");
        assert_eq!(path.parent(), Some(state.paths.logs_dir.as_path()));
    }

    #[test]
    fn the_tray_count_follows_the_running_instances() {
        let (_temp, state) = test_state();
        let mut running = BrowserInstance::sample("11111111-1111-4111-8111-111111111111");
        running.identity_badge = "A".to_string();
        state
            .instances
            .upsert(running)
            .expect("the running instance");
        assert_eq!(running_instance_count(&list_instances(&state, false)), 1);
    }
}

//! The setting of the MCP auto start.
//!
//! The setting is the one the front end shows as the switch of the MCP auto
//! start: while it is on, the two MCP endpoints of the application run, and
//! while it is off, they stay closed. The macOS build behaves that way
//! (`darwin/Sources/YTray/AppController.swift`), and the Linux build has to
//! behave that way too.
//!
//! The tests below drive the rule of the shell in three ways: the decision
//! is a pure function, the ports of the endpoints are injected (a test asks
//! the operating system for a free pair of them), and the setting of the
//! front end reaches the endpoints over the real IPC.

use std::sync::Arc;

use serde_json::{json, Value};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{
    get_ipc_response, mock_builder, mock_context, noop_assets, MockRuntime, INVOKE_KEY,
};
use tauri::webview::InvokeRequest;
use tauri::{App, Manager, WebviewWindow};
use tempfile::TempDir;
use ytray_core::mcp_supervisor::{McpStatus, McpSupervisor};
use ytray_core::paths::AppPaths;
use ytray_core::settings::LaunchSettings;
use ytray_core::shell::{self, AppState};

use crate::{
    apply_auto_start, auto_start_decision, configure_with_ports, start_the_endpoints_of_the_start,
    AutoStartAction, EndpointPorts,
};

// -------------------------------------------------------------------------
// Harness
// -------------------------------------------------------------------------

/// The shell of a test: a home of its own, a state of its own and a
/// supervisor of its own.
///
/// The home is a directory of its own, so that a test never touches the
/// configuration of the user and never reads the environment of the process.
struct Harness {
    /// The home of the shell; it lives as long as the test does.
    _home: TempDir,
    /// The state of the core.
    state: Arc<AppState>,
    /// The supervisor of the endpoints.
    supervisor: Arc<McpSupervisor>,
}

impl Harness {
    /// Build a harness whose settings say what the flag says.
    fn with_auto_start(auto_start: bool) -> Self {
        let home = tempfile::tempdir().expect("a home for the shell");
        let paths = AppPaths::resolve(
            Some(&home.path().join("config")),
            Some(&home.path().join("data")),
            home.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let settings = LaunchSettings {
            mcp_auto_start: auto_start,
            ..LaunchSettings::default()
        };
        std::fs::write(
            &paths.settings_file,
            serde_json::to_vec_pretty(&settings).expect("the json of the settings"),
        )
        .expect("the settings file");
        let state = Arc::new(AppState::new(paths).expect("the state of the shell"));
        let supervisor = Arc::new(McpSupervisor::new());
        Self {
            _home: home,
            state,
            supervisor,
        }
    }

    /// The messages of the log that carry the name of the event.
    fn messages(&self, event: &str) -> Vec<String> {
        shell::recent_diagnostics(&self.state, 50)
            .into_iter()
            .filter(|entry| entry.event == event)
            .map(|entry| entry.message)
            .collect()
    }
}

/// The front end of a test: the shell of the real application, built over
/// the mock runtime of Tauri.
///
/// The shell is built by the same helper the application uses, so that the
/// command of the front end reaches the endpoints of the real shell and not
/// the endpoints of a shell of the test.
struct FrontEnd {
    /// The home of the shell; it lives as long as the test does.
    _home: TempDir,
    /// The application; it lives as long as the test does.
    _app: App<MockRuntime>,
    /// The window the front end talks to.
    window: WebviewWindow<MockRuntime>,
    /// The state of the core.
    state: Arc<AppState>,
    /// The supervisor of the endpoints.
    supervisor: Arc<McpSupervisor>,
}

impl FrontEnd {
    /// Build the front end over a home of its own.
    ///
    /// The endpoints of the test listen on the free ports of the operating
    /// system, so that a test never takes the ports of the running
    /// application.
    fn build() -> Self {
        let home = tempfile::tempdir().expect("a home for the shell");
        let paths = AppPaths::resolve(
            Some(&home.path().join("config")),
            Some(&home.path().join("data")),
            home.path(),
        );
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let state = Arc::new(AppState::new(paths).expect("the state of the shell"));
        let mut context = mock_context(noop_assets());
        context.config_mut().product_name = Some("YTray".to_string());
        let app = configure_with_ports(mock_builder(), Arc::clone(&state), EndpointPorts::FREE)
            .build(context)
            .expect("the shell");
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("the window of the front end");
        let supervisor = app.state::<Arc<McpSupervisor>>().inner().clone();
        Self {
            _home: home,
            _app: app,
            window,
            state,
            supervisor,
        }
    }

    /// Call a command of the front end and read the answer.
    fn call(&self, command: &str, body: Value) -> Result<Value, Value> {
        let response = get_ipc_response(
            &self.window,
            InvokeRequest {
                cmd: command.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                // The address of the window of the application: it is a
                // local one, so the shell answers the window and not the
                // network.
                url: "tauri://localhost".parse().unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        );
        response.map(|body| {
            body.deserialize::<Value>()
                .expect("the answer of the command")
        })
    }

    /// Store the settings with the given value of the auto start.
    ///
    /// The settings are the ones the core hands out, with the flag changed;
    /// they are stored the way the front end stores them, under the key
    /// `settings`.
    fn save_auto_start(&self, enabled: bool) {
        let mut settings = shell::get_settings(&self.state).expect("the settings");
        settings.mcp_auto_start = enabled;
        let body = json!({
            "settings": serde_json::to_value(&settings).expect("the json of the settings")
        });
        self.call("save_settings", body)
            .expect("the settings are stored");
    }
}

// -------------------------------------------------------------------------
// The tests
// -------------------------------------------------------------------------

/// The rule of the shell, for every combination of the setting and the state
/// of the endpoints.
///
/// The rule is a pure function: it decides without an endpoint and without
/// an application, so that the whole rule can be read in one place.
#[test]
fn the_decision_of_the_rule_is_the_same_everywhere() {
    let stopped = McpStatus::default();
    let running = McpStatus {
        instance_port: Some(19_222),
        page_port: Some(51_373),
    };
    assert_eq!(
        auto_start_decision(true, &stopped),
        AutoStartAction::Start,
        "the setting asks for the endpoints and they do not run"
    );
    assert_eq!(
        auto_start_decision(true, &running),
        AutoStartAction::Keep,
        "the endpoints already run"
    );
    assert_eq!(
        auto_start_decision(false, &stopped),
        AutoStartAction::Keep,
        "the endpoints do not run and should not"
    );
    assert_eq!(
        auto_start_decision(false, &running),
        AutoStartAction::Stop,
        "the setting asks for closed endpoints and they run"
    );
}

/// A1: the endpoints stay closed while the setting is off.
///
/// The setting of the settings says that the endpoints should not start, so
/// the supervisor is asked for the state of the endpoints afterwards and the
/// ports are the ones of a supervisor that never started anything.
#[tokio::test]
async fn the_endpoints_stay_closed_while_the_auto_start_is_off() {
    let harness = Harness::with_auto_start(false);

    assert_eq!(
        auto_start_decision(false, &McpStatus::default()),
        AutoStartAction::Keep,
        "nothing runs and nothing has to run"
    );

    let action = apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        false,
        EndpointPorts::FREE,
    )
    .await;
    assert_eq!(action, AutoStartAction::Keep, "the endpoints stay closed");

    let status = harness.supervisor.status();
    assert_eq!(
        status.instance_port, None,
        "the instance endpoint does not listen"
    );
    assert_eq!(status.page_port, None, "the page endpoint does not listen");

    let messages = harness.messages("mcp.auto_start");
    assert!(
        messages
            .iter()
            .any(|message| message.contains("stay closed")),
        "the log says why the endpoints are closed: {messages:?}"
    );
}

/// A2: the endpoints start while the setting is on.
///
/// The setting asks for the endpoints, so they start on the free ports of
/// the operating system; a second call does not start them a second time,
/// and the ports they listen on do not change.
#[tokio::test]
async fn the_endpoints_start_while_the_auto_start_is_on() {
    let harness = Harness::with_auto_start(true);

    assert_eq!(
        auto_start_decision(true, &McpStatus::default()),
        AutoStartAction::Start,
        "the setting asks for the endpoints"
    );

    let action = apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        true,
        EndpointPorts::FREE,
    )
    .await;
    assert_eq!(action, AutoStartAction::Start, "the endpoints start");

    let status = harness.supervisor.status();
    let instance_port = status.instance_port.expect("the instance endpoint listens");
    assert_ne!(instance_port, 0, "the endpoint listens on a real port");
    assert!(status.page_port.is_some(), "the page endpoint listens");

    let again = apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        true,
        EndpointPorts::FREE,
    )
    .await;
    assert_eq!(
        again,
        AutoStartAction::Keep,
        "the endpoints that run are not started a second time"
    );
    let after = harness.supervisor.status();
    assert_eq!(
        after.instance_port,
        Some(instance_port),
        "the instance endpoint keeps its port"
    );
    assert_eq!(
        after.page_port, status.page_port,
        "the page endpoint keeps its port"
    );
}

/// A3: the endpoints follow the setting back and forth.
///
/// The endpoints are started, closed and started again: the port of the
/// instance endpoint is given back when the setting is turned off, so that
/// the port is really free and not only forgotten.
#[tokio::test]
async fn the_endpoints_follow_the_setting_back_and_forth() {
    let harness = Harness::with_auto_start(true);

    apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        true,
        EndpointPorts::FREE,
    )
    .await;
    let started = harness.supervisor.status();
    assert!(
        started.instance_port.is_some(),
        "the endpoints listen while the setting is on"
    );

    apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        false,
        EndpointPorts::FREE,
    )
    .await;
    let stopped = harness.supervisor.status();
    assert_eq!(
        stopped.instance_port, None,
        "the instance endpoint gave its port back"
    );
    assert_eq!(
        stopped.page_port, None,
        "the page endpoint gave its port back"
    );

    apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        true,
        EndpointPorts::FREE,
    )
    .await;
    assert!(
        harness.supervisor.status().instance_port.is_some(),
        "the endpoints listen again after the setting is on again"
    );
}

/// A4: the setting that the front end stores starts and stops the endpoints.
///
/// The test drives the command over the real IPC, the way the front end
/// drives it: the switch of the settings page stores the settings, and the
/// endpoints follow.
#[test]
fn the_setting_saved_by_the_front_end_starts_and_stops_the_endpoints() {
    let front_end = FrontEnd::build();

    // The stored setting says that the endpoints should not run.
    front_end.save_auto_start(false);
    let status = front_end.supervisor.status();
    assert_eq!(
        status.instance_port, None,
        "the instance endpoint does not listen"
    );
    assert_eq!(status.page_port, None, "the page endpoint does not listen");

    // The switch is turned on: the endpoints start.
    front_end.save_auto_start(true);
    let status = front_end.supervisor.status();
    assert!(
        status.instance_port.is_some(),
        "the instance endpoint listens after the setting is on"
    );
    assert!(
        status.page_port.is_some(),
        "the page endpoint listens after the setting is on"
    );

    // The switch is turned off again: the endpoints are closed.
    front_end.save_auto_start(false);
    let status = front_end.supervisor.status();
    assert_eq!(
        status.instance_port, None,
        "the instance endpoint is closed after the setting is off"
    );
    assert_eq!(
        status.page_port, None,
        "the page endpoint is closed after the setting is off"
    );
}

/// A6: the endpoints of the start follow the setting that is stored.
///
/// The start of the application reads the setting out of the file of the
/// settings: while the setting is off, the endpoints of the start do not
/// run at all, and while it is on, they run.
#[tokio::test]
async fn the_endpoints_of_the_start_follow_the_stored_setting() {
    let harness = Harness::with_auto_start(false);
    let action = start_the_endpoints_of_the_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        EndpointPorts::FREE,
    )
    .await;
    assert_eq!(
        action,
        AutoStartAction::Keep,
        "the endpoints do not start while the setting is off"
    );
    let status = harness.supervisor.status();
    assert_eq!(
        status.instance_port, None,
        "the instance endpoint does not listen"
    );
    assert_eq!(status.page_port, None, "the page endpoint does not listen");

    let harness = Harness::with_auto_start(true);
    let action = start_the_endpoints_of_the_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        EndpointPorts::FREE,
    )
    .await;
    assert_eq!(
        action,
        AutoStartAction::Start,
        "the endpoints start while the setting is on"
    );
    let status = harness.supervisor.status();
    assert!(
        status.instance_port.is_some(),
        "the instance endpoint listens"
    );
    assert!(status.page_port.is_some(), "the page endpoint listens");
}

/// A5: the start and the stop of the endpoints are written into the log.
///
/// The user cannot see the state of the endpoints, so the log is the place
/// that tells why they run or why they do not.
#[tokio::test]
async fn the_start_and_the_stop_of_the_endpoints_are_written_into_the_log() {
    let harness = Harness::with_auto_start(true);

    apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        true,
        EndpointPorts::FREE,
    )
    .await;
    apply_auto_start(
        Arc::clone(&harness.state),
        Arc::clone(&harness.supervisor),
        false,
        EndpointPorts::FREE,
    )
    .await;

    let messages = harness.messages("mcp.auto_start");
    assert!(
        messages
            .iter()
            .any(|message| message.contains("start because")),
        "the log holds the start of the endpoints: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("closed because")),
        "the log holds the stop of the endpoints: {messages:?}"
    );
}

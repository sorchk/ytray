//! The desktop shell of YTray.
//!
//! The shell is the assembly: it opens the state of the application, starts
//! the two MCP endpoints, builds the tray and hands the commands of the front
//! end to `ytray_core`. Every decision that can be tested lives in the core,
//! so that the core can be tested on a machine that cannot show a window at
//! all.

mod commands;
mod tray;

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod mcp_auto_start_tests;
#[cfg(test)]
mod version_tests;

use std::sync::Arc;
use tauri::Manager;
use ytray_core::mcp::instance_server::InstanceServer;
use ytray_core::mcp::page_server::PageMcpServer;
use ytray_core::mcp_supervisor::{McpStatus, McpSupervisor};
use ytray_core::shell::{self, AppState};

/// The version the MCP endpoints report.
pub(crate) const VERSION: &str = env!("YTRAY_VERSION");

/// The ports the two MCP endpoints listen on.
///
/// The ports are a part of the state of the application, so that a test can
/// ask the operating system for a free pair of them instead of taking the
/// ports of the running application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EndpointPorts {
    /// The port of the instance endpoint.
    pub(crate) instance: u16,
    /// The port of the page endpoint.
    pub(crate) page: u16,
}

impl EndpointPorts {
    /// The ports of the production configuration.
    pub(crate) const PRODUCTION: Self = Self {
        instance: ytray_core::mcp::PORT,
        page: ytray_core::mcp::page_server::PAGE_PORT,
    };

    /// The ports of a test: the operating system picks a free pair of them.
    #[cfg(test)]
    pub(crate) const FREE: Self = Self {
        instance: 0,
        page: 0,
    };
}

/// What the shell has to do with the MCP endpoints.
///
/// The decision is taken by [`auto_start_decision`], which is a pure
/// function: the rule that the setting of the auto start is applied with can
/// be tested without an endpoint and without a running application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoStartAction {
    /// The endpoints have to start.
    Start,
    /// The endpoints have to stop.
    Stop,
    /// The endpoints keep the state they have.
    Keep,
}

/// The decision the shell takes about the MCP endpoints.
///
/// The setting asks for the endpoints or it does not; the status says
/// whether they already run. The decision is the one of the macOS build: the
/// endpoints run while the setting asks for them and they are closed while
/// it does not, and a second call does not start what already runs.
pub(crate) fn auto_start_decision(enabled: bool, status: &McpStatus) -> AutoStartAction {
    let running = status.instance_port.is_some() || status.page_port.is_some();
    match (enabled, running) {
        (true, false) => AutoStartAction::Start,
        (false, true) => AutoStartAction::Stop,
        _ => AutoStartAction::Keep,
    }
}

/// Start the application.
pub fn run() {
    let state = match AppState::from_env() {
        Ok(state) => Arc::new(state),
        Err(error) => {
            // There is no state and no log to write to yet, so the reason
            // goes to the terminal the user started.
            eprintln!("YTray cannot open its own configuration: {error}");
            std::process::exit(1);
        }
    };
    let application = configure(tauri::Builder::default(), Arc::clone(&state))
        .setup(move |app| {
            let supervisor = app.state::<Arc<McpSupervisor>>().inner().clone();
            let ports = *app.state::<EndpointPorts>();
            let state = Arc::clone(&state);
            let launching =
                shell::running_instance_count(&shell::list_instances(&state, false)) > 0;
            let state_of_the_endpoints = Arc::clone(&state);
            tauri::async_runtime::spawn(async move {
                start_the_endpoints_of_the_start(state_of_the_endpoints, supervisor, ports).await;
            });
            if let Err(error) = tray::build_tray(app.handle(), launching) {
                // The tray is the way the user reaches the application, so
                // its absence ends the start; the reason is written to the
                // log first, so that the failure leaves a trace like the
                // failure of an endpoint does.
                return Err(report_tray_failure(&state, &error).into());
            }
            Ok(())
        })
        .run(tauri::generate_context!());
    if let Err(error) = application {
        eprintln!("YTray cannot start: {error}");
        std::process::exit(1);
    }
}

/// The parts of the shell that the front end and the tests share.
///
/// The state and the list of the commands are written once here, so that the
/// contract tests drive exactly the shell that runs on the desktop: a test
/// that calls a command the real shell does not know would prove nothing.
pub(crate) fn configure<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
    state: Arc<AppState>,
) -> tauri::Builder<R> {
    configure_with_ports(builder, state, EndpointPorts::PRODUCTION)
}

/// The parts of the shell, with the ports the endpoints listen on.
///
/// The supervisor and the ports are managed here, so that the command that
/// stores the settings can reach them: the setting of the auto start has to
/// reach the endpoints while the application runs. A test that starts the
/// endpoints asks for the free ports, so that it does not take the ports of
/// the running application.
pub(crate) fn configure_with_ports<R: tauri::Runtime>(
    builder: tauri::Builder<R>,
    state: Arc<AppState>,
    ports: EndpointPorts,
) -> tauri::Builder<R> {
    builder
        .manage(state)
        .manage(Arc::new(McpSupervisor::new()))
        .manage(ports)
        .invoke_handler(tauri::generate_handler![
            commands::list_runtimes,
            commands::list_instances,
            commands::open_instance,
            commands::stop_instance,
            commands::focus_instance,
            commands::get_settings,
            commands::save_settings,
            commands::autostart_state,
            commands::set_autostart,
            commands::recent_diagnostics,
        ])
}

/// Write the reason of a tray that cannot be built into the diagnostics.
///
/// The tray is the way the user reaches the application on Linux, so its
/// absence ends the start of the application. The reason is written to the
/// log before the start ends, so that the failure leaves a trace like the
/// failure of an endpoint does.
///
/// The answer of the function is the message that ends the start.
pub(crate) fn report_tray_failure(state: &AppState, error: &tauri::Error) -> String {
    let message = format!("the tray icon cannot be built: {error}");
    state.diagnostics.error("tray.build", message.clone());
    message
}

/// Start the endpoints the way the setting of the auto start asks for.
///
/// The setting is read from the file of the settings; a file that cannot be
/// read leaves the default of the model, which asks for the endpoints.
///
/// The function is the start of the application: the tests call it as well,
/// so that the rule of the start is the same rule the tests hold.
pub(crate) async fn start_the_endpoints_of_the_start(
    state: Arc<AppState>,
    supervisor: Arc<McpSupervisor>,
    ports: EndpointPorts,
) -> AutoStartAction {
    let enabled = match shell::get_settings(&state) {
        Ok(settings) => settings.mcp_auto_start,
        Err(error) => {
            state.diagnostics.error(
                "mcp.auto_start",
                format!(
                    "the setting of the auto start cannot be read, the endpoints start as the model asks: {error}"
                ),
            );
            true
        }
    };
    apply_auto_start(state, supervisor, enabled, ports).await
}

/// Apply the setting of the auto start to the MCP endpoints.
///
/// The decision is the one of [`auto_start_decision`]; this function does
/// what the decision says and writes what it did into the log, so that the
/// user can tell why the endpoints are closed.
pub(crate) async fn apply_auto_start(
    state: Arc<AppState>,
    supervisor: Arc<McpSupervisor>,
    enabled: bool,
    ports: EndpointPorts,
) -> AutoStartAction {
    let action = auto_start_decision(enabled, &supervisor.status());
    let diagnostics = Arc::clone(&state.diagnostics);
    match action {
        AutoStartAction::Start => {
            diagnostics.info(
                "mcp.auto_start",
                "the MCP endpoints start because the auto start is on in the settings",
            );
            start_the_endpoints(state, supervisor, ports).await;
        }
        AutoStartAction::Stop => {
            diagnostics.info(
                "mcp.auto_start",
                "the MCP endpoints are closed because the auto start is off in the settings",
            );
            stop_the_endpoints(&state, &supervisor).await;
        }
        AutoStartAction::Keep => {
            let message = if enabled {
                "the MCP endpoints keep the state they have"
            } else {
                "the MCP endpoints stay closed because the auto start is off in the settings"
            };
            diagnostics.info("mcp.auto_start", message);
        }
    }
    action
}

/// Build the two MCP endpoints of the application.
///
/// The endpoints are built the same way every time, so that the start and
/// the stop of the shell cannot drift apart: the stop does not build them
/// again, but a second start has to build the same endpoints.
fn build_the_endpoints(
    state: &AppState,
    page_port: u16,
) -> (Arc<InstanceServer>, Arc<PageMcpServer>) {
    let instance_server = Arc::new(InstanceServer::new(
        Arc::clone(&state.manager),
        state.settings.clone(),
        VERSION,
    ));
    let page_server = Arc::new(
        PageMcpServer::new(
            Arc::clone(&state.instances),
            state.paths.token_file.clone(),
            Arc::clone(&state.diagnostics),
        )
        .with_port(page_port),
    );
    (instance_server, page_server)
}

/// Start the two MCP endpoints.
///
/// The endpoints are a convenience and not a requirement: when one of them
/// cannot be started, the reason is written to the log and the application
/// goes on without it.
async fn start_the_endpoints(
    state: Arc<AppState>,
    supervisor: Arc<McpSupervisor>,
    ports: EndpointPorts,
) {
    let (instance_server, page_server) = build_the_endpoints(&state, ports.page);
    let diagnostics = Arc::clone(&state.diagnostics);
    let instance = supervisor
        .start_instance_endpoint(instance_server, ports.instance)
        .await;
    match instance {
        Ok(port) => diagnostics.info(
            "mcp.instance",
            format!("the instance endpoint listens on 127.0.0.1:{port}"),
        ),
        Err(error) => diagnostics.error("mcp.instance", error.to_string()),
    }
    let page = supervisor.start_page_endpoint(page_server).await;
    match page {
        Ok(port) => diagnostics.info(
            "mcp.page",
            format!("the page endpoint listens on 127.0.0.1:{port}"),
        ),
        Err(error) => diagnostics.error("mcp.page", error.to_string()),
    }
}

/// Stop the two MCP endpoints.
///
/// The supervisor stops an endpoint that does not run without an error, so
/// the log says which of the two was running and which was not.
async fn stop_the_endpoints(state: &AppState, supervisor: &McpSupervisor) {
    let diagnostics = Arc::clone(&state.diagnostics);
    let status = supervisor.status();
    let instance = supervisor.stop_instance_endpoint().await;
    match instance {
        Ok(()) => diagnostics.info(
            "mcp.instance",
            if status.instance_port.is_some() {
                "the instance endpoint is closed"
            } else {
                "the instance endpoint was not running"
            },
        ),
        Err(error) => diagnostics.error("mcp.instance", error.to_string()),
    }
    let page = supervisor.stop_page_endpoint().await;
    match page {
        Ok(()) => diagnostics.info(
            "mcp.page",
            if status.page_port.is_some() {
                "the page endpoint is closed"
            } else {
                "the page endpoint was not running"
            },
        ),
        Err(error) => diagnostics.error("mcp.page", error.to_string()),
    }
}

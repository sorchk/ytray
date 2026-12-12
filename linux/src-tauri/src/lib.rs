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

use std::sync::Arc;
use tauri::Manager;
use ytray_core::mcp::instance_server::InstanceServer;
use ytray_core::mcp::page_server::PageMcpServer;
use ytray_core::mcp_supervisor::McpSupervisor;
use ytray_core::shell::{self, AppState};

/// The version the MCP endpoints report.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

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
    let supervisor = Arc::new(McpSupervisor::new());
    let application = configure(tauri::Builder::default(), Arc::clone(&state))
        .setup(move |app| {
            app.manage(Arc::clone(&supervisor));
            start_the_endpoints(Arc::clone(&state), supervisor);
            let launching =
                shell::running_instance_count(&shell::list_instances(&state, false)) > 0;
            if let Err(error) = tray::build_tray(app.handle(), launching, None) {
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
    builder
        .manage(state)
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

/// Start the two MCP endpoints.
///
/// The endpoints are a convenience and not a requirement: when one of them
/// cannot be started, the reason is written to the log and the application
/// goes on without it.
fn start_the_endpoints(state: Arc<AppState>, supervisor: Arc<McpSupervisor>) {
    let instance_server = Arc::new(InstanceServer::new(
        Arc::clone(&state.manager),
        state.settings.clone(),
        VERSION,
    ));
    let page_server = Arc::new(PageMcpServer::new(
        Arc::clone(&state.instances),
        state.paths.token_file.clone(),
        Arc::clone(&state.diagnostics),
    ));
    let instance_state = Arc::clone(&state);
    let instance_supervisor = Arc::clone(&supervisor);
    tauri::async_runtime::spawn(async move {
        let outcome = instance_supervisor
            .start_instance_endpoint(instance_server, ytray_core::mcp::PORT)
            .await;
        match outcome {
            Ok(port) => instance_state.diagnostics.info(
                "mcp.instance",
                format!("the instance endpoint listens on 127.0.0.1:{port}"),
            ),
            Err(error) => instance_state
                .diagnostics
                .error("mcp.instance", error.to_string()),
        }
    });
    let page_state = Arc::clone(&state);
    tauri::async_runtime::spawn(async move {
        let outcome = supervisor.start_page_endpoint(page_server).await;
        match outcome {
            Ok(port) => page_state.diagnostics.info(
                "mcp.page",
                format!("the page endpoint listens on 127.0.0.1:{port}"),
            ),
            Err(error) => page_state.diagnostics.error("mcp.page", error.to_string()),
        }
    });
}

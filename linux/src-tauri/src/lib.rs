//! The desktop shell of YTray.
//!
//! The shell is the assembly: it opens the state of the application, starts
//! the two MCP endpoints, builds the tray and hands the commands of the front
//! end to `ytray_core`. Every decision that can be tested lives in the core,
//! so that the core can be tested on a machine that cannot show a window at
//! all.

mod commands;
mod tray;

use std::sync::Arc;
use tauri::Manager;
use ytray_core::mcp::instance_server::InstanceServer;
use ytray_core::mcp::page_server::PageMcpServer;
use ytray_core::mcp_supervisor::McpSupervisor;
use ytray_core::shell::{self, AppState};

/// The version the MCP endpoints report.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Start the application.
pub fn run() {
    let application = tauri::Builder::default()
        .setup(|app| {
            let state = match AppState::from_env() {
                Ok(state) => Arc::new(state),
                Err(error) => {
                    // There is no state and no log to write to yet, so the
                    // reason goes to the terminal the user started.
                    eprintln!("YTray cannot open its own configuration: {error}");
                    return Err(error.to_string().into());
                }
            };
            app.manage(Arc::clone(&state));
            let supervisor = Arc::new(McpSupervisor::new());
            app.manage(Arc::clone(&supervisor));
            start_the_endpoints(Arc::clone(&state), supervisor);
            let launching =
                shell::running_instance_count(&shell::list_instances(&state, false)) > 0;
            tray::build_tray(app.handle(), launching, None)?;
            Ok(())
        })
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
        .run(tauri::generate_context!());
    if let Err(error) = application {
        eprintln!("YTray cannot start: {error}");
        std::process::exit(1);
    }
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

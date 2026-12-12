//! The commands the front end calls.
//!
//! Every command is a thin wrapper: the state is taken from Tauri, the work
//! is done by `ytray_core::shell` and the error of the core is turned into a
//! string, because that is what a Tauri command hands back to the front end.
//!
//! The core keeps its own types; the ones that the front end reads with
//! another shape are mirrored here. The core is not changed, so the mirrors
//! live in this file.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use ytray_core::autostart::AutostartState;
use ytray_core::diagnostics::DiagnosticEntry;
use ytray_core::instances::BrowserInstance;
use ytray_core::manager::OpenRequest;
use ytray_core::mcp_supervisor::McpSupervisor;
use ytray_core::runtime::discovery::{BrowserKind, BrowserRuntime, RuntimeSource};
use ytray_core::settings::LaunchSettings;
use ytray_core::shell::{self, AppState};

use crate::EndpointPorts;

/// A browser the host can start, in the shape the front end reads.
///
/// The core keeps the fields in snake case and the two enumerations as the
/// names of their variants; the front end uses camel case and the lower case
/// words of the macOS model, so the values are translated here.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    /// The stable identity of the runtime.
    pub id: String,
    /// The name of the browser, e.g. `Google Chrome`.
    pub name: String,
    /// The version of the browser.
    pub version: String,
    /// The architecture of the host.
    pub architecture: String,
    /// The absolute path of the browser executable.
    pub executable_path: String,
    /// Where the runtime came from.
    pub source: &'static str,
    /// The engine of the runtime.
    pub kind: &'static str,
}

impl From<BrowserRuntime> for RuntimeInfo {
    fn from(runtime: BrowserRuntime) -> Self {
        Self {
            id: runtime.id,
            name: runtime.name,
            version: runtime.version,
            architecture: runtime.architecture,
            executable_path: runtime.executable_path.to_string_lossy().into_owned(),
            source: source_name(runtime.source),
            kind: kind_name(runtime.kind),
        }
    }
}

/// The word the front end knows the source of a runtime by.
fn source_name(source: RuntimeSource) -> &'static str {
    match source {
        RuntimeSource::System => "system",
        RuntimeSource::Managed => "managed",
        RuntimeSource::Custom => "custom",
    }
}

/// The word the front end knows the engine of a runtime by.
fn kind_name(kind: BrowserKind) -> &'static str {
    match kind {
        BrowserKind::Chrome => "chrome",
        BrowserKind::ChromeBeta => "chromeBeta",
        BrowserKind::Chromium => "chromium",
        BrowserKind::Edge => "edge",
        BrowserKind::ChromeForTesting => "chromeForTesting",
    }
}

/// The result of a launch, in the shape the front end reads.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenInstanceOutcome {
    /// The instance that was started.
    pub instance: BrowserInstance,
    /// What the launch is doing, e.g. `starting`.
    pub launch_status: &'static str,
}

/// The request of a launch, in the shape the front end writes.
///
/// The core keeps its own request type; the front end sends the fields as
/// they are, so they are read here and handed over.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenInstanceInput {
    /// The instance of the history that is started again.
    pub instance_id: Option<String>,
    /// The page the new instance opens.
    pub url: Option<String>,
    /// The runtime the new instance uses.
    pub runtime_id: Option<String>,
    /// Whether the instance goes through the configured proxy.
    pub use_proxy: bool,
}

impl From<OpenInstanceInput> for OpenRequest {
    fn from(input: OpenInstanceInput) -> Self {
        Self {
            instance_id: input.instance_id,
            url: input.url,
            runtime_id: input.runtime_id,
            use_proxy: input.use_proxy,
        }
    }
}

/// The browsers the host can start.
#[tauri::command]
pub async fn list_runtimes(state: State<'_, Arc<AppState>>) -> Result<Vec<RuntimeInfo>, String> {
    let runtimes = shell::list_runtimes(state.inner()).await;
    Ok(runtimes.into_iter().map(RuntimeInfo::from).collect())
}

/// The instances of the application, or the whole history.
#[tauri::command]
pub fn list_instances(
    state: State<'_, Arc<AppState>>,
    include_history: bool,
) -> Result<Vec<BrowserInstance>, String> {
    Ok(shell::list_instances(state.inner(), include_history))
}

/// Start a new instance, or start a one of the history again.
///
/// The front end sends the request as one object under the key `input`, so
/// the command reads it there and hands the fields over to the core.
#[tauri::command]
pub async fn open_instance(
    state: State<'_, Arc<AppState>>,
    input: OpenInstanceInput,
) -> Result<OpenInstanceOutcome, String> {
    let request = OpenRequest::from(input);
    let outcome = shell::open_instance(state.inner(), request)
        .await
        .map_err(|error| error.to_string())?;
    Ok(OpenInstanceOutcome {
        instance: outcome.instance,
        launch_status: outcome.launch_status,
    })
}

/// Stop an instance.
#[tauri::command]
pub async fn stop_instance(
    state: State<'_, Arc<AppState>>,
    instance_id: String,
) -> Result<(), String> {
    shell::stop_instance(state.inner(), &instance_id)
        .await
        .map_err(|error| error.to_string())
}

/// Bring the window of a running instance to the front.
#[tauri::command]
pub async fn focus_instance(
    state: State<'_, Arc<AppState>>,
    instance_id: String,
) -> Result<(), String> {
    shell::focus_instance(state.inner(), &instance_id)
        .await
        .map_err(|error| error.to_string())
}

/// The settings the application starts with.
///
/// The key `defaultRuntimeID` is always there: the core leaves it out of the
/// file while no runtime is picked, and the front end reads a missing key as
/// a crash.
#[tauri::command]
pub fn get_settings(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let settings = shell::get_settings(state.inner()).map_err(|error| error.to_string())?;
    let mut value = serde_json::to_value(&settings).map_err(|error| error.to_string())?;
    if let Some(object) = value.as_object_mut() {
        object.entry("defaultRuntimeID").or_insert(Value::Null);
    }
    Ok(value)
}

/// Store the settings.
///
/// The setting of the MCP auto start reaches the endpoints while the
/// application runs: when the user turns the setting on, the endpoints
/// start, and when the user turns it off, they are closed. The command
/// reads the setting that is stored before it writes the new one, so that
/// only a change starts or stops the endpoints.
#[tauri::command]
pub async fn save_settings(
    state: State<'_, Arc<AppState>>,
    supervisor: State<'_, Arc<McpSupervisor>>,
    ports: State<'_, EndpointPorts>,
    settings: LaunchSettings,
) -> Result<(), String> {
    let before = shell::get_settings(state.inner()).map_err(|error| error.to_string())?;
    shell::save_settings(state.inner(), &settings).map_err(|error| error.to_string())?;
    if settings.mcp_auto_start != before.mcp_auto_start {
        crate::apply_auto_start(
            Arc::clone(state.inner()),
            Arc::clone(supervisor.inner()),
            settings.mcp_auto_start,
            *ports.inner(),
        )
        .await;
    }
    Ok(())
}

/// Whether the application starts with the desktop session.
#[tauri::command]
pub fn autostart_state(state: State<'_, Arc<AppState>>) -> Result<&'static str, String> {
    Ok(autostart_name(shell::autostart_state(state.inner())))
}

/// Start the application with the desktop session, or stop doing so.
///
/// The command is written for every runtime of Tauri and not only for the
/// one of the real shell, so that the contract tests can drive it over the
/// mock runtime.
#[tauri::command]
pub fn set_autostart<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<&'static str, String> {
    let executable = executable_path(&app);
    let state_after = shell::set_autostart_with_executable(state.inner(), enabled, &executable)
        .map_err(|error| error.to_string())?;
    Ok(autostart_name(state_after))
}

/// The most recent diagnostic events, newest first.
#[tauri::command]
pub fn recent_diagnostics(
    state: State<'_, Arc<AppState>>,
    limit: usize,
) -> Result<Vec<DiagnosticEntry>, String> {
    Ok(shell::recent_diagnostics(state.inner(), limit))
}

/// The word the front end knows the state of the autostart by.
fn autostart_name(state: AutostartState) -> &'static str {
    match state {
        AutostartState::Enabled => "enabled",
        AutostartState::Disabled => "disabled",
        AutostartState::Unavailable => "unavailable",
    }
}

/// The executable that the desktop entry has to point at.
///
/// `tauri::process::current_binary` is the answer of Tauri: on Linux it
/// gives the AppImage itself when the application runs from one, and the
/// real binary otherwise. `shell::current_executable` reads `/proc/self/exe`,
/// which is the unpacked path of an AppImage and changes with every start,
/// so it is only the fallback.
fn executable_path<R: tauri::Runtime>(app: &AppHandle<R>) -> PathBuf {
    match tauri::process::current_binary(&app.env()) {
        Ok(path) => path,
        Err(_) => shell::current_executable(),
    }
}

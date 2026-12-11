//! The HTTP layer of the MCP instance endpoint.
//!
//! The protocol layer ([`crate::mcp`]) knows the JSON-RPC shapes, the tool
//! definitions and the modern protocol rules; this module knows how a request
//! reaches them over HTTP and how the five YTray tools are answered from the
//! [`InstanceManager`].
//!
//! The rules the endpoint follows are the ones of the macOS server
//! (`darwin/Sources/YTray/MCPServer.swift`), spelled out in
//! `.superpowers/sdd/2026-12-11-linux-core-app/task-10b-contract.md`:
//!
//! * the endpoint listens on `127.0.0.1:19222` and answers `POST /mcp`;
//! * every other path and every other method answers the JSON-RPC error
//!   `MCP endpoint not found` with the status `404`;
//! * a request from another host or another origin is refused with `403`,
//!   a request that is not JSON is refused with `415` or `400`;
//! * a request without an `id` is a notification: it is answered with `202`
//!   and an empty body;
//! * a tool that fails is **not** a failed request: the answer is `200` with
//!   `isError: true` and the message of the failure.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use serde::Serialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::instances::{BrowserInstance, InstanceStatus};
use crate::manager::{InstanceManager, OpenRequest};
use crate::runtime::discovery::{BrowserKind, BrowserRuntime, RuntimeSource};
use crate::settings::SettingsStore;

use super::{
    is_allowed_start_url, is_modern, optional_bool, optional_string, selected_initialize_version,
    server_info, server_meta, supported_versions, tool_error, tool_result, validate_arguments,
    validate_modern, INSTRUCTIONS,
};

/// How long a `stop_browser_instance` waits for the browser to leave.
///
/// The contract does not name a timeout; the manager needs one, and ten
/// seconds is the time a browser may take to close its windows.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest body the endpoint reads.
const MAX_BODY: usize = 8 * 1024 * 1024;

/// The header that carries the protocol version of a modern request.
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

/// The header that carries the method of a modern request.
const METHOD_HEADER: &str = "mcp-method";

/// The header that carries the tool name of a modern `tools/call`.
const NAME_HEADER: &str = "mcp-name";

/// The arguments `list_browser_runtimes` accepts: none.
const NO_ARGUMENTS: [&str; 0] = [];

/// The arguments `list_browser_instances` accepts.
const INSTANCE_LIST_ARGUMENTS: [&str; 1] = ["include_history"];

/// The arguments `open_browser_instance` accepts.
const OPEN_ARGUMENTS: [&str; 4] = ["instance_id", "url", "runtime_id", "use_proxy"];

/// The arguments `focus_browser_instance` accepts.
const FOCUS_ARGUMENTS: [&str; 1] = ["instance_id"];

/// The arguments `stop_browser_instance` accepts.
const STOP_ARGUMENTS: [&str; 1] = ["instance_id"];

/// The lifetime of the cached tool list of a modern request.
const TOOLS_LIST_TTL_MS: u64 = 3_600_000;

/// The cache scope of the cached tool list of a modern request.
const TOOLS_LIST_CACHE_SCOPE: &str = "public";

/// The MCP endpoint of the application.
pub struct InstanceServer {
    /// The instances the tools act on.
    manager: Arc<InstanceManager>,
    /// The settings the tools read (the default runtime).
    settings: SettingsStore,
    /// The version the server reports.
    version: String,
}

impl InstanceServer {
    /// Build the endpoint.
    pub fn new(manager: Arc<InstanceManager>, settings: SettingsStore, version: &str) -> Self {
        Self {
            manager,
            settings,
            version: version.to_string(),
        }
    }

    /// The router of the endpoint.
    ///
    /// Only `POST /mcp` is routed; every other path and every other method
    /// reaches the same handler, which answers the JSON-RPC error of the
    /// contract instead of the default answer of the framework.
    pub fn router(self: Arc<Self>) -> Router {
        Router::<Arc<InstanceServer>>::new()
            .route("/mcp", any(handle_request))
            .fallback(handle_request)
            .with_state(self)
    }

    /// Serve the endpoint on `127.0.0.1:19222` until the process stops.
    pub async fn serve(self: Arc<Self>) -> anyhow::Result<()> {
        let router = self.router();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", super::PORT)).await?;
        axum::serve(listener, router).await?;
        Ok(())
    }

    /// Answer one request.
    ///
    /// The checks run in the order of the contract: the method and the path
    /// first, then the host, the origin and the content type, then the body,
    /// then the shape of the request, then the rules of the modern protocol,
    /// and only then the method itself.
    async fn handle(self: Arc<Self>, request: Request) -> Response {
        if request.method() != Method::POST || request.uri().path() != "/mcp" {
            return error_response(
                StatusCode::NOT_FOUND,
                None,
                -32601,
                "MCP endpoint not found",
                None,
            );
        }
        if !allowed_host(header_text(&request, header::HOST).as_deref()) {
            return error_response(
                StatusCode::FORBIDDEN,
                None,
                -32600,
                "Forbidden host or origin",
                None,
            );
        }
        if !allowed_origin(header_text(&request, header::ORIGIN).as_deref()) {
            return error_response(
                StatusCode::FORBIDDEN,
                None,
                -32600,
                "Forbidden host or origin",
                None,
            );
        }
        let header_version = header_text(&request, PROTOCOL_VERSION_HEADER);
        let header_method = header_text(&request, METHOD_HEADER);
        let header_name = header_text(&request, NAME_HEADER);
        let content_type = header_text(&request, header::CONTENT_TYPE).unwrap_or_default();
        if !content_type
            .to_ascii_lowercase()
            .starts_with("application/json")
        {
            return error_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                None,
                -32600,
                "Content-Type must be application/json",
                None,
            );
        }
        let bytes = match axum::body::to_bytes(request.into_body(), MAX_BODY).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return error_response(StatusCode::BAD_REQUEST, None, -32700, "Parse error", None)
            }
        };
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(body) => body,
            Err(_) => {
                return error_response(StatusCode::BAD_REQUEST, None, -32700, "Parse error", None)
            }
        };
        if !body.is_object() {
            return error_response(StatusCode::BAD_REQUEST, None, -32700, "Parse error", None);
        }
        let id = body.get("id").cloned();
        if body.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return error_response(
                StatusCode::BAD_REQUEST,
                id.as_ref(),
                -32600,
                "Invalid Request",
                None,
            );
        }
        let Some(method) = body
            .get("method")
            .and_then(Value::as_str)
            .filter(|method| !method.is_empty())
        else {
            return error_response(
                StatusCode::BAD_REQUEST,
                id.as_ref(),
                -32600,
                "Invalid Request",
                None,
            );
        };
        let params = body.get("params");
        let modern = is_modern(params, header_version.as_deref());
        if modern {
            if let Some(error) = validate_modern(
                params,
                header_version.as_deref(),
                header_method.as_deref(),
                header_name.as_deref(),
                method,
            ) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    id.as_ref(),
                    error.code,
                    &error.message,
                    error.data.as_ref(),
                );
            }
        }
        let Some(id) = id else {
            return StatusCode::ACCEPTED.into_response();
        };
        let value = match method {
            "initialize" => self.initialize_result(params),
            "server/discover" => discover_result(&self.version),
            "ping" => json!({}),
            "tools/list" => tools_list_value(modern),
            "tools/call" => {
                Arc::clone(&self)
                    .call_tool(params.unwrap_or(&Value::Null))
                    .await
            }
            _ => {
                let status = if modern {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                };
                return error_response(status, Some(&id), -32601, "Method not found", None);
            }
        };
        let payload = super::result(id.clone(), value, modern, &self.version);
        let value = payload.get("result").cloned().unwrap_or(Value::Null);
        success_response(StatusCode::OK, &id, &value)
    }

    /// The result of `initialize`.
    fn initialize_result(&self, params: Option<&Value>) -> Value {
        let requested = params
            .and_then(|params| params.get("protocolVersion"))
            .and_then(Value::as_str);
        json!({
            "protocolVersion": selected_initialize_version(requested),
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": server_info(&self.version),
            "instructions": INSTRUCTIONS,
        })
    }

    /// Answer a `tools/call`.
    ///
    /// A tool that fails is not a failed request: the answer carries the
    /// message of the failure and `isError: true`.
    async fn call_tool(self: Arc<Self>, params: &Value) -> Value {
        let Some(object) = params.as_object() else {
            return tool_error("params and tool name are required");
        };
        let Some(name) = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return tool_error("params and tool name are required");
        };
        let arguments = match object.get("arguments") {
            None => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => return tool_error("arguments must be an object"),
        };
        match name {
            "list_browser_runtimes" => self.list_browser_runtimes(&arguments).await,
            "list_browser_instances" => self.list_browser_instances(&arguments),
            "open_browser_instance" => self.open_browser_instance(&arguments).await,
            "focus_browser_instance" => self.focus_browser_instance(&arguments).await,
            "stop_browser_instance" => self.stop_browser_instance(&arguments).await,
            other => tool_error(format!("Unknown tool: {other}")),
        }
    }

    /// The `list_browser_runtimes` tool.
    async fn list_browser_runtimes(&self, arguments: &Map<String, Value>) -> Value {
        if let Some(error) = validate_arguments(arguments, &NO_ARGUMENTS) {
            return tool_error(error);
        }
        let default_runtime_id = self
            .settings
            .read()
            .ok()
            .and_then(|settings| settings.default_runtime_id);
        let runtimes = self.manager.runtimes().await;
        let list: Vec<Value> = runtimes
            .iter()
            .map(|runtime| {
                let is_default = match default_runtime_id {
                    Some(default) => runtime.id.eq_ignore_ascii_case(&default.to_string()),
                    None => false,
                };
                Self::runtime_json(runtime, is_default)
            })
            .collect();
        tool_result(json!({"runtimes": list}))
    }

    /// The `list_browser_instances` tool.
    fn list_browser_instances(&self, arguments: &Map<String, Value>) -> Value {
        if let Some(error) = validate_arguments(arguments, &INSTANCE_LIST_ARGUMENTS) {
            return tool_error(error);
        }
        let include_history = match optional_bool(arguments, "include_history") {
            Ok(value) => value.unwrap_or(false),
            Err(error) => return tool_error(error),
        };
        let instances = Self::sort_instances(self.manager.list(include_history));
        let list: Vec<Value> = instances.iter().map(Self::instance_json).collect();
        tool_result(json!({"instances": list}))
    }

    /// The `open_browser_instance` tool.
    async fn open_browser_instance(&self, arguments: &Map<String, Value>) -> Value {
        if let Some(error) = validate_arguments(arguments, &OPEN_ARGUMENTS) {
            return tool_error(error);
        }
        let instance_id = arguments.get("instance_id");
        if instance_id.is_some() && arguments.len() > 1 {
            return tool_error("instance_id cannot be combined with new-instance options");
        }
        let use_proxy = match optional_bool(arguments, "use_proxy") {
            Ok(value) => value.unwrap_or(false),
            Err(error) => return tool_error(error),
        };
        let instance_id = match optional_string(arguments, "instance_id") {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let url = match optional_string(arguments, "url") {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        let runtime_id = match optional_string(arguments, "runtime_id") {
            Ok(value) => value,
            Err(error) => return tool_error(error),
        };
        if let Some(id) = instance_id.as_deref() {
            if Uuid::parse_str(id.trim()).is_err() {
                return tool_error("instance_id is not a valid id");
            }
            let request = OpenRequest {
                instance_id: Some(id.trim().to_string()),
                url: None,
                runtime_id: None,
                use_proxy: false,
            };
            return match self.manager.open(request).await {
                Ok(outcome) => {
                    let mut value = Self::instance_json(&outcome.instance);
                    value["launch_status"] = json!(outcome.launch_status);
                    tool_result(value)
                }
                Err(error) => tool_error(error.to_string()),
            };
        }
        let url = url.map(|url| url.trim().to_string());
        if let Some(url) = url.as_deref() {
            if !is_allowed_start_url(url) {
                return tool_error("url must use http, https, chrome, or about");
            }
        }
        if let Some(id) = runtime_id.as_deref() {
            if Uuid::parse_str(id.trim()).is_err() {
                return tool_error("runtime_id is not a valid id");
            }
        }
        let request = OpenRequest {
            instance_id: None,
            url,
            runtime_id,
            use_proxy,
        };
        match self.manager.open(request).await {
            Ok(outcome) => {
                let mut value = Self::instance_json(&outcome.instance);
                value["launch_status"] = json!(outcome.launch_status);
                tool_result(value)
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    /// The `focus_browser_instance` tool.
    ///
    /// Linux has no portable way to raise the window of another process, so
    /// the answer tells the truth: the handler of the manager either raised
    /// the window or it did not.
    async fn focus_browser_instance(&self, arguments: &Map<String, Value>) -> Value {
        if let Some(error) = validate_arguments(arguments, &FOCUS_ARGUMENTS) {
            return tool_error(error);
        }
        let Some(id) = instance_id_of(arguments) else {
            return tool_error("instance_id is required");
        };
        if Uuid::parse_str(&id).is_err() {
            return tool_error("instance_id is not a valid id");
        }
        let Some(instance) = self.running_instance(&id) else {
            return tool_error("running browser instance was not found");
        };
        match self.manager.focus(&id).await {
            Ok(()) => tool_result(json!({"instance_id": instance.id, "status": "focused"})),
            Err(error) => tool_error(error.to_string()),
        }
    }

    /// The `stop_browser_instance` tool.
    async fn stop_browser_instance(&self, arguments: &Map<String, Value>) -> Value {
        if let Some(error) = validate_arguments(arguments, &STOP_ARGUMENTS) {
            return tool_error(error);
        }
        let Some(id) = instance_id_of(arguments) else {
            return tool_error("instance_id is required");
        };
        if Uuid::parse_str(&id).is_err() {
            return tool_error("instance_id is not a valid id");
        }
        let Some(instance) = self.running_instance(&id) else {
            return tool_error("running browser instance was not found");
        };
        match self.manager.stop(&id, STOP_TIMEOUT).await {
            Ok(()) => tool_result(json!({"instance_id": instance.id, "status": "stopping"})),
            Err(error) => tool_error(error.to_string()),
        }
    }

    /// The running instance with the given id.
    fn running_instance(&self, id: &str) -> Option<BrowserInstance> {
        self.manager.list(true).into_iter().find(|instance| {
            instance.status == InstanceStatus::Running && instance.id.eq_ignore_ascii_case(id)
        })
    }

    /// The JSON of one instance.
    ///
    /// The keys are the ones of the macOS model, and they are built by hand:
    /// the Rust struct carries the names of the instance file, not the names
    /// of the answer.
    fn instance_json(instance: &BrowserInstance) -> Value {
        let badge = if instance.identity_badge.is_empty() {
            Value::Null
        } else {
            Value::String(instance.identity_badge.clone())
        };
        json!({
            "id": instance.id,
            "name": instance.name,
            "runtime": instance.runtime_name,
            "runtime_id": instance.runtime_id,
            "status": status_word(instance.status),
            "pid": instance.process_id,
            "debug_port": instance.debug_port,
            "start_url": instance.start_url,
            "started_at": instance.started_at,
            "page_title": instance.last_page_title,
            "page_url": instance.last_page_url,
            "dock_badge": badge,
        })
    }

    /// The JSON of one runtime.
    fn runtime_json(runtime: &BrowserRuntime, is_default: bool) -> Value {
        json!({
            "id": runtime.id,
            "name": runtime.name,
            "version": runtime.version,
            "kind": kind_word(runtime.kind),
            "source": source_word(runtime.source),
            "default": is_default,
        })
    }

    /// The order the instances are listed in.
    ///
    /// The running instances come first, the history after them, and inside
    /// of a group the newest instance comes first.
    fn sort_instances(mut instances: Vec<BrowserInstance>) -> Vec<BrowserInstance> {
        instances.sort_by(|left, right| {
            let left_running = left.status == InstanceStatus::Running;
            let right_running = right.status == InstanceStatus::Running;
            match (left_running, right_running) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => right.started_at.cmp(&left.started_at),
            }
        });
        instances
    }
}

/// The handler of the router: the `POST /mcp` route and the fallback share it.
async fn handle_request(State(server): State<Arc<InstanceServer>>, request: Request) -> Response {
    server.handle(request).await
}

/// The value of a header, if it is there and it is text.
fn header_text(request: &Request, name: impl axum::http::header::AsHeaderName) -> Option<String> {
    request
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
}

/// Whether the host of the request is one of ours.
///
/// A request without a `Host` header is not one of ours.
fn allowed_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host.to_lowercase();
    host == "127.0.0.1:19222" || host == "localhost:19222"
}

/// Whether the origin of the request is one of ours.
///
/// A request without an `Origin` header is not a request from a page, so it
/// is allowed.
fn allowed_origin(origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let origin = origin.to_lowercase();
    origin == "http://127.0.0.1:19222" || origin == "http://localhost:19222"
}

/// The `instance_id` of an argument map, if it carries one.
fn instance_id_of(arguments: &Map<String, Value>) -> Option<String> {
    match arguments.get("instance_id") {
        None => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Some(_) => Some(String::new()),
    }
}

/// The lower case word of a status.
fn status_word(status: InstanceStatus) -> &'static str {
    match status {
        InstanceStatus::Running => "running",
        InstanceStatus::Stopped => "stopped",
        InstanceStatus::Failed => "failed",
    }
}

/// The name of a browser engine, in the wording of macOS.
fn kind_word(kind: BrowserKind) -> &'static str {
    match kind {
        BrowserKind::Chrome => "chrome",
        BrowserKind::ChromeBeta => "chromeBeta",
        BrowserKind::Chromium => "chromium",
        BrowserKind::Edge => "edge",
        BrowserKind::ChromeForTesting => "chromeForTesting",
    }
}

/// The name of the source of a runtime, in the wording of macOS.
fn source_word(source: RuntimeSource) -> &'static str {
    match source {
        RuntimeSource::System => "system",
        RuntimeSource::Managed => "managed",
        RuntimeSource::Custom => "local",
    }
}

/// The result of `server/discover`.
fn discover_result(version: &str) -> Value {
    json!({
        "resultType": "complete",
        "supportedVersions": supported_versions(),
        "capabilities": {"tools": {"listChanged": false}},
        "_meta": server_meta(version),
        "instructions": INSTRUCTIONS,
        "ttlMs": TOOLS_LIST_TTL_MS,
        "cacheScope": TOOLS_LIST_CACHE_SCOPE,
    })
}

/// The result of `tools/list`.
fn tools_list_value(modern: bool) -> Value {
    let mut value = json!({"tools": super::tools()});
    if modern {
        value["ttlMs"] = json!(TOOLS_LIST_TTL_MS);
        value["cacheScope"] = json!(TOOLS_LIST_CACHE_SCOPE);
    }
    value
}

/// A JSON-RPC answer, in the key order of the contract.
#[derive(Serialize)]
struct SuccessEnvelope<'a> {
    /// The protocol version of the answer.
    jsonrpc: &'static str,
    /// The id of the request.
    id: &'a Value,
    /// The result of the request.
    result: &'a Value,
}

/// A JSON-RPC failure, in the key order of the contract.
#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    /// The protocol version of the answer.
    jsonrpc: &'static str,
    /// The id of the request.
    id: &'a Value,
    /// The failure of the request.
    error: ErrorObject<'a>,
}

/// The failure of a request.
#[derive(Serialize)]
struct ErrorObject<'a> {
    /// The code of the failure.
    code: i64,
    /// The wording of the failure.
    message: &'a str,
    /// The details of the failure, if it has any.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a Value>,
}

/// The answer of a request that succeeded.
fn success_response(status: StatusCode, id: &Value, result: &Value) -> Response {
    let body = SuccessEnvelope {
        jsonrpc: "2.0",
        id,
        result,
    };
    json_response(status, &body)
}

/// The answer of a request that failed.
fn error_response(
    status: StatusCode,
    id: Option<&Value>,
    code: i64,
    message: &str,
    data: Option<&Value>,
) -> Response {
    let null = Value::Null;
    let body = ErrorEnvelope {
        jsonrpc: "2.0",
        id: id.unwrap_or(&null),
        error: ErrorObject {
            code,
            message,
            data,
        },
    };
    json_response(status, &body)
}

/// The answer of the endpoint, as JSON.
fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DiagnosticLog;
    use crate::instances::InstanceStore;
    use crate::launcher::LaunchPlan;
    use crate::manager::{BoxFuture, FocusHandler, Launcher, RuntimeProvider};
    use crate::paths::AppPaths;
    use crate::process::BrowserProcess;
    use crate::settings::LaunchSettings;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The host of the requests of the tests.
    const HOST: &str = "127.0.0.1:19222";

    // ---------------------------------------------------------------------
    // Doubles
    // ---------------------------------------------------------------------

    /// A launcher that starts a `sleep` instead of a browser.
    struct FakeLauncher;

    impl Launcher for FakeLauncher {
        fn spawn<'a>(
            &'a self,
            _plan: &'a LaunchPlan,
        ) -> BoxFuture<'a, anyhow::Result<BrowserProcess>> {
            Box::pin(async move {
                let child = tokio::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg("sleep 30")
                    .kill_on_drop(true)
                    .spawn()?;
                let pid = child
                    .id()
                    .ok_or_else(|| anyhow::anyhow!("the child has no pid"))?;
                Ok(BrowserProcess { pid, child })
            })
        }

        fn stop<'a>(
            &'a self,
            process: &'a mut BrowserProcess,
            _timeout: Duration,
        ) -> BoxFuture<'a, anyhow::Result<()>> {
            Box::pin(async move {
                let _ = process.child.start_kill();
                let _ = process.child.wait().await;
                Ok(())
            })
        }
    }

    /// A runtime provider that always answers with the same list.
    struct FixedRuntimes(Vec<BrowserRuntime>);

    impl RuntimeProvider for FixedRuntimes {
        fn runtimes<'a>(&'a self) -> BoxFuture<'a, Vec<BrowserRuntime>> {
            Box::pin(async move { self.0.clone() })
        }
    }

    // ---------------------------------------------------------------------
    // Harness
    // ---------------------------------------------------------------------

    struct Harness {
        _dir: tempfile::TempDir,
        server: Arc<InstanceServer>,
        _store: Arc<InstanceStore>,
    }

    fn harness() -> Harness {
        harness_with(
            vec![sample_runtime()],
            Vec::new(),
            Arc::new(|_: &BrowserInstance| Ok(())),
        )
    }

    fn harness_with(
        runtimes: Vec<BrowserRuntime>,
        instances: Vec<BrowserInstance>,
        focus: FocusHandler,
    ) -> Harness {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let settings = LaunchSettings::default();
        SettingsStore::new(&paths.settings_file)
            .save(&settings)
            .expect("the settings file");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        for instance in instances {
            store.upsert(instance).expect("an instance");
        }
        let log = Arc::new(DiagnosticLog::new(paths.logs_dir.clone()));
        let manager = InstanceManager::with_dependencies(
            paths.clone(),
            store.clone(),
            SettingsStore::new(&paths.settings_file),
            log,
            Arc::new(FakeLauncher),
            Arc::new(FixedRuntimes(runtimes)),
            focus,
        );
        let server = Arc::new(InstanceServer::new(
            manager,
            SettingsStore::new(&paths.settings_file),
            "1.2.3",
        ));
        Harness {
            _dir: dir,
            server,
            _store: store,
        }
    }

    fn sample_runtime() -> BrowserRuntime {
        BrowserRuntime {
            id: Uuid::new_v4().to_string(),
            name: "Google Chrome".to_string(),
            version: "126.0.6478.127".to_string(),
            architecture: "arm64".to_string(),
            executable_path: PathBuf::from("/nonexistent/ytray-test/browser"),
            source: RuntimeSource::System,
            kind: BrowserKind::Chrome,
        }
    }

    fn sample_instance(
        id: &str,
        status: InstanceStatus,
        badge: &str,
        started_at: &str,
    ) -> BrowserInstance {
        let mut instance = BrowserInstance::sample(id);
        instance.status = status;
        instance.identity_badge = badge.to_string();
        instance.started_at = Some(started_at.to_string());
        instance
    }

    fn uuid() -> String {
        Uuid::new_v4().to_string().to_uppercase()
    }

    // ---------------------------------------------------------------------
    // Requests
    // ---------------------------------------------------------------------

    fn build_request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Request {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder
            .body(Body::from(body.to_string()))
            .expect("a request")
    }

    fn post(body: &Value) -> Request {
        build_request(
            "POST",
            "/mcp",
            &[("host", HOST), ("content-type", "application/json")],
            &body.to_string(),
        )
    }

    async fn body_of(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        String::from_utf8(bytes.to_vec()).expect("text")
    }

    async fn call(server: &Arc<InstanceServer>, request: Request) -> (StatusCode, String) {
        let response = server.clone().handle(request).await;
        let status = response.status();
        let body = body_of(response).await;
        (status, body)
    }

    /// A tool call that goes through the HTTP layer.
    async fn http_tool(server: &Arc<InstanceServer>, name: &str, arguments: Value) -> Value {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        });
        let (status, text) = call(server, post(&body)).await;
        assert_eq!(status, StatusCode::OK, "the body was {text}");
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        answer["result"].clone()
    }

    /// A tool call that goes straight to the tool layer.
    async fn tool(server: &Arc<InstanceServer>, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        server.clone().call_tool(&params).await
    }

    fn message_of(envelope: &Value) -> String {
        envelope["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// The modern metadata of a request.
    fn modern_meta() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": super::super::MODERN_VERSION,
            "io.modelcontextprotocol/clientCapabilities": {},
        })
    }

    /// A modern request.
    fn modern_request(method: &str, params: Value, extra: &[(&str, &str)]) -> Request {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": method,
            "params": params,
        });
        let mut headers = vec![
            ("host", HOST),
            ("content-type", "application/json"),
            ("mcp-protocol-version", super::super::MODERN_VERSION),
            ("mcp-method", method),
        ];
        for (name, value) in extra {
            // A later header replaces the one the helper sets.
            headers.retain(|(set, _)| !set.eq_ignore_ascii_case(name));
            headers.push((name, value));
        }
        build_request("POST", "/mcp", &headers, &body.to_string())
    }

    // ---------------------------------------------------------------------
    // The HTTP layer
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn a_get_request_is_not_found() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request("GET", "/mcp", &[("host", HOST)], "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"MCP endpoint not found"}}"#
        );
    }

    #[tokio::test]
    async fn another_path_is_not_found() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/other",
                &[("host", HOST), ("content-type", "application/json")],
                "{}",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"MCP endpoint not found"}}"#
        );
    }

    #[tokio::test]
    async fn a_request_without_a_host_is_forbidden() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("content-type", "application/json")],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Forbidden host or origin"}}"#
        );
    }

    #[tokio::test]
    async fn a_request_from_another_host_is_forbidden() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", "evil.example:19222"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Forbidden host or origin"}}"#
        );
    }

    #[tokio::test]
    async fn the_loopback_host_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("host", HOST), ("content-type", "application/json")],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_localhost_host_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", "localhost:19222"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_host_is_compared_in_lower_case() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", "LOCALHOST:19222"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_request_without_an_origin_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("host", HOST), ("content-type", "application/json")],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_loopback_origin_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("origin", "http://127.0.0.1:19222"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_localhost_origin_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("origin", "http://localhost:19222"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn another_origin_is_forbidden() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("origin", "http://evil.com"),
                    ("content-type", "application/json"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Forbidden host or origin"}}"#
        );
    }

    #[tokio::test]
    async fn another_content_type_is_unsupported() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("host", HOST), ("content-type", "text/plain")],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Content-Type must be application/json"}}"#
        );
    }

    #[tokio::test]
    async fn a_content_type_with_a_charset_is_allowed() {
        let harness = harness();
        let (status, _) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("content-type", "application/json; charset=utf-8"),
                ],
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_body_that_is_not_json_is_a_parse_error() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("host", HOST), ("content-type", "application/json")],
                "not json",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#
        );
    }

    #[tokio::test]
    async fn a_body_that_is_not_an_object_is_a_parse_error() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[("host", HOST), ("content-type", "application/json")],
                "[1, 2, 3]",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#
        );
    }

    #[tokio::test]
    async fn another_protocol_version_is_an_invalid_request() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            post(&json!({"jsonrpc": "1.0", "id": 4, "method": "ping"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32600,"message":"Invalid Request"}}"#
        );
    }

    #[tokio::test]
    async fn a_request_without_a_method_is_an_invalid_request() {
        let harness = harness();
        let (status, body) = call(&harness.server, post(&json!({"jsonrpc": "2.0", "id": 5}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32600,"message":"Invalid Request"}}"#
        );
    }

    #[tokio::test]
    async fn a_request_without_an_id_is_accepted_without_a_body() {
        let harness = harness();
        let (status, body) = call(
            &harness.server,
            post(&json!({"jsonrpc": "2.0", "method": "ping"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(body.is_empty(), "the body was {body}");
    }

    // ---------------------------------------------------------------------
    // The methods
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn initialize_answers_the_requested_legacy_version() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"]["protocolVersion"], json!("2025-06-18"));
        assert_eq!(
            answer["result"]["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        assert_eq!(
            answer["result"]["serverInfo"],
            json!({"name": "ytray", "version": "1.2.3"})
        );
        assert_eq!(
            answer["result"]["instructions"],
            json!("Use YTray tools to open and manage local isolated browser instances.")
        );
    }

    #[tokio::test]
    async fn initialize_answers_the_newest_legacy_version_for_an_unknown_one() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "1999-01-01"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"]["protocolVersion"], json!("2025-11-25"));
    }

    #[tokio::test]
    async fn server_discover_answers_the_contract() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        let result = &answer["result"];
        assert_eq!(result["resultType"], json!("complete"));
        assert_eq!(
            result["supportedVersions"],
            json!(["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"])
        );
        assert_eq!(result["ttlMs"], json!(3_600_000));
        assert_eq!(result["cacheScope"], json!("public"));
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"],
            json!({"name": "ytray", "version": "1.2.3"})
        );
        assert_eq!(
            result["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        assert_eq!(
            result["instructions"],
            json!("Use YTray tools to open and manage local isolated browser instances.")
        );
    }

    #[tokio::test]
    async fn ping_answers_an_empty_object() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_answers_the_five_tools() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"]["tools"], crate::mcp::tools());
        assert!(answer["result"].get("ttlMs").is_none());
        assert!(answer["result"].get("cacheScope").is_none());
    }

    #[tokio::test]
    async fn tools_list_of_a_modern_request_carries_the_cache_fields() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            modern_request("tools/list", json!({"_meta": modern_meta()}), &[]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"]["tools"], crate::mcp::tools());
        assert_eq!(answer["result"]["resultType"], json!("complete"));
        assert_eq!(answer["result"]["ttlMs"], json!(3_600_000));
        assert_eq!(answer["result"]["cacheScope"], json!("public"));
        assert_eq!(
            answer["result"]["_meta"]["io.modelcontextprotocol/serverInfo"],
            json!({"name": "ytray", "version": "1.2.3"})
        );
    }

    #[tokio::test]
    async fn an_unknown_method_of_a_legacy_request_is_answered_with_two_hundred() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            post(&json!({"jsonrpc": "2.0", "id": 1, "method": "nope"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32601));
        assert_eq!(answer["error"]["message"], json!("Method not found"));
    }

    #[tokio::test]
    async fn an_unknown_method_of_a_modern_request_is_not_found() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            modern_request("nope", json!({"_meta": modern_meta()}), &[]),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32601));
        assert_eq!(answer["error"]["message"], json!("Method not found"));
    }

    // ---------------------------------------------------------------------
    // The modern protocol
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn a_modern_request_with_mismatched_versions_is_refused() {
        let harness = harness();
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {"_meta": modern_meta()},
        });
        let (status, text) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("content-type", "application/json"),
                    ("mcp-protocol-version", "2025-11-25"),
                    ("mcp-method", "tools/list"),
                ],
                &body.to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32020));
        assert_eq!(
            answer["error"]["message"],
            json!("MCP request headers do not match the body")
        );
    }

    #[tokio::test]
    async fn a_modern_request_with_an_unsupported_version_is_refused() {
        let harness = harness();
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2025-06-18",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {"_meta": meta},
        });
        let (status, text) = call(
            &harness.server,
            build_request(
                "POST",
                "/mcp",
                &[
                    ("host", HOST),
                    ("content-type", "application/json"),
                    ("mcp-protocol-version", "2025-06-18"),
                    ("mcp-method", "tools/list"),
                ],
                &body.to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32022));
        assert_eq!(
            answer["error"]["message"],
            json!("Unsupported protocol version")
        );
        assert_eq!(
            answer["error"]["data"]["supported"],
            json!(["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"])
        );
        assert_eq!(answer["error"]["data"]["requested"], json!("2025-06-18"));
    }

    #[tokio::test]
    async fn a_modern_request_without_client_capabilities_is_refused() {
        let harness = harness();
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": super::super::MODERN_VERSION,
        });
        let (status, text) = call(
            &harness.server,
            modern_request("tools/list", json!({"_meta": meta}), &[]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32602));
        assert_eq!(
            answer["error"]["message"],
            json!("Modern MCP requests require clientCapabilities metadata")
        );
    }

    #[tokio::test]
    async fn a_modern_request_with_a_wrong_method_header_is_refused() {
        let harness = harness();
        let (status, text) = call(
            &harness.server,
            modern_request(
                "tools/list",
                json!({"_meta": modern_meta()}),
                &[("mcp-method", "tools/call")],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32020));
        assert_eq!(
            answer["error"]["message"],
            json!("Mcp-Method header does not match the body")
        );
    }

    #[tokio::test]
    async fn a_modern_tool_call_with_a_wrong_name_header_is_refused() {
        let harness = harness();
        let params = json!({
            "name": "list_browser_runtimes",
            "_meta": modern_meta(),
        });
        let (status, text) = call(
            &harness.server,
            modern_request(
                "tools/call",
                params,
                &[("mcp-name", "stop_browser_instance")],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["error"]["code"], json!(-32020));
        assert_eq!(
            answer["error"]["message"],
            json!("Mcp-Name header does not match the tool name")
        );
    }

    #[tokio::test]
    async fn a_well_formed_modern_tool_call_is_answered() {
        let harness = harness();
        let params = json!({
            "name": "list_browser_runtimes",
            "_meta": modern_meta(),
        });
        let (status, text) = call(
            &harness.server,
            modern_request(
                "tools/call",
                params,
                &[("mcp-name", "list_browser_runtimes")],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: Value = serde_json::from_str(&text).expect("an answer");
        assert_eq!(answer["result"]["isError"], json!(false));
        assert_eq!(
            answer["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            json!("ytray")
        );
    }

    // ---------------------------------------------------------------------
    // The tools
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn list_browser_runtimes_answers_the_contract() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "list_browser_runtimes", json!({})).await;
        assert_eq!(envelope["isError"], json!(false));
        let runtimes = &envelope["structuredContent"]["runtimes"];
        assert_eq!(runtimes.as_array().expect("runtimes").len(), 1);
        assert_eq!(runtimes[0]["name"], json!("Google Chrome"));
        assert_eq!(runtimes[0]["version"], json!("126.0.6478.127"));
        assert_eq!(runtimes[0]["kind"], json!("chrome"));
        assert_eq!(runtimes[0]["source"], json!("system"));
        assert_eq!(runtimes[0]["default"], json!(false));
        assert!(runtimes[0].get("id").is_some());
    }

    #[test]
    fn the_kind_of_a_runtime_is_spelled_the_way_macos_spells_it() {
        assert_eq!(kind_word(BrowserKind::Chrome), "chrome");
        assert_eq!(kind_word(BrowserKind::ChromeBeta), "chromeBeta");
        assert_eq!(kind_word(BrowserKind::Chromium), "chromium");
        assert_eq!(kind_word(BrowserKind::Edge), "edge");
        assert_eq!(kind_word(BrowserKind::ChromeForTesting), "chromeForTesting");
    }

    #[test]
    fn the_source_of_a_runtime_is_spelled_the_way_macos_spells_it() {
        assert_eq!(source_word(RuntimeSource::System), "system");
        assert_eq!(source_word(RuntimeSource::Managed), "managed");
        assert_eq!(source_word(RuntimeSource::Custom), "local");
    }

    #[tokio::test]
    async fn the_default_runtime_is_the_one_of_the_settings() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let runtime = sample_runtime();
        let settings = LaunchSettings {
            default_runtime_id: Uuid::parse_str(&runtime.id).ok(),
            ..LaunchSettings::default()
        };
        SettingsStore::new(&paths.settings_file)
            .save(&settings)
            .expect("the settings file");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        let log = Arc::new(DiagnosticLog::new(paths.logs_dir.clone()));
        let manager = InstanceManager::with_dependencies(
            paths.clone(),
            store,
            SettingsStore::new(&paths.settings_file),
            log,
            Arc::new(FakeLauncher),
            Arc::new(FixedRuntimes(vec![runtime.clone()])),
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let server = Arc::new(InstanceServer::new(
            manager,
            SettingsStore::new(&paths.settings_file),
            "1.2.3",
        ));
        let envelope = http_tool(&server, "list_browser_runtimes", json!({})).await;
        assert_eq!(
            envelope["structuredContent"]["runtimes"][0]["default"],
            json!(true)
        );
    }

    #[tokio::test]
    async fn the_default_runtime_is_found_whatever_the_case_of_its_id() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let mut runtime = sample_runtime();
        runtime.id = runtime.id.to_uppercase();
        let settings = LaunchSettings {
            default_runtime_id: Uuid::parse_str(&runtime.id).ok(),
            ..LaunchSettings::default()
        };
        SettingsStore::new(&paths.settings_file)
            .save(&settings)
            .expect("the settings file");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        let log = Arc::new(DiagnosticLog::new(paths.logs_dir.clone()));
        let manager = InstanceManager::with_dependencies(
            paths.clone(),
            store,
            SettingsStore::new(&paths.settings_file),
            log,
            Arc::new(FakeLauncher),
            Arc::new(FixedRuntimes(vec![runtime.clone()])),
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let server = Arc::new(InstanceServer::new(
            manager,
            SettingsStore::new(&paths.settings_file),
            "1.2.3",
        ));
        let envelope = http_tool(&server, "list_browser_runtimes", json!({})).await;
        assert_eq!(
            envelope["structuredContent"]["runtimes"][0]["default"],
            json!(true)
        );
    }

    #[tokio::test]
    async fn list_browser_instances_answers_the_running_instances() {
        let running = sample_instance(
            &uuid(),
            InstanceStatus::Running,
            "A",
            "2026-12-11T10:00:00Z",
        );
        let stopped = sample_instance(
            &uuid(),
            InstanceStatus::Stopped,
            "B",
            "2026-12-11T11:00:00Z",
        );
        let harness = harness_with(
            vec![sample_runtime()],
            vec![running, stopped],
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let envelope = http_tool(&harness.server, "list_browser_instances", json!({})).await;
        let instances = envelope["structuredContent"]["instances"]
            .as_array()
            .expect("instances");
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0]["status"], json!("running"));
    }

    #[tokio::test]
    async fn list_browser_instances_answers_the_history_when_it_is_asked_for() {
        let running = sample_instance(
            &uuid(),
            InstanceStatus::Running,
            "A",
            "2026-12-11T10:00:00Z",
        );
        let stopped = sample_instance(
            &uuid(),
            InstanceStatus::Stopped,
            "B",
            "2026-12-11T11:00:00Z",
        );
        let harness = harness_with(
            vec![sample_runtime()],
            vec![running, stopped],
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let envelope = http_tool(
            &harness.server,
            "list_browser_instances",
            json!({"include_history": true}),
        )
        .await;
        let instances = envelope["structuredContent"]["instances"]
            .as_array()
            .expect("instances");
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0]["status"], json!("running"));
        assert_eq!(instances[1]["status"], json!("stopped"));
    }

    #[tokio::test]
    async fn the_instance_json_carries_exactly_the_keys_of_the_contract() {
        let _harness = harness();
        let instance = sample_instance(
            &uuid(),
            InstanceStatus::Running,
            "A",
            "2026-12-11T10:00:00Z",
        );
        let value = InstanceServer::instance_json(&instance);
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "debug_port",
                "dock_badge",
                "id",
                "name",
                "page_title",
                "page_url",
                "pid",
                "runtime",
                "runtime_id",
                "start_url",
                "started_at",
                "status",
            ]
        );
    }

    #[tokio::test]
    async fn the_status_of_an_instance_is_lower_case() {
        let _harness = harness();
        for (status, word) in [
            (InstanceStatus::Running, "running"),
            (InstanceStatus::Stopped, "stopped"),
            (InstanceStatus::Failed, "failed"),
        ] {
            let instance = sample_instance(&uuid(), status, "A", "2026-12-11T10:00:00Z");
            let value = InstanceServer::instance_json(&instance);
            assert_eq!(value["status"], json!(word));
        }
    }

    #[tokio::test]
    async fn the_dock_badge_is_the_identity_badge() {
        let _harness = harness();
        let mut instance = sample_instance(
            &uuid(),
            InstanceStatus::Running,
            "AA",
            "2026-12-11T10:00:00Z",
        );
        let value = InstanceServer::instance_json(&instance);
        assert_eq!(value["dock_badge"], json!("AA"));
        instance.identity_badge = String::new();
        let value = InstanceServer::instance_json(&instance);
        assert_eq!(value["dock_badge"], Value::Null);
    }

    #[test]
    fn the_running_instances_come_first_and_the_newest_comes_first() {
        let instances = vec![
            sample_instance("a", InstanceStatus::Stopped, "A", "2026-12-11T10:00:00Z"),
            sample_instance("b", InstanceStatus::Running, "B", "2026-12-11T09:00:00Z"),
            sample_instance("c", InstanceStatus::Stopped, "C", "2026-12-11T12:00:00Z"),
            sample_instance("d", InstanceStatus::Running, "D", "2026-12-11T11:00:00Z"),
        ];
        let sorted = InstanceServer::sort_instances(instances);
        let ids: Vec<&str> = sorted.iter().map(|instance| instance.id.as_str()).collect();
        assert_eq!(ids, vec!["d", "b", "c", "a"]);
    }

    #[tokio::test]
    async fn an_unexpected_argument_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "list_browser_instances",
            json!({"history": true}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "unexpected argument: history");
    }

    #[tokio::test]
    async fn a_boolean_argument_that_is_not_a_boolean_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "list_browser_instances",
            json!({"include_history": "yes"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "include_history must be a boolean");
    }

    #[tokio::test]
    async fn an_unknown_tool_is_refused() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "nope", json!({})).await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "Unknown tool: nope");
    }

    #[tokio::test]
    async fn a_call_without_a_tool_name_is_refused() {
        let harness = harness();
        let envelope = harness
            .server
            .clone()
            .call_tool(&json!({"arguments": {}}))
            .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "params and tool name are required");
    }

    #[tokio::test]
    async fn arguments_that_are_not_an_object_are_refused() {
        let harness = harness();
        let envelope =
            server_call_with_arguments(&harness.server, "list_browser_runtimes", json!([])).await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "arguments must be an object");
    }

    async fn server_call_with_arguments(
        server: &Arc<InstanceServer>,
        name: &str,
        arguments: Value,
    ) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        server.clone().call_tool(&params).await
    }

    #[tokio::test]
    async fn an_instance_id_cannot_be_combined_with_new_instance_options() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "open_browser_instance",
            json!({"instance_id": uuid(), "url": "https://example.com"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(
            message_of(&envelope),
            "instance_id cannot be combined with new-instance options"
        );
    }

    #[tokio::test]
    async fn an_instance_id_that_is_not_an_id_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "open_browser_instance",
            json!({"instance_id": "not-a-uuid"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "instance_id is not a valid id");
    }

    #[tokio::test]
    async fn a_url_that_is_not_allowed_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "open_browser_instance",
            json!({"url": "file:///etc/passwd"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(
            message_of(&envelope),
            "url must use http, https, chrome, or about"
        );
    }

    #[tokio::test]
    async fn a_use_proxy_that_is_not_a_boolean_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "open_browser_instance",
            json!({"use_proxy": 1}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "use_proxy must be a boolean");
    }

    #[tokio::test]
    async fn a_runtime_id_that_is_not_an_id_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "open_browser_instance",
            json!({"runtime_id": "not-a-uuid"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "runtime_id is not a valid id");
    }

    #[tokio::test]
    async fn an_open_instance_answers_the_launch_status() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "open_browser_instance", json!({})).await;
        assert_eq!(envelope["isError"], json!(false));
        let content = &envelope["structuredContent"];
        assert_eq!(content["launch_status"], json!("starting"));
        assert_eq!(content["status"], json!("running"));
        assert!(content.get("id").is_some());
    }

    #[tokio::test]
    async fn a_focus_without_an_instance_id_is_refused() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "focus_browser_instance", json!({})).await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "instance_id is required");
    }

    #[tokio::test]
    async fn a_focus_with_an_instance_id_that_is_not_an_id_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "focus_browser_instance",
            json!({"instance_id": "not-a-uuid"}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "instance_id is not a valid id");
    }

    #[tokio::test]
    async fn a_focus_of_an_instance_that_does_not_run_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "focus_browser_instance",
            json!({"instance_id": uuid()}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(
            message_of(&envelope),
            "running browser instance was not found"
        );
    }

    #[tokio::test]
    async fn a_focus_of_a_running_instance_answers_that_it_is_focused() {
        let id = uuid();
        let instance = sample_instance(&id, InstanceStatus::Running, "A", "2026-12-11T10:00:00Z");
        let harness = harness_with(
            vec![sample_runtime()],
            vec![instance],
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let envelope = http_tool(
            &harness.server,
            "focus_browser_instance",
            json!({"instance_id": id}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(false));
        assert_eq!(
            envelope["structuredContent"],
            json!({"instance_id": id, "status": "focused"})
        );
    }

    #[tokio::test]
    async fn a_focus_that_the_manager_refuses_is_a_tool_error() {
        let id = uuid();
        let instance = sample_instance(&id, InstanceStatus::Running, "A", "2026-12-11T10:00:00Z");
        let harness = harness_with(
            vec![sample_runtime()],
            vec![instance],
            Arc::new(|_: &BrowserInstance| Err(anyhow::anyhow!("the window could not be raised"))),
        );
        let envelope = http_tool(
            &harness.server,
            "focus_browser_instance",
            json!({"instance_id": id}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "the window could not be raised");
        assert!(envelope.get("structuredContent").is_none());
    }

    #[tokio::test]
    async fn a_stop_without_an_instance_id_is_refused() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "stop_browser_instance", json!({})).await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(message_of(&envelope), "instance_id is required");
    }

    #[tokio::test]
    async fn a_stop_of_an_instance_that_does_not_run_is_refused() {
        let harness = harness();
        let envelope = http_tool(
            &harness.server,
            "stop_browser_instance",
            json!({"instance_id": uuid()}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(true));
        assert_eq!(
            message_of(&envelope),
            "running browser instance was not found"
        );
    }

    #[tokio::test]
    async fn a_stop_of_a_running_instance_answers_that_it_is_stopping() {
        let id = uuid();
        let instance = sample_instance(&id, InstanceStatus::Running, "A", "2026-12-11T10:00:00Z");
        let harness = harness_with(
            vec![sample_runtime()],
            vec![instance],
            Arc::new(|_: &BrowserInstance| Ok(())),
        );
        let envelope = http_tool(
            &harness.server,
            "stop_browser_instance",
            json!({"instance_id": id}),
        )
        .await;
        assert_eq!(envelope["isError"], json!(false));
        assert_eq!(
            envelope["structuredContent"],
            json!({"instance_id": id, "status": "stopping"})
        );
    }

    #[tokio::test]
    async fn the_success_envelope_carries_the_value_twice() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "list_browser_runtimes", json!({})).await;
        assert_eq!(envelope["resultType"], json!("complete"));
        assert_eq!(envelope["isError"], json!(false));
        let text = envelope["content"][0]["text"].as_str().expect("text");
        let value: Value = serde_json::from_str(text).expect("a value");
        assert_eq!(value, envelope["structuredContent"]);
    }

    #[tokio::test]
    async fn the_failure_envelope_carries_no_structured_content() {
        let harness = harness();
        let envelope = http_tool(&harness.server, "nope", json!({})).await;
        assert_eq!(envelope["resultType"], json!("complete"));
        assert_eq!(envelope["isError"], json!(true));
        assert!(envelope.get("structuredContent").is_none());
    }

    #[tokio::test]
    async fn the_tool_layer_answers_the_same_as_the_http_layer() {
        let harness = harness();
        let envelope = tool(&harness.server, "list_browser_runtimes", json!({})).await;
        assert_eq!(envelope["isError"], json!(false));
        assert!(!envelope["structuredContent"]["runtimes"]
            .as_array()
            .expect("runtimes")
            .is_empty());
    }

    // ---------------------------------------------------------------------
    // The router
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn the_router_answers_the_endpoint() {
        let harness = harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a listener");
        let address = listener.local_addr().expect("an address");
        let server = harness.server.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, server.router()).await;
        });
        let answer = raw_request(
            &address.to_string(),
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:19222\r\nContent-Type: application/json\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}",
        )
        .await;
        task.abort();
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(
            answer.ends_with(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn the_router_answers_another_path_with_the_json_of_the_contract() {
        let harness = harness();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a listener");
        let address = listener.local_addr().expect("an address");
        let server = harness.server.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, server.router()).await;
        });
        let answer = raw_request(
            &address.to_string(),
            "POST /other HTTP/1.1\r\nHost: 127.0.0.1:19222\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        task.abort();
        assert!(answer.starts_with("HTTP/1.1 404 Not Found"), "{answer}");
        assert!(
            answer.ends_with(
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32601,"message":"MCP endpoint not found"}}"#
            ),
            "{answer}"
        );
    }

    /// Send a raw HTTP request and read the whole answer.
    async fn raw_request(address: &str, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("a connection");
        stream.write_all(request.as_bytes()).await.expect("a write");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.expect("a read");
        answer
    }
}

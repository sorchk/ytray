//! Supervising the two MCP endpoints of the application.
//!
//! The desktop shell starts two MCP endpoints when the application comes up
//! and stops them when it goes down: the instance endpoint
//! (`crate::mcp::instance_server::InstanceServer`) and the page endpoint
//! (`crate::mcp::page_server::PageMcpServer`). Their lifetime is managed
//! here, so that it can be tested on the machine without a desktop shell.

use anyhow::Context;
use std::sync::{Arc, Mutex};

use crate::mcp::instance_server::InstanceServer;
use crate::mcp::page_server::PageMcpServer;

/// What the MCP endpoints are doing right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct McpStatus {
    /// The port the instance endpoint listens on, `None` while it is stopped.
    pub instance_port: Option<u16>,
    /// The port the page endpoint listens on, `None` while it is stopped.
    pub page_port: Option<u16>,
}

/// Starts and stops the MCP endpoints of the application.
pub struct McpSupervisor {
    instance: Mutex<Option<InstanceEndpoint>>,
    page: Mutex<Option<PageEndpoint>>,
}

/// The running instance endpoint.
struct InstanceEndpoint {
    port: u16,
    task: tokio::task::JoinHandle<()>,
}

/// The running page endpoint.
///
/// The page endpoint owns the task that serves it, so the supervisor only
/// keeps the server it has to stop.
struct PageEndpoint {
    port: u16,
    server: Arc<PageMcpServer>,
}

impl McpSupervisor {
    /// Build a supervisor with both endpoints stopped.
    pub fn new() -> Self {
        Self {
            instance: Mutex::new(None),
            page: Mutex::new(None),
        }
    }

    /// Start the instance endpoint.
    ///
    /// The port `0` asks the operating system for a free one; the port the
    /// endpoint listens on is the one the call hands back.
    ///
    /// Starting an endpoint that already runs is an error, and a port that
    /// cannot be bound leaves the state of the supervisor as it was.
    pub async fn start_instance_endpoint(
        &self,
        server: Arc<InstanceServer>,
        port: u16,
    ) -> anyhow::Result<u16> {
        if self.instance_is_running() {
            return Err(anyhow::anyhow!(
                "the MCP instance endpoint is already running"
            ));
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
        let bound = listener
            .local_addr()
            .context("cannot read the address of the listener")?
            .port();
        let router = server.router();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let endpoint = InstanceEndpoint { port: bound, task };
        {
            let mut running = self
                .instance
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if running.is_some() {
                // Another start won the race: the endpoint of this call is
                // dropped, so that only one of them listens.
                drop(running);
                endpoint.task.abort();
                return Err(anyhow::anyhow!(
                    "the MCP instance endpoint is already running"
                ));
            }
            *running = Some(endpoint);
        }
        Ok(bound)
    }

    /// Stop the instance endpoint.
    ///
    /// Stopping an endpoint that does not run succeeds.
    pub async fn stop_instance_endpoint(&self) -> anyhow::Result<()> {
        let endpoint = {
            let mut running = self
                .instance
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            running.take()
        };
        if let Some(endpoint) = endpoint {
            endpoint.task.abort();
            let _ = endpoint.task.await;
        }
        Ok(())
    }

    /// Start the page endpoint.
    ///
    /// The endpoint binds the port it was built with and hands it back; the
    /// port `0` is the one that asks the operating system for a free port.
    ///
    /// Starting an endpoint that already runs is an error.
    pub async fn start_page_endpoint(&self, server: Arc<PageMcpServer>) -> anyhow::Result<u16> {
        if self.page_is_running() {
            return Err(anyhow::anyhow!("the MCP page endpoint is already running"));
        }
        let port = server.clone().start().await?;
        let endpoint = PageEndpoint {
            port,
            server: server.clone(),
        };
        let raced = {
            let mut running = self.page.lock().unwrap_or_else(|error| error.into_inner());
            if running.is_some() {
                true
            } else {
                *running = Some(endpoint);
                false
            }
        };
        if raced {
            // Another start won the race: the endpoint of this call is
            // stopped, so that only one of them listens.
            let _ = server.stop().await;
            return Err(anyhow::anyhow!("the MCP page endpoint is already running"));
        }
        Ok(port)
    }

    /// Stop the page endpoint.
    ///
    /// Stopping an endpoint that does not run succeeds.
    pub async fn stop_page_endpoint(&self) -> anyhow::Result<()> {
        let endpoint = {
            let mut running = self.page.lock().unwrap_or_else(|error| error.into_inner());
            running.take()
        };
        match endpoint {
            Some(endpoint) => endpoint.server.stop().await,
            None => Ok(()),
        }
    }

    /// What the endpoints are doing right now.
    pub fn status(&self) -> McpStatus {
        let instance = self
            .instance
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let page = self.page.lock().unwrap_or_else(|error| error.into_inner());
        McpStatus {
            instance_port: instance.as_ref().map(|endpoint| endpoint.port),
            page_port: page.as_ref().map(|endpoint| endpoint.port),
        }
    }

    /// Whether the instance endpoint runs.
    fn instance_is_running(&self) -> bool {
        let running = self
            .instance
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        running.is_some()
    }

    /// Whether the page endpoint runs.
    fn page_is_running(&self) -> bool {
        let running = self.page.lock().unwrap_or_else(|error| error.into_inner());
        running.is_some()
    }
}

impl Default for McpSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for McpSupervisor {
    /// Leave no endpoint behind.
    ///
    /// The task of the instance endpoint is aborted, and the page endpoint is
    /// stopped by a task of the runtime that is running: a `Drop` cannot
    /// wait, and the page endpoint owns the task that serves it.
    fn drop(&mut self) {
        let instance = {
            let mut running = self
                .instance
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            running.take()
        };
        if let Some(instance) = instance {
            instance.task.abort();
        }
        let page = {
            let mut running = self.page.lock().unwrap_or_else(|error| error.into_inner());
            running.take()
        };
        if let Some(page) = page {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = page.server.stop().await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DiagnosticLog;
    use crate::instances::InstanceStore;
    use crate::manager::InstanceManager;
    use crate::paths::AppPaths;
    use crate::settings::{LaunchSettings, SettingsStore};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The host the instance endpoint accepts.
    ///
    /// The endpoint only answers requests that carry its own host, and its
    /// own host is the one of the production port; the tests let the
    /// operating system choose the port, so the header keeps the name of the
    /// endpoint and the port of the production configuration.
    const INSTANCE_HOST: &str = "127.0.0.1:19222";

    // ---------------------------------------------------------------------
    // Harness
    // ---------------------------------------------------------------------

    struct Harness {
        _dir: tempfile::TempDir,
        paths: AppPaths,
        server: Arc<InstanceServer>,
        store: Arc<InstanceStore>,
        log: Arc<DiagnosticLog>,
    }

    fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let settings = SettingsStore::new(&paths.settings_file);
        settings
            .save(&LaunchSettings::default())
            .expect("the settings file");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        let log = Arc::new(DiagnosticLog::new(paths.logs_dir.clone()));
        let manager =
            InstanceManager::new(paths.clone(), store.clone(), settings.clone(), log.clone());
        let server = Arc::new(InstanceServer::new(manager, settings, "1.2.3"));
        Harness {
            _dir: dir,
            paths,
            server,
            store,
            log,
        }
    }

    /// The page endpoint of the harness, on a free port.
    fn page_server(harness: &Harness) -> Arc<PageMcpServer> {
        Arc::new(
            PageMcpServer::new(
                harness.store.clone(),
                harness.paths.token_file.clone(),
                harness.log.clone(),
            )
            .with_port(0),
        )
    }

    // ---------------------------------------------------------------------
    // Requests
    // ---------------------------------------------------------------------

    /// Send one JSON-RPC request over a plain HTTP/1.1 connection.
    ///
    /// The answer is the status code and the whole answer of the server.
    /// The extra headers are written as they are, so a request can carry the
    /// bearer token of the page endpoint.
    async fn post(port: u16, host: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("a connection");
        let mut request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: {host}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the request");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.expect("the answer");
        let text = String::from_utf8_lossy(&answer).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_default();
        (status, text)
    }

    // ---------------------------------------------------------------------
    // The supervisor
    // ---------------------------------------------------------------------

    #[test]
    fn the_status_of_a_new_supervisor_is_empty() {
        let supervisor = McpSupervisor::new();
        let status = supervisor.status();
        assert_eq!(status.instance_port, None);
        assert_eq!(status.page_port, None);
    }

    #[tokio::test]
    async fn starting_the_instance_endpoint_reports_its_port() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect("the endpoint");
        assert_ne!(port, 0);
        assert_eq!(supervisor.status().instance_port, Some(port));
        assert_eq!(supervisor.status().page_port, None);
    }

    #[tokio::test]
    async fn the_instance_endpoint_answers_a_request() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect("the endpoint");
        let (status, body) = post(
            port,
            INSTANCE_HOST,
            &[],
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .await;
        assert_eq!(status, 200, "the answer was {body}");
        assert!(
            body.contains("list_browser_runtimes"),
            "the answer was {body}"
        );
    }

    #[tokio::test]
    async fn stopping_the_instance_endpoint_clears_the_port() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect("the endpoint");
        supervisor.stop_instance_endpoint().await.expect("the stop");
        assert_eq!(supervisor.status().instance_port, None);
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err(),
            "the port {port} still answers"
        );
    }

    #[tokio::test]
    async fn starting_the_instance_endpoint_twice_is_an_error() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect("the endpoint");
        let error = supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect_err("the second start");
        assert!(
            error.to_string().contains("already running"),
            "the error was {error}"
        );
        assert_eq!(supervisor.status().instance_port, Some(port));
    }

    #[tokio::test]
    async fn stopping_the_instance_endpoint_twice_succeeds() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        supervisor
            .start_instance_endpoint(harness.server.clone(), 0)
            .await
            .expect("the endpoint");
        supervisor
            .stop_instance_endpoint()
            .await
            .expect("the first stop");
        supervisor
            .stop_instance_endpoint()
            .await
            .expect("the second stop");
        assert_eq!(supervisor.status().instance_port, None);
    }

    #[tokio::test]
    async fn a_taken_port_leaves_the_state_untouched() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a listener");
        let port = listener.local_addr().expect("an address").port();
        let error = supervisor
            .start_instance_endpoint(harness.server.clone(), port)
            .await
            .expect_err("the start");
        assert!(
            error.to_string().contains("cannot listen on 127.0.0.1"),
            "the error was {error}"
        );
        assert_eq!(supervisor.status().instance_port, None);
    }

    #[tokio::test]
    async fn the_page_endpoint_starts_and_stops() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_page_endpoint(page_server(&harness))
            .await
            .expect("the endpoint");
        assert_ne!(port, 0);
        assert_eq!(supervisor.status().page_port, Some(port));
        assert_eq!(supervisor.status().instance_port, None);
        let error = supervisor
            .start_page_endpoint(page_server(&harness))
            .await
            .expect_err("the second start");
        assert!(
            error.to_string().contains("already running"),
            "the error was {error}"
        );
        assert_eq!(supervisor.status().page_port, Some(port));
        supervisor
            .stop_page_endpoint()
            .await
            .expect("the first stop");
        assert_eq!(supervisor.status().page_port, None);
        supervisor
            .stop_page_endpoint()
            .await
            .expect("the second stop");
        assert_eq!(supervisor.status().page_port, None);
    }

    #[tokio::test]
    async fn starting_the_page_endpoint_writes_the_token_file() {
        let harness = harness();
        let supervisor = McpSupervisor::new();
        let port = supervisor
            .start_page_endpoint(page_server(&harness))
            .await
            .expect("the endpoint");
        // The page endpoint reads the token file when it is asked for a
        // request that carries a bearer token, so the request carries one.
        let (status, _) = post(
            port,
            &format!("127.0.0.1:{port}"),
            &[("Authorization", "Bearer not-the-token")],
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .await;
        assert_eq!(status, 401, "the answer carried the right token");
        let metadata = std::fs::metadata(&harness.paths.token_file).expect("the token file");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn the_status_carries_the_ports_as_json() {
        let status = McpStatus {
            instance_port: Some(19_222),
            page_port: None,
        };
        let text = serde_json::to_string(&status).expect("the json");
        assert_eq!(text, r#"{"instance_port":19222,"page_port":null}"#);
    }
}

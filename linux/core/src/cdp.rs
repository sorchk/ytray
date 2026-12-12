//! Access to the Chrome DevTools Protocol of a running browser instance.
//!
//! The module is the Linux port of `darwin/Sources/YTray/ScreenshotService.swift`:
//! the debugging interface of the browser is reached over the loopback
//! interface, the pages are taken from the HTTP endpoint `/json/list`, and the
//! JavaScript is evaluated on the WebSocket of the chosen page.
//!
//! The transport path is the one of the macOS implementation: the page is
//! contacted through its own `webSocketDebuggerUrl`
//! (`ws://127.0.0.1:<port>/devtools/page/<target id>`), never through the
//! browser endpoint with `Target.getTargets` / `Target.attachToTarget`. The
//! macOS implementation never uses the browser level endpoint either, and the
//! three platforms have to agree on what a page evaluation does.
//!
//! The differences to the macOS implementation are documented on the items
//! that carry them: the HTTP timeout is 2 seconds instead of 0.8 seconds, and
//! the answer of the page is read with a WebSocket client instead of a hand
//! written frame reader.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

/// The loopback address every debugging interface of the browser listens on.
const DEBUG_HOST: &str = "127.0.0.1";

/// The id every command of a fresh page socket carries.
///
/// The socket is opened for a single command, so the first id is the only
/// one: the port keeps the behaviour of the macOS implementation, which opens
/// a socket per evaluation as well.
const COMMAND_ID: u64 = 1;

/// The hosts a page socket may name.
///
/// The macOS implementation refuses every socket that is not
/// `ws://127.0.0.1…` (`ScreenshotService.swift:348-350`). The port accepts the
/// IPv6 loopback as well, because a browser may report it; no other host is
/// this machine.
const LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "::1"];

/// The time the HTTP endpoints get to answer.
///
/// The macOS implementation waits 0.8 s; the ruling of the port gives both
/// endpoints 2 s here, because the slower machines of the desktop ports need
/// the margin.
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);

/// The time a page gets to answer a command.
const WEBSOCKET_TIMEOUT: Duration = Duration::from_secs(10);

/// The expression that asks a page whether it is the visible one.
///
/// The expression is the one of the macOS implementation, character for
/// character: it answers the title and the address of a visible page and the
/// empty string for a hidden one.
const VISIBILITY_EXPRESSION: &str =
    "document.visibilityState === 'visible' ? JSON.stringify({title: document.title, url: location.href}) : ''";

/// A target the browser reports in `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetInfo {
    /// The id of the target, `None` when the browser reports none.
    pub id: Option<String>,
    /// The kind of the target, for example `page` or `worker`.
    pub target_type: String,
    /// The title of the page.
    pub title: String,
    /// The address of the page.
    pub url: String,
    /// The WebSocket of the target, `None` when the target has none.
    pub web_socket_debugger_url: Option<String>,
}

/// A protocol error the browser reported.
///
/// The macOS implementation hands the message of the CDP error on unchanged
/// (`darwin/Sources/YTray/ScreenshotService.swift:107-110`): the message of
/// the browser is the wording of the failure, and only an error without a
/// message falls back to `CDP 返回错误`. The error carries the message, so
/// the caller can pick it up instead of parsing a text.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProtocolError {
    /// The message the browser sent, or `CDP 返回错误` when it sent none.
    pub message: String,
}

/// The bounds of a single request.
///
/// The product uses [`Timeouts::DEFAULT`]; the tests lower the bounds to reach
/// the timeout paths without waiting for the ruling timeouts.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    http: Duration,
    web_socket: Duration,
}

impl Timeouts {
    /// The bounds of the ruling.
    const DEFAULT: Self = Self {
        http: HTTP_TIMEOUT,
        web_socket: WEBSOCKET_TIMEOUT,
    };
}

/// Read the version of the browser behind `port`.
///
/// The whole answer of `/json/version` is handed back, member for member:
/// the macOS implementation passes the dictionary of the endpoint on
/// unchanged (`darwin/Sources/YTray/ScreenshotService.swift:81-83`), so every
/// key of a real Chromium — `User-Agent`, `V8-Version` and the rest — has to
/// survive the trip.
pub async fn browser_version(port: u16) -> Result<Value> {
    browser_version_with(port, Timeouts::DEFAULT).await
}

/// Read the targets of the browser behind `port`.
pub async fn list_targets(port: u16) -> Result<Vec<TargetInfo>> {
    list_targets_with(port, Timeouts::DEFAULT).await
}

/// Evaluate `expression` on the visible page behind `port` and hand the value
/// back.
pub async fn evaluate(port: u16, expression: &str) -> Result<Value> {
    evaluate_with(port, expression, Timeouts::DEFAULT, false).await
}

/// Evaluate `expression` on the visible page behind `port` and hand the whole
/// `result` object of the protocol back.
///
/// The caller sees the exception details of a JavaScript error this way, which
/// the value alone does not carry.
pub async fn evaluate_detailed(port: u16, expression: &str) -> Result<Value> {
    evaluate_detailed_with(port, expression, Timeouts::DEFAULT).await
}

/// [`browser_version`] with bounds the tests choose.
async fn browser_version_with(port: u16, timeouts: Timeouts) -> Result<Value> {
    check_port(port)?;
    let version = get_json(port, "/json/version", timeouts).await?;
    if !version.is_object() {
        bail!("浏览器调试端点 /json/version 的响应不是对象");
    }
    Ok(version)
}

/// [`list_targets`] with bounds the tests choose.
async fn list_targets_with(port: u16, timeouts: Timeouts) -> Result<Vec<TargetInfo>> {
    check_port(port)?;
    let targets = get_json(port, "/json/list", timeouts).await?;
    let Value::Array(targets) = targets else {
        bail!("浏览器调试端点 /json/list 返回的目标列表不是数组");
    };
    Ok(targets
        .iter()
        .map(|target| TargetInfo {
            id: member_opt(target, "id"),
            target_type: member(target, "type"),
            title: member(target, "title"),
            url: member(target, "url"),
            web_socket_debugger_url: member_opt(target, "webSocketDebuggerUrl"),
        })
        .collect())
}

/// [`evaluate_detailed`] with bounds the tests choose.
async fn evaluate_detailed_with(port: u16, expression: &str, timeouts: Timeouts) -> Result<Value> {
    evaluate_with(port, expression, timeouts, true).await
}

/// The shared body of [`evaluate`] and [`evaluate_detailed`].
async fn evaluate_with(
    port: u16,
    expression: &str,
    timeouts: Timeouts,
    detailed: bool,
) -> Result<Value> {
    check_port(port)?;
    let target = pick_page_target(port, timeouts).await?;
    let params = json!({
        "expression": expression,
        "awaitPromise": true,
        "returnByValue": true,
        "userGesture": true,
    });
    let result = send_command(
        target.web_socket_debugger_url.as_deref().unwrap_or(""),
        params,
        timeouts,
    )
    .await?;
    Ok(if detailed {
        result
    } else {
        result["result"]["value"].clone()
    })
}

/// Choose the page the expression runs on.
///
/// The pages that can run JavaScript are the ones of type `page` that carry a
/// socket: the macOS implementation keeps every target whose
/// `webSocketDebuggerUrl` is not nil
/// (`darwin/Sources/YTray/ScreenshotService.swift:135-137`), the empty string
/// included. A single one is used as it is; of several the first visible one
/// wins, and when none reports itself as visible the first candidate is used,
/// as in the macOS implementation.
async fn pick_page_target(port: u16, timeouts: Timeouts) -> Result<TargetInfo> {
    let candidates: Vec<TargetInfo> = list_targets_with(port, timeouts)
        .await?
        .into_iter()
        .filter(|target| target.target_type == "page" && target.web_socket_debugger_url.is_some())
        .collect();
    let Some(first) = candidates.first().cloned() else {
        bail!("找不到可执行 JavaScript 的浏览器标签页");
    };
    if candidates.len() == 1 {
        return Ok(first);
    }
    for target in &candidates {
        if page_is_visible(
            target.web_socket_debugger_url.as_deref().unwrap_or(""),
            timeouts,
        )
        .await
        {
            return Ok(target.clone());
        }
    }
    Ok(first)
}

/// Ask a page whether it is the visible one.
///
/// A page that does not answer is not visible: the caller keeps probing and
/// falls back to the first candidate, so a broken page does not hide the
/// healthy ones.
async fn page_is_visible(socket_url: &str, timeouts: Timeouts) -> bool {
    let params = json!({
        "expression": VISIBILITY_EXPRESSION,
        "returnByValue": true,
    });
    match send_command(socket_url, params, timeouts).await {
        Ok(result) => result["result"]["value"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        Err(_) => false,
    }
}

/// Run a `Runtime.evaluate` on the page behind `socket_url` and hand the
/// `result` member of the answer back.
async fn send_command(socket_url: &str, params: Value, timeouts: Timeouts) -> Result<Value> {
    check_page_socket(socket_url)?;
    let connect = tokio::time::timeout(
        timeouts.web_socket,
        tokio_tungstenite::connect_async(socket_url),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "连接 CDP WebSocket 超时（{:?}）：{socket_url}",
            timeouts.web_socket
        )
    })?
    .with_context(|| format!("无法连接 CDP WebSocket：{socket_url}"))?;
    let (mut socket, _answer) = connect;
    let command = json!({
        "id": COMMAND_ID,
        "method": "Runtime.evaluate",
        "params": params,
    });
    socket
        .send(Message::Text(command.to_string()))
        .await
        .with_context(|| format!("无法向 CDP WebSocket 发送命令：{socket_url}"))?;
    let deadline = tokio::time::Instant::now() + timeouts.web_socket;
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .map_err(|_| {
                anyhow!(
                    "等待 CDP JavaScript 响应超时（{:?}）：{socket_url}",
                    timeouts.web_socket
                )
            })?;
        let Some(message) = message else {
            bail!("CDP WebSocket 在响应之前关闭：{socket_url}");
        };
        let message = message.with_context(|| format!("读取 CDP WebSocket 失败：{socket_url}"))?;
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(bytes) => String::from_utf8(bytes)
                .with_context(|| format!("CDP WebSocket 的响应不是文本：{socket_url}"))?,
            Message::Close(_) => bail!("CDP WebSocket 在响应之前关闭：{socket_url}"),
            _ => continue,
        };
        let answer: Value = serde_json::from_str(&text).context("无法解析 CDP WebSocket 的响应")?;
        if answer.get("id").and_then(Value::as_u64) != Some(COMMAND_ID) {
            continue;
        }
        if let Some(error) = answer.get("error") {
            return Err(ProtocolError {
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("CDP 返回错误")
                    .to_string(),
            }
            .into());
        }
        return match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => bail!("CDP 没有返回 JavaScript 执行结果"),
        };
    }
}

/// A member of an answer as a string, empty when it is missing or `null`.
fn member(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A member of an answer as a string, `None` when it is missing or `null`.
///
/// The macOS implementation reports the id and the socket of a target as
/// `null` when the browser leaves them out
/// (`darwin/Sources/YTray/ScreenshotService.swift:5-11` and
/// `darwin/Sources/YTray/YTrayMCPService.swift:398-403`).
fn member_opt(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Reject everything that is not a TCP port.
fn check_port(port: u16) -> Result<()> {
    if !(1..=65535).contains(&port) {
        bail!("浏览器调试端口 {port} 不在 1..=65535 的范围内");
    }
    Ok(())
}

/// Reject a page socket that does not point at this machine.
///
/// `/json/list` is read from the browser we started, but a port that is taken
/// by a foreign process answers that request as well: the expression must not
/// travel to a host that the browser never named.
fn check_page_socket(socket_url: &str) -> Result<()> {
    let loopback = socket_host(socket_url).is_some_and(|host| LOOPBACK_HOSTS.contains(&host));
    if !loopback {
        bail!("页面 socket 不是本机回环地址：{socket_url}");
    }
    Ok(())
}

/// The host of a socket URL, `None` when the URL names none.
fn socket_host(socket_url: &str) -> Option<&str> {
    let (_, rest) = socket_url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if let Some(bracketed) = authority.strip_prefix('[') {
        return bracketed.split_once(']').map(|(host, _)| host);
    }
    authority.split(':').next()
}

/// Read one JSON answer of the debugging interface.
async fn get_json(port: u16, path: &str, timeouts: Timeouts) -> Result<Value> {
    let http = reqwest::Client::builder()
        .timeout(timeouts.http)
        .build()
        .context("创建浏览器调试端点的 HTTP 客户端失败")?;
    let url = format!("http://{DEBUG_HOST}:{port}{path}");
    let response = http.get(&url).send().await.with_context(|| {
        format!(
            "无法在 {:?} 内拿到浏览器调试端点 {path} 的响应（连接失败或超时）",
            timeouts.http
        )
    })?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        bail!("浏览器调试端点 {path} 返回异常：HTTP {status}");
    }
    let body = response
        .text()
        .await
        .with_context(|| format!("无法读取浏览器调试端点 {path} 的响应"))?;
    serde_json::from_str(&body).with_context(|| format!("无法解析浏览器调试端点 {path} 的响应"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
    use axum::extract::{Path as AxumPath, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// What a page target of the fake browser answers.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PageMode {
        /// Every command is answered with the value of the page.
        Answers,
        /// The visibility probe is answered with the page state, every other
        /// command with the value of the page.
        Visible,
        /// The visibility probe is answered with an empty string.
        Hidden,
        /// Every command is answered with a CDP `error` object.
        Error,
        /// Every command is answered without a `result` member.
        NoResult,
        /// Commands are recorded and never answered.
        Silent,
        /// The socket is closed as soon as a command arrives, without an
        /// answer.
        Closes,
    }

    /// The `webSocketDebuggerUrl` of a page target of the fake browser.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WsPath {
        /// The socket the fake browser serves for the page.
        Served,
        /// The member is missing from the target JSON.
        Missing,
        /// The member is the empty string.
        Empty,
        /// A socket URL nothing listens on.
        Dead,
    }

    /// A target of the fake browser.
    #[derive(Debug, Clone)]
    struct FakePage {
        id: String,
        target_type: String,
        title: String,
        url: String,
        ws_path: WsPath,
        mode: PageMode,
        /// The value the page answers an evaluation with.
        value: String,
    }

    impl FakePage {
        /// The target as `/json/list` reports it.
        fn to_json(&self, port: u16) -> Value {
            let mut target = json!({
                "id": self.id,
                "type": self.target_type,
                "title": self.title,
                "url": self.url,
            });
            let socket = match self.ws_path {
                WsPath::Served => Some(format!(
                    "ws://{DEBUG_HOST}:{port}/devtools/page/{}",
                    self.id
                )),
                WsPath::Empty => Some(String::new()),
                WsPath::Dead => Some(format!("ws://{DEBUG_HOST}:1/devtools/page/{}", self.id)),
                WsPath::Missing => None,
            };
            if let Some(socket) = socket {
                target["webSocketDebuggerUrl"] = json!(socket);
            }
            target
        }

        /// The answer to a command, `None` when the page stays silent.
        fn reply(&self, command: &Value) -> Option<Value> {
            let id = command.get("id").cloned().unwrap_or(Value::Null);
            let probe = command["params"]["expression"]
                .as_str()
                .map(|expression| expression.contains("visibilityState"))
                .unwrap_or(false);
            let answer = match self.mode {
                PageMode::Silent | PageMode::Closes => return None,
                PageMode::Error => json!({
                    "id": id,
                    "error": {"code": -32000, "message": "渲染进程已经崩溃"},
                }),
                PageMode::NoResult => json!({"id": id}),
                PageMode::Hidden if probe => json!({
                    "id": id,
                    "result": {"result": {"type": "string", "value": ""}},
                }),
                PageMode::Answers | PageMode::Visible | PageMode::Hidden => {
                    let value = if probe {
                        format!(r#"{{"title":"{}","url":"{}"}}"#, self.title, self.url)
                    } else {
                        self.value.clone()
                    };
                    json!({
                        "id": id,
                        "result": {"result": {"type": "string", "value": value}},
                    })
                }
            };
            Some(answer)
        }
    }

    /// A command a page socket of the fake browser received.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Received {
        /// The id of the page target whose socket received the command.
        page: String,
        /// The whole command, as it came in, member for member.
        command: Value,
        id: Value,
        method: String,
        params: Value,
    }

    /// The members of the fake that a test may change.
    #[derive(Debug, Clone)]
    struct FakeOptions {
        version_status: u16,
        version_body: Option<String>,
        list_status: u16,
        list_body: Option<String>,
        list_delay: Option<Duration>,
    }

    impl Default for FakeOptions {
        fn default() -> Self {
            Self {
                version_status: 200,
                version_body: None,
                list_status: 200,
                list_body: None,
                list_delay: None,
            }
        }
    }

    /// The state the handlers of the fake browser share.
    struct FakeState {
        port: u16,
        pages: Vec<FakePage>,
        received: Mutex<Vec<Received>>,
        options: FakeOptions,
    }

    impl FakeState {
        /// Remember a command for the assertions of the test.
        fn record(&self, page: &str, command: &Value) {
            self.received
                .lock()
                .expect("the received commands")
                .push(Received {
                    page: page.to_string(),
                    command: command.clone(),
                    id: command.get("id").cloned().unwrap_or(Value::Null),
                    method: command["method"].as_str().unwrap_or_default().to_string(),
                    params: command.get("params").cloned().unwrap_or(Value::Null),
                });
        }
    }

    /// A fake browser: the HTTP endpoint plus the socket of every page.
    struct FakeBrowser {
        port: u16,
        state: Arc<FakeState>,
    }

    impl FakeBrowser {
        /// Every command the fake browser received, in the order of arrival.
        fn received(&self) -> Vec<Received> {
            self.state
                .received
                .lock()
                .expect("the received commands")
                .clone()
        }

        /// The commands a single page socket received.
        fn received_on(&self, page: &str) -> Vec<Received> {
            self.received()
                .into_iter()
                .filter(|command| command.page == page)
                .collect()
        }
    }

    /// Start a fake browser that serves `pages` and answers like a healthy
    /// one, on a port of its own.
    ///
    /// The server runs in a task of the test, so it stops with the test and
    /// the port is free again afterwards.
    async fn start_fake_browser(pages: Vec<FakePage>) -> FakeBrowser {
        start_fake_browser_with(pages, FakeOptions::default()).await
    }

    /// Start a fake browser whose answers the test may bend.
    async fn start_fake_browser_with(pages: Vec<FakePage>, options: FakeOptions) -> FakeBrowser {
        let listener = tokio::net::TcpListener::bind((DEBUG_HOST, 0))
            .await
            .expect("the fake browser must be able to listen");
        let port = listener.local_addr().expect("the port of the fake").port();
        let state = Arc::new(FakeState {
            port,
            pages,
            received: Mutex::new(Vec::new()),
            options,
        });
        let app = Router::new()
            .route("/json/version", get(version_handler))
            .route("/json/list", get(list_handler))
            .route("/devtools/page/{id}", get(socket_handler))
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeBrowser { port, state }
    }

    /// `GET /json/version`.
    ///
    /// The advertised browser level socket is deliberately *not* routed: a
    /// client that attaches to the browser instead of the page gets no
    /// answer at all.
    async fn version_handler(State(state): State<Arc<FakeState>>) -> impl IntoResponse {
        let body = state.options.version_body.clone().unwrap_or_else(|| {
            json!({
                "Browser": "Chrome/126.0.6478.127",
                "Protocol-Version": "1.3",
                "webSocketDebuggerUrl": format!(
                    "ws://{DEBUG_HOST}:{}/devtools/browser/browser-1",
                    state.port
                ),
                "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) Chrome/126.0.6478.127",
                "V8-Version": "12.6.228.13",
            })
            .to_string()
        });
        (status(state.options.version_status), body)
    }

    /// `GET /json/list`.
    async fn list_handler(State(state): State<Arc<FakeState>>) -> impl IntoResponse {
        if let Some(delay) = state.options.list_delay {
            tokio::time::sleep(delay).await;
        }
        let body = state.options.list_body.clone().unwrap_or_else(|| {
            Value::Array(
                state
                    .pages
                    .iter()
                    .map(|page| page.to_json(state.port))
                    .collect(),
            )
            .to_string()
        });
        (status(state.options.list_status), body)
    }

    /// The socket of a page target.
    async fn socket_handler(
        ws: WebSocketUpgrade,
        AxumPath(id): AxumPath<String>,
        State(state): State<Arc<FakeState>>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| serve_socket(socket, id, state))
    }

    /// Answer the commands of one page socket.
    async fn serve_socket(mut socket: WebSocket, id: String, state: Arc<FakeState>) {
        while let Some(Ok(message)) = socket.recv().await {
            let WsMessage::Text(text) = message else {
                continue;
            };
            let Ok(command) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            state.record(&id, &command);
            let Some(page) = state.pages.iter().find(|page| page.id == id) else {
                continue;
            };
            if page.mode == PageMode::Closes {
                let _ = socket.send(WsMessage::Close(None)).await;
                return;
            }
            let Some(answer) = page.reply(&command) else {
                continue;
            };
            if socket
                .send(WsMessage::Text(answer.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    }

    /// A status code for the answer of the fake browser.
    fn status(code: u16) -> StatusCode {
        StatusCode::from_u16(code).expect("a valid status code")
    }

    /// A page target of the fake browser that answers `value`.
    fn page(id: &str, mode: PageMode, value: &str) -> FakePage {
        FakePage {
            id: id.to_string(),
            target_type: "page".to_string(),
            title: format!("title of {id}"),
            url: format!("https://example.test/{id}"),
            ws_path: WsPath::Served,
            mode,
            value: value.to_string(),
        }
    }

    /// The single page of the tests that read the version or the target list.
    fn single_page() -> FakePage {
        page("page-1", PageMode::Answers, "pong")
    }

    /// A target that cannot run JavaScript.
    fn worker() -> FakePage {
        FakePage {
            id: "worker-1".to_string(),
            target_type: "worker".to_string(),
            title: "worker".to_string(),
            url: "https://example.test/worker".to_string(),
            ws_path: WsPath::Missing,
            mode: PageMode::Answers,
            value: String::new(),
        }
    }

    /// A page target with a different socket than the one the fake serves.
    fn page_with(id: &str, ws_path: WsPath) -> FakePage {
        FakePage {
            ws_path,
            ..page(id, PageMode::Answers, "pong")
        }
    }

    /// A port of this machine that nothing listens on.
    ///
    /// The port is bound once, so the operating system hands out a free one,
    /// and released right away: a connection to it is refused, which is what
    /// an instance that died while it was queried looks like.
    async fn free_port() -> u16 {
        let listener = tokio::net::TcpListener::bind((DEBUG_HOST, 0))
            .await
            .expect("a free port");
        let port = listener
            .local_addr()
            .expect("the port of the listener")
            .port();
        drop(listener);
        port
    }

    // ---------------------------------------------------------------- HTTP --

    /// The whole version object is handed back, member for member.
    ///
    /// The macOS implementation passes the answer of `/json/version` on
    /// unchanged (`darwin/Sources/YTray/ScreenshotService.swift:81-83`), so
    /// every key of a real Chromium — `User-Agent`, `V8-Version` and the rest
    /// — has to survive. A client that keeps three keys of its own loses the
    /// rest of the answer.
    #[tokio::test]
    async fn reads_the_whole_version_object() {
        let browser = start_fake_browser(vec![single_page()]).await;

        let version = browser_version(browser.port).await.expect("the version");

        assert_eq!(
            version,
            json!({
                "Browser": "Chrome/126.0.6478.127",
                "Protocol-Version": "1.3",
                "webSocketDebuggerUrl": format!(
                    "ws://{DEBUG_HOST}:{}/devtools/browser/browser-1",
                    browser.port
                ),
                "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) Chrome/126.0.6478.127",
                "V8-Version": "12.6.228.13",
            }),
            "the version object is handed back unchanged"
        );
    }

    /// A version answer without any key is the empty object, not a panic.
    #[tokio::test]
    async fn a_version_answer_without_keys_is_the_empty_object() {
        let options = FakeOptions {
            version_body: Some("{}".to_string()),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let version = browser_version(browser.port).await.expect("the version");

        assert_eq!(version, json!({}));
    }

    /// A version answer that is not an object is an error.
    ///
    /// The macOS implementation decodes the answer as a dictionary
    /// (`fetchJSONObject`, `ScreenshotService.swift:264-277`) and reports
    /// `badServerResponse` otherwise; an array and a scalar are no version
    /// either, and answering with three empty strings would hide the broken
    /// endpoint.
    #[tokio::test]
    async fn reports_a_version_answer_that_is_not_an_object() {
        for body in ["[]", "\"Chrome/126.0.6478.127\"", "3", "null"] {
            let options = FakeOptions {
                version_body: Some(body.to_string()),
                ..FakeOptions::default()
            };
            let browser = start_fake_browser_with(vec![single_page()], options).await;

            let error = browser_version(browser.port)
                .await
                .expect_err("a version answer that is not an object");

            assert!(
                error.to_string().contains("不是对象"),
                "body {body}: error: {error}"
            );
        }
    }

    /// Every target is reported, including the ones that cannot run
    /// JavaScript: the filtering happens when the page is chosen.
    #[tokio::test]
    async fn lists_every_target() {
        let browser = start_fake_browser(vec![single_page(), worker()]).await;

        let targets = list_targets(browser.port).await.expect("the targets");

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].id.as_deref(), Some("page-1"));
        assert_eq!(targets[0].target_type, "page");
        assert_eq!(targets[0].title, "title of page-1");
        assert_eq!(targets[0].url, "https://example.test/page-1");
        assert_eq!(
            targets[0].web_socket_debugger_url.as_deref(),
            Some(format!("ws://{DEBUG_HOST}:{}/devtools/page/page-1", browser.port).as_str())
        );
        assert_eq!(targets[1].target_type, "worker");
    }

    /// A target without the optional members reports empty strings, and no
    /// id and no socket.
    #[tokio::test]
    async fn missing_target_members_are_empty_strings() {
        let options = FakeOptions {
            list_body: Some(r#"[{"type":"page"},{"id":null,"title":null}]"#.to_string()),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let targets = list_targets(browser.port).await.expect("the targets");

        assert_eq!(
            targets[0],
            TargetInfo {
                id: None,
                target_type: "page".to_string(),
                title: String::new(),
                url: String::new(),
                web_socket_debugger_url: None,
            }
        );
        // A `null` member is a missing member.
        assert_eq!(targets[1].id, None);
        assert_eq!(targets[1].target_type, "");
        assert_eq!(targets[1].title, "");
    }

    /// A target without an id and without a socket has neither of them.
    ///
    /// The macOS implementation reads the id and the socket of a target as
    /// optional members
    /// (`darwin/Sources/YTray/ScreenshotService.swift:5-11`) and reports them
    /// as `null`
    /// (`darwin/Sources/YTray/YTrayMCPService.swift:398-403`); the title and
    /// the address fall back to the empty string.
    #[tokio::test]
    async fn a_target_without_an_id_and_a_socket_has_neither() {
        let options = FakeOptions {
            list_body: Some(r#"[{"type":"service_worker"}]"#.to_string()),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let targets = list_targets(browser.port).await.expect("the targets");

        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, None);
        assert_eq!(targets[0].target_type, "service_worker");
        assert_eq!(targets[0].title, "");
        assert_eq!(targets[0].url, "");
        assert_eq!(targets[0].web_socket_debugger_url, None);
    }

    /// A page whose socket is the empty string is a candidate.
    ///
    /// The macOS implementation keeps every target whose
    /// `webSocketDebuggerUrl` is not nil
    /// (`darwin/Sources/YTray/ScreenshotService.swift:135-137`) — the empty
    /// string is not nil, so the page is a candidate. The socket of the
    /// candidate is then refused by the check that keeps the connection on
    /// this machine, and the refusal is the error the caller sees.
    #[tokio::test]
    async fn a_page_with_an_empty_socket_is_a_candidate() {
        let browser =
            start_fake_browser(vec![page_with("page-with-empty-socket", WsPath::Empty)]).await;

        let error = evaluate(browser.port, "1+1")
            .await
            .expect_err("the empty socket cannot be used");

        assert!(
            error.to_string().contains("页面 socket 不是本机回环地址"),
            "error: {error}"
        );
    }

    // ----------------------------------------------------------- WebSocket --

    /// The expression is evaluated on the socket of the page target, with
    /// the parameters of the macOS implementation, and without a detour over
    /// the browser endpoint.
    ///
    /// The fake browser routes `/devtools/page/<id>` only, so a client that
    /// attaches to `/devtools/browser/browser-1` would not be answered at
    /// all; and the command count proves that no `Target.getTargets` and no
    /// `Target.attachToTarget` is sent and that a single page is not probed.
    #[tokio::test]
    async fn evaluates_the_expression_on_the_page_socket() {
        let browser = start_fake_browser(vec![single_page()]).await;

        let value = evaluate(browser.port, "1+1").await.expect("the value");

        assert_eq!(value, json!("pong"));
        let received = browser.received();
        assert_eq!(received.len(), 1, "one command only: {received:?}");
        assert_eq!(received[0].page, "page-1", "the page socket is used");
        assert_eq!(received[0].id, json!(1));
        assert_eq!(received[0].method, "Runtime.evaluate");
        assert_eq!(
            received[0].params,
            json!({
                "expression": "1+1",
                "awaitPromise": true,
                "returnByValue": true,
                "userGesture": true,
            }),
            "the parameters of the macOS implementation"
        );
        // The whole command, member for member: the command of the macOS
        // implementation carries `id`, `method` and `params` and nothing else.
        // A `sessionId` would mean the browser level transport that the ruling
        // forbids, and any other extra member is a deviation as well.
        assert_eq!(
            received[0].command,
            json!({
                "id": 1,
                "method": "Runtime.evaluate",
                "params": {
                    "expression": "1+1",
                    "awaitPromise": true,
                    "returnByValue": true,
                    "userGesture": true,
                },
            }),
            "the command has exactly the members of the macOS implementation"
        );
    }

    /// The detailed evaluation hands the whole `result` object back.
    #[tokio::test]
    async fn detailed_evaluation_returns_the_whole_result() {
        let browser = start_fake_browser(vec![single_page()]).await;

        let result = evaluate_detailed(browser.port, "1+1")
            .await
            .expect("the result");

        assert_eq!(
            result,
            json!({"result": {"type": "string", "value": "pong"}})
        );
    }

    /// The visible page wins over the hidden one, and the hidden one is only
    /// probed.
    #[tokio::test]
    async fn prefers_the_visible_page() {
        let browser = start_fake_browser(vec![
            page("page-hidden", PageMode::Hidden, "pong-hidden"),
            page("page-visible", PageMode::Visible, "pong-visible"),
        ])
        .await;

        let value = evaluate(browser.port, "1+1").await.expect("the value");

        assert_eq!(value, json!("pong-visible"));
        let hidden = browser.received_on("page-hidden");
        assert_eq!(
            hidden.len(),
            1,
            "the hidden page is probed only: {hidden:?}"
        );
        assert_eq!(
            hidden[0].params["expression"],
            json!(VISIBILITY_EXPRESSION),
            "the probe of the macOS implementation"
        );
        assert_eq!(hidden[0].params["returnByValue"], json!(true));
        // The probe is a plain page command as well: `id`, `method`, `params`.
        assert_eq!(
            hidden[0].command,
            json!({
                "id": 1,
                "method": "Runtime.evaluate",
                "params": {
                    "expression": VISIBILITY_EXPRESSION,
                    "returnByValue": true,
                },
            }),
            "the probe has exactly the members of the macOS implementation"
        );
        let visible = browser.received_on("page-visible");
        assert_eq!(
            visible.len(),
            2,
            "the visible page answers the probe and the command: {visible:?}"
        );
        assert_eq!(visible[1].params["expression"], json!("1+1"));
    }

    /// Without a visible page the first candidate is used.
    #[tokio::test]
    async fn falls_back_to_the_first_page() {
        let browser = start_fake_browser(vec![
            page("page-first", PageMode::Hidden, "pong-first"),
            page("page-second", PageMode::Hidden, "pong-second"),
        ])
        .await;

        let value = evaluate(browser.port, "1+1").await.expect("the value");

        assert_eq!(value, json!("pong-first"), "the first candidate wins");
        assert_eq!(browser.received_on("page-first").len(), 2);
        assert_eq!(browser.received_on("page-second").len(), 1);
    }

    /// An instance without a page that has a socket is an error, and nothing
    /// is contacted.
    ///
    /// A page whose socket is the empty string is a candidate of the macOS
    /// implementation — it is not nil — and is covered by
    /// `a_page_with_an_empty_socket_is_a_candidate`.
    #[tokio::test]
    async fn reports_a_missing_page() {
        let browser = start_fake_browser(vec![
            worker(),
            page_with("page-without-socket", WsPath::Missing),
        ])
        .await;

        let error = evaluate(browser.port, "1+1")
            .await
            .expect_err("a page is required");

        assert!(
            error
                .to_string()
                .contains("找不到可执行 JavaScript 的浏览器标签页"),
            "error: {error}"
        );
        assert!(browser.received().is_empty(), "no socket is contacted");
    }

    /// A page socket that does not point at this machine is refused, and
    /// nothing is dialled.
    ///
    /// The macOS implementation allows `ws://127.0.0.1…` only
    /// (`ScreenshotService.swift:348-350`). A `/json/list` that names a
    /// foreign host — a port taken by another process, a rewritten answer —
    /// must not carry the expression off the machine; the error of the check
    /// arrives instead, and no socket of the fake is touched.
    #[tokio::test]
    async fn refuses_a_page_socket_that_is_not_loopback() {
        let options = FakeOptions {
            list_body: Some(
                r#"[{"id":"page-evil","type":"page","title":"evil","url":"https://evil.example.com/","webSocketDebuggerUrl":"ws://evil.example.com/devtools/page/page-evil"}]"#
                    .to_string(),
            ),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let error = evaluate(browser.port, "1+1")
            .await
            .expect_err("the page socket is not on this machine");

        assert!(
            error.to_string().contains("页面 socket 不是本机回环地址"),
            "error: {error}"
        );
        assert!(
            browser.received().is_empty(),
            "no socket is contacted, neither the fake nor a foreign host"
        );
    }

    /// The socket URLs of the check and the hosts they name.
    #[test]
    fn reads_the_host_of_a_socket_url() {
        assert_eq!(
            socket_host("ws://127.0.0.1:9222/devtools/page/x"),
            Some("127.0.0.1")
        );
        assert_eq!(socket_host("ws://[::1]:9222/devtools/page/x"), Some("::1"));
        assert_eq!(
            socket_host("ws://evil.example.com/devtools/page/x"),
            Some("evil.example.com")
        );
        // A name that merely starts with the loopback address is not the
        // loopback address.
        assert_eq!(
            socket_host("ws://127.0.0.1.evil.example.com/x"),
            Some("127.0.0.1.evil.example.com")
        );
        assert_eq!(socket_host(""), None);
    }

    /// A socket that closes before it answers is an error, not a hang.
    ///
    /// The fake answers a command with a close frame and keeps nothing open,
    /// which is what a page that is torn down during an evaluation looks like.
    #[tokio::test]
    async fn reports_a_socket_that_closes_before_the_answer() {
        let browser = start_fake_browser(vec![page("page-1", PageMode::Closes, "pong")]).await;

        let started = std::time::Instant::now();
        let error = evaluate_detailed_with(
            browser.port,
            "1+1",
            Timeouts {
                http: HTTP_TIMEOUT,
                web_socket: Duration::from_secs(2),
            },
        )
        .await
        .expect_err("the socket closes before it answers");
        let waited = started.elapsed();

        assert!(
            error.to_string().contains("在响应之前关闭"),
            "error: {error}"
        );
        // The close is read as a close, not waited out as a timeout.
        assert!(
            waited < Duration::from_secs(2),
            "the call waited {waited:?} instead of seeing the close"
        );
        assert_eq!(
            browser.received().len(),
            1,
            "the command did reach the page"
        );
    }

    // -------------------------------------------------------------- errors --

    /// Port 0 is not a debugging interface.
    #[tokio::test]
    async fn rejects_port_zero() {
        let version = browser_version(0).await.expect_err("port 0");
        assert!(version.to_string().contains("端口"), "error: {version}");
        assert!(list_targets(0).await.is_err(), "port 0");
        assert!(evaluate(0, "1+1").await.is_err(), "port 0");
    }

    /// A status other than 200 is an error that names the status.
    #[tokio::test]
    async fn reports_a_status_other_than_ok() {
        let options = FakeOptions {
            version_status: 500,
            list_status: 503,
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let version = browser_version(browser.port).await.expect_err("HTTP 500");
        assert!(version.to_string().contains("500"), "error: {version}");
        let targets = list_targets(browser.port).await.expect_err("HTTP 503");
        assert!(targets.to_string().contains("503"), "error: {targets}");
    }

    /// A body that is not JSON is an error, and so is a list that is not an
    /// array.
    #[tokio::test]
    async fn reports_an_unparsable_answer() {
        let options = FakeOptions {
            version_body: Some("not json".to_string()),
            list_body: Some("not json".to_string()),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let version = browser_version(browser.port).await.expect_err("not json");
        assert!(version.to_string().contains("无法解析"), "error: {version}");
        let targets = list_targets(browser.port).await.expect_err("not json");
        assert!(targets.to_string().contains("无法解析"), "error: {targets}");

        let options = FakeOptions {
            list_body: Some("{}".to_string()),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;
        let targets = list_targets(browser.port)
            .await
            .expect_err("an object is not a list");
        assert!(targets.to_string().contains("目标列表"), "error: {targets}");
    }

    /// A page whose socket cannot be reached is an error.
    ///
    /// The socket URL points at a port nothing listens on, which is what an
    /// instance that died while it was queried looks like.
    #[tokio::test]
    async fn reports_an_unreachable_socket() {
        let browser = start_fake_browser(vec![page_with("page-dead", WsPath::Dead)]).await;

        let error = evaluate_detailed_with(
            browser.port,
            "1+1",
            Timeouts {
                http: HTTP_TIMEOUT,
                web_socket: Duration::from_secs(2),
            },
        )
        .await
        .expect_err("nothing listens on that port");

        assert!(error.to_string().contains("WebSocket"), "error: {error}");
        assert!(browser.received().is_empty(), "no page is reached");
    }

    /// A page that answers with a CDP error is reported with its message.
    #[tokio::test]
    async fn reports_the_error_of_the_page() {
        let browser = start_fake_browser(vec![page("page-1", PageMode::Error, "")]).await;

        let error = evaluate(browser.port, "1+1")
            .await
            .expect_err("the page reports an error");

        assert!(
            error.to_string().contains("渲染进程已经崩溃"),
            "error: {error}"
        );
    }

    /// A protocol error carries the message of the browser.
    ///
    /// The macOS implementation hands the message of the CDP error on
    /// unchanged (`darwin/Sources/YTray/ScreenshotService.swift:107-110`), so
    /// the message has to be reachable in the error itself instead of being
    /// flattened into a wording of the port.
    #[tokio::test]
    async fn a_protocol_error_carries_the_message_of_the_browser() {
        let browser = start_fake_browser(vec![page("page-1", PageMode::Error, "")]).await;

        let error = evaluate(browser.port, "1+1")
            .await
            .expect_err("the page reports an error");

        let protocol = error
            .downcast_ref::<ProtocolError>()
            .expect("the error is a protocol error");
        assert_eq!(protocol.message, "渲染进程已经崩溃");
    }

    /// An answer without a `result` member is an error.
    #[tokio::test]
    async fn reports_an_answer_without_a_result() {
        let browser = start_fake_browser(vec![page("page-1", PageMode::NoResult, "")]).await;

        let error = evaluate_detailed(browser.port, "1+1")
            .await
            .expect_err("the answer has no result");

        assert!(
            error
                .to_string()
                .contains("CDP 没有返回 JavaScript 执行结果"),
            "error: {error}"
        );
    }

    /// A page that never answers is a timeout.
    ///
    /// The socket is read with a lowered timeout, because the ruling timeout
    /// of ten seconds would make the test ten seconds long; the page stays
    /// silent forever, so a shorter bound cannot turn a healthy client into a
    /// failing one.
    #[tokio::test]
    async fn reports_a_silent_page_as_a_timeout() {
        let browser = start_fake_browser(vec![page("page-1", PageMode::Silent, "pong")]).await;

        let started = std::time::Instant::now();
        let error = evaluate_detailed_with(
            browser.port,
            "1+1",
            Timeouts {
                http: HTTP_TIMEOUT,
                web_socket: Duration::from_millis(500),
            },
        )
        .await
        .expect_err("the page never answers");
        let waited = started.elapsed();

        assert!(
            error.to_string().contains("等待 CDP JavaScript 响应超时"),
            "error: {error}"
        );
        // The bound of the call decides, not the ten seconds of the ruling: a
        // reader that keeps its own timeout never answers in time here.
        assert!(
            waited < Duration::from_secs(3),
            "the call waited {waited:?} instead of the bound it was given"
        );
        assert_eq!(
            browser.received().len(),
            1,
            "the command did reach the page"
        );
    }

    /// An HTTP endpoint that never answers is a timeout.
    #[tokio::test]
    async fn reports_a_silent_endpoint_as_a_timeout() {
        let options = FakeOptions {
            list_delay: Some(Duration::from_secs(5)),
            ..FakeOptions::default()
        };
        let browser = start_fake_browser_with(vec![single_page()], options).await;

        let error = list_targets_with(
            browser.port,
            Timeouts {
                http: Duration::from_millis(200),
                web_socket: WEBSOCKET_TIMEOUT,
            },
        )
        .await
        .expect_err("the endpoint never answers");

        assert!(error.to_string().contains("超时"), "error: {error}");
    }

    /// A port nothing listens on is an error that reads well.
    ///
    /// The port is bound once and released right away, so the test does not
    /// depend on a fixed number that another machine may have in use: the
    /// connection to it is refused at once, which is what an instance that
    /// died while it was queried looks like.
    #[tokio::test]
    async fn reports_a_refused_connection() {
        let port = free_port().await;

        let started = std::time::Instant::now();
        let version = browser_version(port)
            .await
            .expect_err("nothing listens on that port");
        let waited = started.elapsed();

        assert!(
            version.to_string().contains("连接失败或超时"),
            "error: {version}"
        );
        assert!(
            waited < Duration::from_secs(5),
            "the call waited {waited:?} instead of failing at once"
        );
        let targets = list_targets(port)
            .await
            .expect_err("nothing listens on that port");
        assert!(
            targets.to_string().contains("连接失败或超时"),
            "error: {targets}"
        );
        let value = evaluate(port, "1+1")
            .await
            .expect_err("nothing listens on that port");
        assert!(
            value.to_string().contains("连接失败或超时"),
            "error: {value}"
        );
    }

    /// The timeouts of the ruling.
    #[test]
    fn timeouts_match_the_ruling() {
        assert_eq!(HTTP_TIMEOUT, Duration::from_secs(2));
        assert_eq!(WEBSOCKET_TIMEOUT, Duration::from_secs(10));
    }
}

//! The contract of the shell.
//!
//! The tests below drive the shell the way the front end drives it: over the
//! real IPC, with the real list of the commands and the real state of the
//! core. A test that called the functions of the shell directly would say
//! nothing about the shell the user runs, and a test that built the app
//! with a list of its own would drift away from the real one; both are
//! avoided here, because the application and the tests go through the same
//! [`crate::configure`].

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{
    get_ipc_response, mock_builder, mock_context, noop_assets, MockRuntime, INVOKE_KEY,
};
use tauri::webview::InvokeRequest;
use tauri::{App, Listener, Manager, WebviewWindow};
use tempfile::TempDir;
use ytray_core::paths::AppPaths;
use ytray_core::shell::{AppState, TrayAction};
use ytray_core::update::UpdateAsset;

use crate::{configure, tray};

/// The shell under test.
///
/// The home of the shell is a directory of its own, so that a test never
/// touches the configuration of the user.
struct Shell {
    /// The home of the shell; it lives as long as the test does.
    _home: TempDir,
    /// The application.
    app: App<MockRuntime>,
    /// The window the front end talks to.
    window: WebviewWindow<MockRuntime>,
    /// The state of the core.
    state: Arc<AppState>,
}

impl Shell {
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

    /// Call a command that has to fail and read the reason.
    fn failure(&self, command: &str, body: Value) -> String {
        let error = self
            .call(command, body)
            .expect_err("the command has to fail");
        match error {
            Value::String(text) => text,
            other => other.to_string(),
        }
    }
}

/// Build the shell, with the files of the core written beforehand.
///
/// The files are written before the state is opened, because the state reads
/// them when it is built.
fn build_shell(settings: Option<Value>, instances: Option<Value>) -> Shell {
    let home = tempfile::tempdir().expect("a home for the shell");
    let paths = AppPaths::resolve(
        Some(&home.path().join("config")),
        Some(&home.path().join("data")),
        home.path(),
    );
    if let Some(settings) = settings {
        write_json(&paths.settings_file, &settings);
    }
    if let Some(instances) = instances {
        write_json(&paths.instances_file, &instances);
    }
    let state = Arc::new(AppState::new(paths).expect("the state of the shell"));
    let mut context = mock_context(noop_assets());
    context.config_mut().product_name = Some("YTray".to_string());
    let app = configure(mock_builder(), Arc::clone(&state))
        .build(context)
        .expect("the shell");
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("the window of the front end");
    Shell {
        _home: home,
        app,
        window,
        state,
    }
}

/// Write a file of the core.
fn write_json(path: &Path, value: &Value) {
    let directory = path.parent().expect("the directory of the file");
    std::fs::create_dir_all(directory).expect("the directory of the file");
    std::fs::write(
        path,
        serde_json::to_vec_pretty(value).expect("the JSON of the file"),
    )
    .expect("the file of the core");
}

/// One instance in the file of the core.
fn instance(id: &str, status: &str) -> Value {
    json!({
        "id": id,
        "name": format!("Instance {id}"),
        "runtimeID": "runtime-id",
        "runtimeName": "Google Chrome",
        "runtimeVersion": "120.0.6099.109",
        "runtimeKind": "chrome",
        "runtimeSource": "system",
        "mode": "debug",
        "processID": 4242,
        "debugPort": 9222,
        "profilePath": format!("/tmp/ytray/profiles/{id}"),
        "startURL": "https://example.com",
        "startedAt": "2026-12-11T12:00:00Z",
        "status": status,
        "identityBadge": "",
        "settingsSnapshot": {},
        "pluginIDs": ["plugin-one"]
    })
}

/// A browser that answers `--version` with a version.
fn fake_browser(path: &Path) {
    let directory = path.parent().expect("the directory of the browser");
    std::fs::create_dir_all(directory).expect("the directory of the browser");
    std::fs::write(path, "#!/bin/sh\necho 'Chromium 120.0.6099.109'\n").expect("the browser");
    let mut permissions = std::fs::metadata(path).expect("the browser").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(path, permissions).expect("the permissions of the browser");
}

/// The notices the shell sent, as the front end receives them.
///
/// The channel is the one the shell writes on; the test listens to it and
/// keeps the messages, so that a test can wait for the answer of a check
/// that runs in the background.
#[derive(Clone, Default)]
struct Notices(Arc<Mutex<Vec<String>>>);

impl Notices {
    /// The notices of a channel that nothing has written to yet.
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    /// Listen to the notice channel of the shell.
    ///
    /// The name of the event is written out here on purpose: the test does
    /// not ask the shell what the name is, so that a name that changes is
    /// noticed here.
    fn listen(&self, app: &App<MockRuntime>) {
        let notices = self.0.clone();
        app.listen("ytray://notice", move |event| {
            let payload = event.payload().to_string();
            if let Ok(mut notices) = notices.lock() {
                notices.push(payload);
            }
        });
    }

    /// The first message of the channel, once it has arrived.
    fn wait(&self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(notices) = self.0.lock() {
                if let Some(first) = notices.first() {
                    return Some(first.clone());
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

/// A server that answers with a manifest of the test.
///
/// The check of the update reads the manifest of the release pipeline; the
/// test serves a manifest of its own, so that the check can be exercised
/// without the network and without the published release.
struct ManifestServer {
    /// The URL of the manifest.
    url: String,
    /// Whether the server has to stop.
    stop: Arc<AtomicBool>,
    /// The thread that serves the manifest.
    thread: Option<JoinHandle<()>>,
}

impl ManifestServer {
    /// Serve the given body at a free port of the loopback.
    fn new(body: &str) -> Self {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("the port of the manifest server");
        let port = listener
            .local_addr()
            .expect("the address of the manifest server")
            .port();
        listener
            .set_nonblocking(true)
            .expect("the server waits without blocking");
        let body = body.as_bytes().to_vec();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_of_thread = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stop_of_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => answer(&mut stream, &body),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/latest.json"),
            stop,
            thread: Some(thread),
        }
    }

    /// The URL the check of the update has to read.
    fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for ManifestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answer one request of the manifest server.
fn answer(stream: &mut TcpStream, body: &[u8]) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 512];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => request.extend_from_slice(&buffer[..count]),
        }
    }
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// The id of the entry of the update, as the menu gives it.
///
/// The click is sent with the id that the menu itself writes, so that the
/// menu and the handler cannot drift apart: a name that changes on one side
/// alone leaves the other side without an entry to answer.
fn the_id_of_the_update() -> &'static str {
    tray::menu_entries(false)
        .into_iter()
        .find(|entry| entry.id == "CheckUpdate")
        .map(|entry| entry.id)
        .expect("the menu has an entry for the check of the update")
}

/// A manifest of a release, as the release pipeline writes it.
fn manifest(version: &str) -> String {
    let filename = format!("YTray-{version}-linux-amd64.AppImage");
    let url = format!("https://aliyun-oss.yaklang.com/ytray/{version}/{filename}");
    json!({
        "schema_version": 1,
        "product": "ytray",
        "version": version,
        "assets": [{
            "platform": "linux",
            "architecture": "amd64",
            "kind": "appimage",
            "filename": filename,
            "url": url,
            "sha256": "a".repeat(64),
            "size": 4096
        }]
    })
    .to_string()
}

/// C1: the settings always carry the key of the picked runtime.
///
/// The core leaves the key out of the file while no runtime is picked, and
/// the front end reads a missing key as a crash.
#[test]
fn the_settings_always_carry_the_key_of_the_picked_runtime() {
    let shell = build_shell(None, None);
    let settings = shell.call("get_settings", json!({})).expect("the settings");
    let object = settings.as_object().expect("the settings are an object");
    assert_eq!(
        object.get("defaultRuntimeID"),
        Some(&Value::Null),
        "the key of the runtime is there, even without a runtime"
    );

    let shell = build_shell(
        Some(json!({"defaultRuntimeID": "3f2504e0-4f89-41d3-9a0c-0305e82c3301"})),
        None,
    );
    let settings = shell.call("get_settings", json!({})).expect("the settings");
    assert_eq!(
        settings["defaultRuntimeID"],
        json!("3F2504E0-4F89-41D3-9A0C-0305E82C3301"),
        "the runtime is written in upper case, as the macOS model does"
    );
}

/// C2: the request of a launch is one object under the key `input`.
///
/// The front end sends the fields of the launch under the key `input`; a
/// request that spreads them over the top level is not a request the shell
/// knows, and it has to be refused.
#[test]
fn the_request_of_a_launch_is_one_object_under_the_key_input() {
    let shell = build_shell(None, None);

    let text = shell.failure(
        "open_instance",
        json!({"url": "https://example.com", "useProxy": false}),
    );
    assert!(
        text.contains("invalid args `input` for command `open_instance`"),
        "the flat request is refused by the arguments: {text}"
    );
    assert!(
        text.contains("missing required key input"),
        "the reason names the key the request has to use: {text}"
    );

    // The request under the key reaches the core: the reason is the one of
    // the launch and not the one of the arguments.
    let text = shell.failure(
        "open_instance",
        json!({"input": {"instanceId": "11111111-1111-4111-8111-111111111111", "useProxy": false}}),
    );
    assert!(
        !text.contains("invalid args"),
        "the request under the key is read by the arguments: {text}"
    );
    assert!(
        text.contains("open instance"),
        "the request under the key reaches the core: {text}"
    );
}

/// C3: the flag of the proxy is not optional.
///
/// The request of a launch always says whether the instance goes through
/// the proxy; a request that leaves it out is not a request the shell knows.
#[test]
fn the_flag_of_the_proxy_is_not_optional() {
    let shell = build_shell(None, None);

    let text = shell.failure(
        "open_instance",
        json!({"input": {"instanceId": "11111111-1111-4111-8111-111111111111"}}),
    );
    assert!(
        text.contains("missing field `useProxy`"),
        "the flag of the proxy is asked for: {text}"
    );

    // The spelling of the flag is the one of the front end; the snake case
    // of the core is not a second name for it.
    let text = shell.failure(
        "open_instance",
        json!({"input": {"instanceId": "11111111-1111-4111-8111-111111111111", "use_proxy": false}}),
    );
    assert!(
        text.contains("missing field `useProxy`"),
        "the flag of the proxy keeps its spelling: {text}"
    );
}

/// C4: the instances are answered with the spelling of the macOS model.
///
/// The front end reads the fields of an instance with the names of the
/// macOS model, including the ones that end in an acronym.
#[test]
fn the_instances_are_answered_with_the_spelling_of_the_macos_model() {
    let shell = build_shell(
        None,
        Some(json!({"instances": [instance("running-instance", "running")]})),
    );
    let answer = shell
        .call("list_instances", json!({"includeHistory": false}))
        .expect("the instances");
    let instances = answer.as_array().expect("the instances are a list");
    let first = instances
        .first()
        .expect("the instance of the file")
        .as_object()
        .expect("the instance is an object");
    for key in ["runtimeID", "processID", "startURL", "pluginIDs"] {
        assert!(
            first.contains_key(key),
            "the answer carries {key}: {first:?}"
        );
    }
    for key in ["runtime_id", "process_id", "start_url", "plugin_ids"] {
        assert!(
            !first.contains_key(key),
            "the answer does not carry {key}: {first:?}"
        );
    }
}

/// C4: the runtimes are answered with the spelling of the front end.
///
/// The path of the browser is the field the front end reads to start the
/// browser itself, so its name is part of the contract.
#[test]
fn the_runtimes_are_answered_with_the_spelling_of_the_front_end() {
    let shell = build_shell(None, None);
    let browser: PathBuf = shell
        .state
        .paths
        .runtimes_dir
        .join("chrome-linux64")
        .join("chrome");
    fake_browser(&browser);

    let answer = shell
        .call("list_runtimes", json!({}))
        .expect("the runtimes");
    let runtimes = answer.as_array().expect("the runtimes are a list");
    let managed = runtimes
        .iter()
        .find(|runtime| runtime["executablePath"] == json!(browser.to_string_lossy()))
        .expect("the browser of the test is a runtime of the shell")
        .as_object()
        .expect("the runtime is an object");
    assert_eq!(managed["source"], json!("managed"));
    assert!(!managed.contains_key("executable_path"));
    // The managed browser of the shell is the one of the testing builds.
    assert_eq!(managed["kind"], json!("chromeForTesting"));
}

/// C5: the entry of the desktop session points at the binary that runs.
///
/// The path of an AppImage changes with every start, so the entry has to
/// carry the path of the running application, not the one of `/proc`.
#[test]
fn the_entry_of_the_desktop_session_points_at_the_binary_that_runs() {
    let shell = build_shell(None, None);
    let expected =
        tauri::process::current_binary(&shell.app.env()).expect("the binary of the application");
    assert!(expected.is_absolute(), "the path of the binary is absolute");

    let answer = shell
        .call("set_autostart", json!({"enabled": true}))
        .expect("the state of the autostart");
    assert_eq!(answer, json!("enabled"));

    let entry = shell.state.paths.autostart_file.clone();
    assert_eq!(
        entry.parent().and_then(Path::parent),
        Some(
            shell
                .state
                .paths
                .config_dir
                .parent()
                .expect("the home of the configuration")
        ),
        "the entry lives in the autostart directory of the XDG configuration home"
    );
    let text = std::fs::read_to_string(&entry).expect("the entry of the desktop session");
    assert!(
        text.contains(&format!("Exec=\"{}\"", expected.display())),
        "the entry points at the running binary: {text}"
    );
}

/// C6: the menu of the tray is the menu of the core.
///
/// The wording and the order of the entries live in `ytray_core::shell`; the
/// shell may not carry a second copy of them.
#[test]
fn the_menu_of_the_tray_is_the_menu_of_the_core() {
    let entries = tray::menu_entries(false);
    let core = ytray_core::shell::build_tray_menu(false, None);
    assert_eq!(
        entries.len(),
        core.len(),
        "the menu has the entries of the core"
    );
    for (entry, core_entry) in entries.iter().zip(core.iter()) {
        assert_eq!(entry.label, core_entry.label);
        assert_eq!(entry.enabled, core_entry.enabled);
    }
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.label.as_str())
            .collect::<Vec<_>>(),
        vec![
            "无代理启动",
            "使用 HTTP 代理启动",
            "全部管理",
            "打开诊断日志",
            "检查 YTray 更新…",
            "-",
            "退出 YTray",
        ],
        "the menu says what the core says"
    );
    assert_eq!(
        entries.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![
            "LaunchWithoutProxy",
            "LaunchWithProxy",
            "ShowManager",
            "OpenDiagnostics",
            "CheckUpdate",
            "Separator",
            "Quit",
        ],
        "every entry keeps the name of its action"
    );
}

/// C6: the menu of the tray follows the state of the application.
///
/// While an instance starts, the entries that start one are not usable; the
/// entry of the update always offers the check, because the Linux shell
/// does not install a release from the tray.
#[test]
fn the_menu_of_the_tray_follows_the_state_of_the_application() {
    let launching = tray::menu_entries(true);
    assert_eq!(launching[0].label, "正在启动浏览器…");
    assert!(
        !launching[0].enabled,
        "the entry that starts an instance is not usable"
    );
    assert!(
        !launching[1].enabled,
        "the entry that starts an instance is not usable"
    );
    assert!(
        launching[2].enabled,
        "the entry of the manager stays usable"
    );

    let idle = tray::menu_entries(false);
    assert_eq!(
        idle[4].label, "检查 YTray 更新…",
        "the entry of the update offers the check"
    );
    assert!(idle[4].enabled, "the entry of the update stays usable");
    // The core still knows how to name a release that is known; the Linux
    // shell does not use that wording, because it does not install a
    // release from the tray.
    let core = ytray_core::shell::build_tray_menu(false, Some("1.2.3"));
    assert_eq!(core[4].label, "安装 YTray v1.2.3…");
}

/// The tip of the tray is the name of the application.
///
/// The tip used to say that the check of the update was not there; now it
/// says the name of the application, so that the user is not told about a
/// feature that is there.
#[test]
fn the_tip_of_the_tray_is_the_name_of_the_application() {
    let shell = build_shell(None, None);
    let tip = tray::tooltip_text(shell.app.handle());
    assert_eq!(tip, "YTray", "the tip says the name of the product");
    assert!(
        !tip.contains("更新检查尚未实现"),
        "the tip does not talk about a missing feature: {tip}"
    );
}

/// The failure of the tray is written into the log before the start ends.
///
/// The tray is the way the user reaches the application on Linux, so its
/// absence ends the start; the reason has to be in the log, or the user
/// finds an application that starts and quits without a word.
#[test]
fn the_failure_of_the_tray_is_written_into_the_log() {
    let shell = build_shell(None, None);
    let error = tauri::Error::AssetNotFound("the icon of the application".to_string());
    let message = crate::report_tray_failure(&shell.state, &error);
    assert!(
        message.contains("the icon of the application"),
        "the message that ends the start names the reason: {message}"
    );

    let entries = ytray_core::shell::recent_diagnostics(&shell.state, 10);
    let entry = entries
        .iter()
        .find(|entry| entry.event == "tray.build")
        .expect("the log holds the failure of the tray");
    assert_eq!(entry.level, "error");
    assert!(
        entry.message.contains("the icon of the application"),
        "the log holds the reason of the failure: {entry:?}"
    );
}

/// The check of the update says what it found, in the language of the user.
///
/// The text is what the front end shows after the check, so it has to name
/// the release that was found, and it has to tell a failed check apart from
/// a check that found nothing.
#[test]
fn the_check_of_the_update_says_what_it_found() {
    let asset = UpdateAsset {
        platform: "linux".to_string(),
        architecture: "amd64".to_string(),
        kind: "appimage".to_string(),
        filename: "YTray-1.2.3-linux-amd64.AppImage".to_string(),
        url: "https://example.com/YTray-1.2.3-linux-amd64.AppImage".to_string(),
        sha256: String::new(),
        size: 0,
        signature: String::new(),
    };
    let text = tray::update_notice_text(Ok(Some(asset)), "1.0.0");
    assert_eq!(
        text, "发现新版本 1.2.3（当前 1.0.0），请到发布页下载",
        "the text names the release and the running version"
    );

    let text = tray::update_notice_text(Ok(None), "1.0.0");
    assert_eq!(text, "当前已是最新版本");

    let text = tray::update_notice_text(Err("the host does not answer".to_string()), "1.0.0");
    assert_eq!(
        text, "检查更新失败：the host does not answer",
        "the text tells a failed check apart and names the reason"
    );
}

/// A release whose name carries no version is told without one.
///
/// The version of a release is read from the name of its asset; a name of
/// another shape has no version, and the text says so instead of guessing
/// one — and the text is built without stopping the application.
#[test]
fn a_release_without_a_version_in_its_name_is_told_without_one() {
    let asset = UpdateAsset {
        platform: "linux".to_string(),
        architecture: "amd64".to_string(),
        kind: "appimage".to_string(),
        filename: "YTray-linux-amd64.AppImage".to_string(),
        url: "https://example.com/YTray-linux-amd64.AppImage".to_string(),
        sha256: String::new(),
        size: 0,
        signature: String::new(),
    };
    let text = tray::update_notice_text(Ok(Some(asset)), "1.0.0");
    assert_eq!(
        text, "发现新版本（当前 1.0.0），请到发布页下载",
        "the text tells that a release was found, without a version"
    );
}

/// The id of every entry of the menu names an action.
///
/// The menu and the handler have to agree: an entry whose id names no
/// action is a click that does nothing, and an action that the menu cannot
/// reach is a feature the user cannot use.
#[test]
fn the_id_of_every_entry_of_the_menu_names_an_action() {
    let entries = tray::menu_entries(false);
    assert!(!entries.is_empty(), "the menu has entries");
    for entry in &entries {
        assert!(
            tray::action_for_id(entry.id).is_some(),
            "the entry {} names an action",
            entry.id
        );
    }
    assert_eq!(
        tray::action_for_id("CheckUpdate"),
        Some(TrayAction::CheckUpdate),
        "the entry of the update names the action of the check"
    );
    assert_eq!(
        tray::action_for_id("NoSuchEntry"),
        None,
        "an id that names nothing has no action"
    );
}

/// A click on the entry of the update tells the front end that a release was
/// found.
///
/// The click is answered on the channel of the notices, under the name the
/// front end listens to; the payload is the Chinese text of the answer.
#[test]
fn the_click_on_the_update_tells_the_front_end_that_a_release_was_found() {
    let shell = build_shell(None, None);
    let server = ManifestServer::new(&manifest("9.9.9"));
    shell
        .app
        .manage(tray::ManifestUrl(server.url().to_string()));
    let notices = Notices::new();
    notices.listen(&shell.app);

    tray::on_menu_event(shell.app.handle(), the_id_of_the_update());

    let payload = notices
        .wait(Duration::from_secs(20))
        .expect("the notice of the check");
    let message: String = serde_json::from_str(&payload).expect("the notice carries a message");
    assert_eq!(
        message,
        format!(
            "发现新版本 9.9.9（当前 {}），请到发布页下载",
            crate::VERSION
        ),
        "the notice names the release that was found"
    );
}

/// A click on the entry of the update tells the front end that the
/// application is up to date.
///
/// A check that finds nothing is not a failure: the front end has to be
/// able to tell the two apart.
#[test]
fn the_click_on_the_update_tells_the_front_end_that_the_application_is_up_to_date() {
    let shell = build_shell(None, None);
    let server = ManifestServer::new(&manifest(crate::VERSION));
    shell
        .app
        .manage(tray::ManifestUrl(server.url().to_string()));
    let notices = Notices::new();
    notices.listen(&shell.app);

    tray::on_menu_event(shell.app.handle(), the_id_of_the_update());

    let payload = notices
        .wait(Duration::from_secs(20))
        .expect("the notice of the check");
    let message: String = serde_json::from_str(&payload).expect("the notice carries a message");
    assert_eq!(
        message, "当前已是最新版本",
        "the notice tells that nothing is newer"
    );
}

/// A click on the entry of the update tells the front end that the check
/// failed.
///
/// The check runs in the background, where a panic is invisible: the notice
/// would never come and the user would be left without an answer. The
/// failure has to be told, and the application has to stay alive.
#[test]
fn the_click_on_the_update_tells_the_front_end_that_the_check_failed() {
    let shell = build_shell(None, None);
    // The server answers with something that is not a manifest.
    let server = ManifestServer::new("this is not a manifest");
    shell
        .app
        .manage(tray::ManifestUrl(server.url().to_string()));
    let notices = Notices::new();
    notices.listen(&shell.app);

    tray::on_menu_event(shell.app.handle(), the_id_of_the_update());

    let payload = notices
        .wait(Duration::from_secs(20))
        .expect("the notice of the failed check");
    let message: String = serde_json::from_str(&payload).expect("the notice carries a message");
    assert!(
        message.starts_with("检查更新失败："),
        "the notice tells that the check failed and names the reason: {message}"
    );
    assert!(
        message.len() > "检查更新失败：".len(),
        "the notice names the reason of the failure: {message}"
    );
}

/// The production part of the tray does not stop the application.
///
/// The check of the update runs in the background, where a panic is
/// invisible; the production part of the file therefore holds no `panic!`,
/// no `unwrap` and no `expect`.
#[test]
fn the_production_part_of_the_tray_does_not_stop_the_application() {
    let source = include_str!("tray.rs");
    let production = source
        .split("#[cfg(test)]")
        .next()
        .expect("the production part of the file");
    for forbidden in ["panic!(", "unwrap(", "expect("] {
        assert!(
            !production.contains(forbidden),
            "the production part of the tray holds no {forbidden}"
        );
    }
}

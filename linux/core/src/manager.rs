//! The lifecycle of the browser instances.
//!
//! Everything that has to happen between "the user asked for a browser" and
//! "a browser instance is recorded in `instances.json`" lives here: the
//! runtime that is used, the identity badge the instance owns, the profile
//! directory, the debugging port, the process itself, and the history entry
//! that survives the process.
//!
//! # Why a manager and not a bigger `InstanceStore`
//!
//! `InstanceStore` (`crate::instances`) persists facts. It owns no live
//! process handle, and it never starts or stops anything. `InstanceManager`
//! owns the live `BrowserProcess` values — the handles — and is the only
//! object allowed to start or stop a browser (ruling B). The MCP endpoint
//! (task 10b) and the GUI (task 13) are callers: they may not touch a process
//! directly, so the invariants below cannot be bypassed:
//!
//! * **One launch at a time.** Two launches would race for the same identity
//!   badge and the same debugging port, so a launch in flight makes the next
//!   one fail with macOS' own message
//!   (`YTray is already starting a browser instance`).
//! * **An identity badge belongs to at most one running instance.** macOS
//!   paints the instance colour from the badge, so two running instances with
//!   the same badge would be indistinguishable; the collision is refused.
//! * **A history entry always tells the truth.** A failed launch is recorded
//!   as `failed` (history is kept, ruling E) instead of vanishing, so the GUI
//!   can show what went wrong.
//! * **Stopping never stops the wrong process.** The manager stops the exact
//!   process it started. When it has no live handle (the app was restarted
//!   while the browser kept running) it falls back to the recorded
//!   `process_id` — and only sends a signal when the command line of that pid
//!   still carries the `--user-data-dir` of this very instance, because a pid
//!   recorded before a reboot may belong to somebody else by now.
//!
//! # What is aligned with macOS and what is not
//!
//! The `open` semantics, the error texts, the identity badge allocator, the
//! profile root resolution and the "restore a stopped instance" rule are
//! ported from `darwin/Sources/YTray/InstanceStore.swift` and
//! `darwin/Sources/YTray/BrowserLauncher.swift`. See the report for the
//! deliberate differences; the important ones are documented at the code that
//! carries them.
//!
//! # Testability
//!
//! The two things this module cannot do by itself — starting a process and
//! listing the installed browsers — are behind the [`Launcher`] and
//! [`RuntimeProvider`] seams (ruling C). Both are hand written `BoxFuture`
//! traits instead of `async-trait`, so the crate gains no dependency. Tests
//! inject a fake launcher that spawns `/bin/sh -c sleep` and never touches a
//! real browser.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::diagnostics::DiagnosticLog;
use crate::instances::{format_timestamp, BrowserInstance, InstanceStatus, InstanceStore};
use crate::launcher::{build_launch_plan, LaunchArgsInput, LaunchPlan};
use crate::paths::AppPaths;
use crate::process::{allocate_debug_port, spawn_browser, stop_browser, BrowserProcess};
use crate::runtime::discovery::{discover_runtimes, BrowserKind, BrowserRuntime, RuntimeSource};
use crate::settings::{build_proxy_address, LaunchSettings, SettingsStore};

/// A boxed, `Send` future: the shape the asynchronous seams are made of.
///
/// Ruling C forbids a new dependency, so the async trait methods below are
/// written by hand instead of with `async-trait`. The alias keeps the trait
/// signatures readable.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The `launch_status` macOS reports for an accepted `open_browser_instance`.
const STARTING: &str = "starting";

/// The lowest debugging port an instance may use (`max(1024, …)`).
const MIN_DEBUG_PORT: u16 = 1024;

/// How many ports above the configured one are probed (macOS: `+ 200`).
const DEBUG_PORT_WINDOW: u16 = 200;

/// The number of badges the allocator tries before it falls back to `ZZ`.
const BADGE_CANDIDATES: usize = 702;

/// The badge used when every default badge is taken.
const FALLBACK_BADGE: &str = "ZZ";

/// How long the fallback stop waits for a `SIGKILL` to be honoured.
const FALLBACK_KILL_WAIT: Duration = Duration::from_secs(5);

/// How often the fallback stop looks at the process again.
const FALLBACK_POLL: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// Seams
// ---------------------------------------------------------------------------

/// Starts and stops browser processes.
///
/// The manager never touches `tokio::process` itself: it asks the launcher, so
/// a test can run the whole lifecycle without a browser (ruling C).
pub trait Launcher: Send + Sync {
    /// Start the process the plan describes.
    fn spawn<'a>(&'a self, plan: &'a LaunchPlan) -> BoxFuture<'a, Result<BrowserProcess>>;

    /// Stop `process`, waiting at most `timeout` for it to exit.
    fn stop<'a>(
        &'a self,
        process: &'a mut BrowserProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<()>>;
}

/// The production launcher: `crate::process` does the work.
pub struct ProcessLauncher;

impl Launcher for ProcessLauncher {
    fn spawn<'a>(&'a self, plan: &'a LaunchPlan) -> BoxFuture<'a, Result<BrowserProcess>> {
        Box::pin(async move { spawn_browser(plan).await })
    }

    fn stop<'a>(
        &'a self,
        process: &'a mut BrowserProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { stop_browser(process, timeout).await })
    }
}

/// Lists the browsers this host can start.
pub trait RuntimeProvider: Send + Sync {
    /// The runtimes to offer, in discovery order.
    fn runtimes<'a>(&'a self) -> BoxFuture<'a, Vec<BrowserRuntime>>;
}

/// The production runtime provider: probes the machine.
pub struct DiscoveredRuntimes {
    runtimes_dir: PathBuf,
}

impl DiscoveredRuntimes {
    /// Probe `runtimes_dir` for managed Chrome for Testing builds.
    pub fn new(runtimes_dir: PathBuf) -> Self {
        Self { runtimes_dir }
    }
}

impl RuntimeProvider for DiscoveredRuntimes {
    fn runtimes<'a>(&'a self) -> BoxFuture<'a, Vec<BrowserRuntime>> {
        Box::pin(async move { discover_runtimes(&self.runtimes_dir).await })
    }
}

/// Brings the window of an instance to the front.
///
/// Linux has no portable way to focus another application's window, so the
/// manager does not try: the GUI (task 13) injects a handler. The default
/// handler does nothing and succeeds (ruling C).
pub type FocusHandler = Arc<dyn Fn(&BrowserInstance) -> Result<()> + Send + Sync>;

/// The default focus handler: nothing to do, and nothing failed.
pub fn no_focus() -> FocusHandler {
    Arc::new(|_: &BrowserInstance| Ok(()))
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// What the caller asked for: a new instance, or a history one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenRequest {
    /// Restore this history instance. Mutually exclusive with the fields below.
    pub instance_id: Option<String>,
    /// Start page of a new instance.
    pub url: Option<String>,
    /// Runtime of a new instance.
    pub runtime_id: Option<String>,
    /// Send a new instance through the configured proxy preset.
    pub use_proxy: bool,
}

/// The instance that was started, and what the caller should tell its user.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenOutcome {
    /// The instance as it was recorded.
    pub instance: BrowserInstance,
    /// `"starting"`, the wording macOS uses.
    pub launch_status: &'static str,
}

// ---------------------------------------------------------------------------
// The manager
// ---------------------------------------------------------------------------

/// The lifecycle of the browser instances.
///
/// Only this object owns the live `BrowserProcess` values (ruling B): the MCP
/// endpoint and the GUI go through it, so a process can never be leaked or
/// stopped twice, and the record in `instances.json` always describes what is
/// actually running.
pub struct InstanceManager {
    paths: AppPaths,
    store: Arc<InstanceStore>,
    settings: SettingsStore,
    log: Arc<DiagnosticLog>,
    launcher: Arc<dyn Launcher>,
    runtimes: Arc<dyn RuntimeProvider>,
    focus: FocusHandler,
    /// Set while a launch is in flight; the same mutex macOS calls `isLaunching`.
    launching: AtomicBool,
    /// The live handles, keyed by instance id.
    processes: Mutex<HashMap<String, BrowserProcess>>,
}

impl InstanceManager {
    /// Build the manager the application uses.
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        paths: AppPaths,
        store: Arc<InstanceStore>,
        settings: SettingsStore,
        log: Arc<DiagnosticLog>,
    ) -> Arc<Self> {
        let runtimes = Arc::new(DiscoveredRuntimes::new(paths.runtimes_dir.clone()));
        Self::with_dependencies(
            paths,
            store,
            settings,
            log,
            Arc::new(ProcessLauncher),
            runtimes,
            no_focus(),
        )
    }

    /// Build a manager with explicit seams (tests inject a fake launcher).
    pub fn with_dependencies(
        paths: AppPaths,
        store: Arc<InstanceStore>,
        settings: SettingsStore,
        log: Arc<DiagnosticLog>,
        launcher: Arc<dyn Launcher>,
        runtimes: Arc<dyn RuntimeProvider>,
        focus: FocusHandler,
    ) -> Arc<Self> {
        Arc::new(Self {
            paths,
            store,
            settings,
            log,
            launcher,
            runtimes,
            focus,
            launching: AtomicBool::new(false),
            processes: Mutex::new(HashMap::new()),
        })
    }

    /// The browsers this host can start, in discovery order.
    pub async fn runtimes(&self) -> Vec<BrowserRuntime> {
        self.runtimes.runtimes().await
    }

    /// The running instances, or the whole history when `include_history`.
    pub fn list(&self, include_history: bool) -> Vec<BrowserInstance> {
        if include_history {
            return self.store.list();
        }
        self.store.running()
    }

    /// Start a new instance, or restore a history one.
    ///
    /// The rules and the error texts are macOS' (`MCPServer.openBrowser`):
    ///
    /// * `instance_id` may not be combined with the new-instance options;
    /// * `instance_id` may only restore an instance that is not running;
    /// * `runtime_id` must be a UUID of a runtime this host has;
    /// * `use_proxy` needs a usable proxy preset;
    /// * one launch at a time;
    /// * the identity badge may not belong to a running instance.
    pub async fn open(&self, request: OpenRequest) -> Result<OpenOutcome> {
        match request.instance_id.as_deref() {
            Some(instance_id) => self.restore(instance_id, &request).await,
            None => self.create(request).await,
        }
    }

    /// Stop an instance.
    ///
    /// Stopping something that is not running succeeds: the callers retry
    /// (`stop_browser_instance` is expected to be idempotent, ruling E).
    pub async fn stop(&self, id: &str, timeout: Duration) -> Result<()> {
        let Some(instance) = self.find(id) else {
            return Ok(());
        };
        let key = instance.id.clone();
        let handle = self.processes.lock().await.remove(&key);
        if let Some(mut process) = handle {
            if let Err(error) = self.launcher.stop(&mut process, timeout).await {
                self.processes.lock().await.insert(key, process);
                return Err(error);
            }
            return self.mark_stopped(&instance);
        }
        if instance.status != InstanceStatus::Running {
            return Ok(());
        }
        // No live handle: the browser outlived a previous run of the app.
        if let Some(pid) = instance.process_id {
            if process_owns_profile(pid, &instance.profile_path) {
                signal_until_gone(pid, timeout).await?;
            } else {
                // The pid is gone, or it was handed to an unrelated process
                // since the record was written. A pid alone is no proof, so no
                // signal is sent.
                self.log.info(
                    "instance.stop",
                    format!(
                        "instance={}; pid={pid} 进程已不存在或已被复用，未发信号",
                        instance.id
                    ),
                );
            }
        }
        self.mark_stopped(&instance)
    }

    /// Bring the window of a running instance to the front.
    pub async fn focus(&self, id: &str) -> Result<()> {
        let canonical = canonical_id(id, "instance_id")?;
        let instance = self
            .find(&canonical)
            .filter(|instance| instance.status == InstanceStatus::Running);
        let Some(instance) = instance else {
            bail!("running browser instance was not found");
        };
        (self.focus)(&instance)
    }

    // -- restoring ---------------------------------------------------------

    async fn restore(&self, raw_id: &str, request: &OpenRequest) -> Result<OpenOutcome> {
        if request.url.is_some() || request.runtime_id.is_some() || request.use_proxy {
            bail!("instance_id cannot be combined with new-instance options");
        }
        let id = canonical_id(raw_id, "instance_id")?;
        let _guard = self.begin_launch()?;
        let settings = self.read_settings()?;
        let history = self
            .store
            .list()
            .into_iter()
            .find(|instance| instance.id == id && instance.status != InstanceStatus::Running)
            .ok_or_else(|| anyhow!("stopped browser instance was not found"))?;
        // The snapshot is what the instance was launched with; a snapshot this
        // build cannot read falls back to the current settings, like macOS.
        let mut configuration =
            serde_json::from_value::<LaunchSettings>(history.settings_snapshot.clone())
                .unwrap_or_else(|_| settings.clone());
        if !configuration.proxy_server.trim().is_empty()
            && configuration.proxy_username == settings.preset_proxy_username
            && configuration
                .proxy_password
                .as_deref()
                .map(str::is_empty)
                .unwrap_or(true)
        {
            // The credential is not part of the snapshot (it is never
            // serialized), so a restore of a preset-proxy instance takes it
            // from the preset again — as macOS does.
            configuration.proxy_password = Some(settings.preset_proxy_password.clone());
        }
        let mode = history.mode.clone();
        let badge = history.identity_badge.clone();
        let runtimes = self.runtimes().await;
        let instance = self
            .start(
                runtimes.as_slice(),
                configuration,
                &mode,
                &badge,
                Some(&history),
            )
            .await?;
        Ok(OpenOutcome {
            instance,
            launch_status: STARTING,
        })
    }

    // -- creating ----------------------------------------------------------

    async fn create(&self, request: OpenRequest) -> Result<OpenOutcome> {
        let settings = self.read_settings()?;
        let url = match request.url.as_deref().map(str::trim) {
            Some(url) if !allowed_start_url(url) => {
                bail!("url must use http, https, chrome, or about")
            }
            Some(url) => Some(url.to_string()),
            None => None,
        };
        let requested_runtime = match request.runtime_id.as_deref() {
            Some(raw) => Some(canonical_id(raw, "runtime_id")?),
            None => None,
        };
        let _guard = self.begin_launch()?;
        let mut configuration = quick_launch_configuration(&settings, request.use_proxy)?;
        let runtimes = self.runtimes().await;
        if let Some(runtime_id) = requested_runtime {
            if !runtimes
                .iter()
                .any(|runtime| runtime.id.eq_ignore_ascii_case(&runtime_id))
            {
                bail!("runtime_id was not found");
            }
            configuration.default_runtime_id = Some(parse_uuid(&runtime_id)?);
        }
        if let Some(url) = url {
            configuration.home_url = url;
        }
        // A new instance always starts in quick mode, like macOS
        // `store.launch(mode: .quick, customSettings:)`, and asks for the next
        // free badge.
        let instance = self
            .start(runtimes.as_slice(), configuration, "quick", "", None)
            .await?;
        Ok(OpenOutcome {
            instance,
            launch_status: STARTING,
        })
    }

    // -- the launch itself -------------------------------------------------

    /// Turn a configuration into a running instance plus its record.
    ///
    /// This is the port of macOS `InstanceStore.launch` and
    /// `BrowserLauncher.launch`: resolve the runtime, allocate the badge,
    /// resolve the profile and the debugging port, build the plan, spawn, and
    /// record the facts.
    async fn start(
        &self,
        runtimes: &[BrowserRuntime],
        configuration: LaunchSettings,
        mode: &str,
        requested_badge: &str,
        history: Option<&BrowserInstance>,
    ) -> Result<BrowserInstance> {
        // macOS replaces the configuration for an isolated instance with a
        // fresh one that only keeps the runtime and the profile root.
        let mut configuration = if mode == ISOLATED_MODE {
            isolated_configuration(&configuration)
        } else {
            configuration
        };
        if let Some(history) = history {
            configuration.default_runtime_id = Some(parse_uuid(&history.runtime_id)?);
            configuration.home_url = history.start_url.clone();
        }
        let runtime = pick_runtime(runtimes, configuration.default_runtime_id)?;
        let badge = self.allocate_badge(requested_badge)?;
        let id = match history {
            Some(history) => history.id.clone(),
            None => Uuid::new_v4().to_string().to_uppercase(),
        };
        let profile = match history {
            Some(history) => PathBuf::from(&history.profile_path),
            None => profile_root(&self.paths, &configuration).join(&id),
        };
        // The profile holds cookies and logins, so it is created private
        // (mode 0700) instead of with whatever the umask allows.
        crate::fsutil::create_private_dir(&profile)
            .map_err(|error| anyhow!("无法创建浏览器配置目录：{}（{error}）", profile.display()))?;
        let start = MIN_DEBUG_PORT.max(configuration.debug_port);
        // Saturated on purpose: a configured port of 65535 must produce an
        // empty range (and an error) instead of an overflow panic.
        let limit = start
            .saturating_add(DEBUG_PORT_WINDOW)
            .max(start.saturating_add(1));
        let debug_port = allocate_debug_port(start, limit).await?;
        let isolated = mode == ISOLATED_MODE;
        // A restore always continues the session.
        //
        // macOS climbs down here for an instance that authenticates to a
        // proxy (`!usesProxyAuthentication`): its proxy-auth extension injects
        // the credential when the session is *not* restored, so restoring
        // would land the user on the login page. That extension has no
        // counterpart on Linux — the credential never reaches the browser, the
        // argv only carries `scheme://host:port` — so the exception has no
        // meaning here and is deliberately not ported: copying it would only
        // drop proxy users on the start page after a restore.
        let input = LaunchArgsInput {
            profile_path: profile.clone(),
            debug_port,
            proxy_server: configuration.proxy_server.trim().to_string(),
            extensions: Vec::new(),
            runtime_kind: runtime.kind,
            runtime_version: runtime.version.clone(),
            restore_last_session: history.is_some(),
            additional_flags: configuration.additional_flags.clone(),
            identity_badge: badge.clone(),
            home_url: configuration.home_url.clone(),
            ignore_certificate_errors: configuration.ignore_certificate_errors,
            use_test_type: configuration.use_test_type,
            restrict_web_rtc: configuration.restrict_web_rtc,
            disable_notifications: configuration.disable_notifications,
            isolated,
        };
        let plan = build_launch_plan(runtime.executable_path.clone(), &input, debug_port)?;
        let start_url = configuration.home_url.clone();
        // `started_at` is the moment of the attempt: a failed attempt keeps its
        // place in the history of its badge (see `InstanceStore`).
        let now = format_timestamp(&Utc::now());
        let ordinal = self.store.list().len() + 1;
        let facts = LaunchedFacts {
            id,
            name: match history {
                Some(history) => history.name.clone(),
                None => format!("浏览器实例 {ordinal}"),
            },
            runtime,
            mode: mode.to_string(),
            debug_port,
            profile_path: profile.to_string_lossy().into_owned(),
            start_url,
            started_at: now,
            identity_badge: badge,
        };
        // The log line names the facts, never the argv and never a credential
        // (ruling F).
        self.log.info(
            "instance.launch",
            format!(
                "requested runtime={}; version={}; mode={mode}; proxy={}; plugins={}; restoring={}",
                runtime.name,
                runtime.version,
                !configuration.proxy_server.trim().is_empty(),
                configuration.default_plugin_ids.len(),
                history.is_some()
            ),
        );
        let snapshot = serde_json::to_value(&configuration)
            .map_err(|error| anyhow!("无法记录启动设置：{error}"))?;
        match self.launcher.spawn(&plan).await {
            Ok(process) => {
                let pid = process.pid;
                self.processes
                    .lock()
                    .await
                    .insert(facts.id.clone(), process);
                let instance = facts.into_instance(history, Some(pid), snapshot);
                if let Err(error) = self.store.upsert(instance.clone()) {
                    // The store keeps the record in its memory even when the
                    // write fails, so the memory would report an instance that
                    // is running while the browser is about to die. The record
                    // becomes a `failed` one instead (ruling E: a failed
                    // attempt stays in the history and tells the truth).
                    let mut failed = instance.clone();
                    failed.status = InstanceStatus::Failed;
                    failed.process_id = None;
                    if let Err(mark_error) = self.store.upsert(failed) {
                        self.log.error(
                            "instance.launch",
                            format!(
                                "could not mark the unrecorded instance as failed; error={mark_error}"
                            ),
                        );
                    }
                    // A browser whose record could not be written is
                    // unreachable: `stop` finds instances through the store, so
                    // the handle is taken back and the process is stopped here
                    // instead of being left running until the manager drops.
                    if let Some(mut process) = self.processes.lock().await.remove(&instance.id) {
                        let stopped = self.launcher.stop(&mut process, FALLBACK_KILL_WAIT).await;
                        if let Err(stop_error) = stopped {
                            self.log.error(
                                "instance.launch",
                                format!("could not stop the unrecorded process; pid={pid}; error={stop_error}"),
                            );
                        }
                    }
                    return Err(anyhow!("{error}"));
                }
                self.log.info(
                    "instance.launch",
                    format!(
                        "process created; instance={}; pid={pid}; debugPort={debug_port}",
                        instance.id
                    ),
                );
                Ok(instance)
            }
            Err(error) => {
                // Ruling E: the attempt is kept as a `failed` history entry so
                // the GUI can show what happened, and the error still reaches
                // the caller.
                let instance = facts.into_instance(history, None, snapshot);
                if let Err(store_error) = self.store.upsert(instance) {
                    self.log.error(
                        "instance.launch",
                        format!("could not record the failed launch; error={store_error}"),
                    );
                }
                self.log
                    .error("instance.launch", format!("spawn failed; error={error}"));
                Err(error)
            }
        }
    }

    // -- helpers -----------------------------------------------------------

    /// Open the single-launch gate, or explain that a launch is in flight.
    fn begin_launch(&self) -> Result<LaunchGuard<'_>> {
        if self
            .launching
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!("YTray is already starting a browser instance");
        }
        Ok(LaunchGuard {
            flag: &self.launching,
        })
    }

    /// The badge the new instance will own.
    fn allocate_badge(&self, requested: &str) -> Result<String> {
        let requested = requested.trim();
        let badge = if requested.is_empty() {
            self.next_available_badge()
        } else {
            normalize_badge(requested)?
        };
        if self
            .store
            .running()
            .iter()
            .any(|instance| instance.identity_badge == badge)
        {
            bail!("Dock 角标 {badge} 已被运行中的实例使用");
        }
        Ok(badge)
    }

    /// The first default badge no running instance uses (macOS 1…702, then ZZ).
    fn next_available_badge(&self) -> String {
        let used: Vec<String> = self
            .store
            .running()
            .into_iter()
            .map(|instance| instance.identity_badge)
            .collect();
        for ordinal in 1..=BADGE_CANDIDATES {
            let candidate = default_label(ordinal);
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        FALLBACK_BADGE.to_string()
    }

    fn read_settings(&self) -> Result<LaunchSettings> {
        self.settings
            .read()
            .map_err(|error| anyhow!("无法读取设置：{error}"))
    }

    /// The stored instance whose id matches `id`, whatever its case.
    fn find(&self, id: &str) -> Option<BrowserInstance> {
        self.store
            .list()
            .into_iter()
            .find(|instance| instance.id.eq_ignore_ascii_case(id))
    }

    /// Record that the instance is no longer running.
    fn mark_stopped(&self, instance: &BrowserInstance) -> Result<()> {
        let mut stopped = instance.clone();
        stopped.status = InstanceStatus::Stopped;
        stopped.process_id = None;
        self.store
            .upsert(stopped)
            .map_err(|error| anyhow!("{error}"))?;
        self.log.info(
            "instance.stop",
            format!("instance stopped; instance={}", instance.id),
        );
        Ok(())
    }
}

/// The mode macOS calls `LaunchMode.isolated`.
const ISOLATED_MODE: &str = "isolated";

/// Releases the single-launch gate, even when the launch failed.
struct LaunchGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// The facts a launch produces, before the process outcome is known.
struct LaunchedFacts<'a> {
    id: String,
    name: String,
    runtime: &'a BrowserRuntime,
    mode: String,
    debug_port: u16,
    profile_path: String,
    start_url: String,
    started_at: String,
    identity_badge: String,
}

impl LaunchedFacts<'_> {
    /// The history record: `running` with a pid, or `failed` without one.
    fn into_instance(
        self,
        history: Option<&BrowserInstance>,
        process_id: Option<u32>,
        settings_snapshot: serde_json::Value,
    ) -> BrowserInstance {
        let status = match process_id {
            Some(_) => InstanceStatus::Running,
            None => InstanceStatus::Failed,
        };
        BrowserInstance {
            id: self.id,
            name: self.name,
            runtime_id: self.runtime.id.clone(),
            runtime_name: self.runtime.name.clone(),
            runtime_version: self.runtime.version.clone(),
            runtime_kind: kind_name(self.runtime.kind).to_string(),
            runtime_source: source_name(self.runtime.source).to_string(),
            mode: self.mode,
            process_id,
            debug_port: self.debug_port,
            profile_path: self.profile_path,
            start_url: self.start_url,
            started_at: Some(self.started_at),
            status,
            last_screenshot_path: history
                .and_then(|instance| instance.last_screenshot_path.clone()),
            thumbnail_path: history.and_then(|instance| instance.thumbnail_path.clone()),
            thumbnail_updated_at: history
                .and_then(|instance| instance.thumbnail_updated_at.clone()),
            last_page_title: history.and_then(|instance| instance.last_page_title.clone()),
            last_page_url: history.and_then(|instance| instance.last_page_url.clone()),
            identity_badge: self.identity_badge,
            settings_snapshot,
            // The core cannot resolve plugin bundles, so a new instance loads
            // no plugin; a restore keeps the plugins the instance had. macOS
            // records the enabled plugins it was handed, which is empty here
            // too.
            plugin_ids: match history {
                Some(history) => history.plugin_ids.clone(),
                None => Vec::new(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (ported from macOS)
// ---------------------------------------------------------------------------

/// The identity badge of `ordinal`: A…Z, AA…AZ, BA… (`DockBadgeLabel`).
fn default_label(ordinal: usize) -> String {
    let mut value = ordinal.max(1);
    let mut label = String::new();
    while value > 0 {
        value -= 1;
        let letter = u8::try_from(value % 26).map(|index| b'A' + index);
        if let Ok(letter) = letter {
            label.insert(0, char::from(letter));
        }
        value /= 26;
    }
    label
}

/// A badge as the user typed it: trimmed, upper case, one or two letters.
fn normalize_badge(value: &str) -> Result<String> {
    let trimmed = value.trim().to_uppercase();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 2
        && trimmed.chars().all(|letter| letter.is_ascii_uppercase());
    if !valid {
        bail!("Dock 角标只能是 1–2 个英文字母");
    }
    Ok(trimmed)
}

/// Parse a required id argument, in the wording macOS uses.
fn canonical_id(raw: &str, field: &str) -> Result<String> {
    match Uuid::parse_str(raw.trim()) {
        Ok(id) => Ok(id.to_string().to_uppercase()),
        Err(_) => bail!("{field} is not a valid id"),
    }
}

/// Parse an id that is already known to be a UUID.
fn parse_uuid(raw: &str) -> Result<Uuid> {
    Uuid::parse_str(raw.trim()).map_err(|_| anyhow!("runtime_id is not a valid id"))
}

/// The runtime the instance uses: the requested one, else the first installed.
fn pick_runtime(runtimes: &[BrowserRuntime], requested: Option<Uuid>) -> Result<&BrowserRuntime> {
    let found = match requested {
        Some(id) => {
            let wanted = id.to_string();
            runtimes
                .iter()
                .find(|runtime| runtime.id.eq_ignore_ascii_case(&wanted))
        }
        None => runtimes.first(),
    };
    found.ok_or_else(|| {
        anyhow!("没有可用浏览器；请选择本机浏览器，或安装一个 Chrome for Testing 版本")
    })
}

/// Where the profile of a new instance lives (`resolveProfileRoot`).
fn profile_root(paths: &AppPaths, configuration: &LaunchSettings) -> PathBuf {
    let configured = configuration.profile_root_path.trim();
    if configured.is_empty() {
        return paths.profiles_dir.clone();
    }
    PathBuf::from(configured)
}

/// macOS `LaunchSettings(defaultRuntimeID:profileRootPath:)` for isolated mode.
fn isolated_configuration(configuration: &LaunchSettings) -> LaunchSettings {
    LaunchSettings {
        default_runtime_id: configuration.default_runtime_id,
        profile_root_path: configuration.profile_root_path.clone(),
        ..LaunchSettings::default()
    }
}

/// macOS `quickLaunchConfiguration(usePresetProxy:)`.
fn quick_launch_configuration(
    settings: &LaunchSettings,
    use_proxy: bool,
) -> Result<LaunchSettings> {
    let mut configuration = settings.clone();
    if use_proxy {
        let server = preset_proxy_server(settings)
            .ok_or_else(|| anyhow!("The configured proxy is invalid"))?;
        configuration.proxy_server = server;
        configuration.proxy_username = settings.preset_proxy_username.clone();
        configuration.proxy_password = Some(settings.preset_proxy_password.clone());
    } else {
        configuration.proxy_server = String::new();
        configuration.proxy_username = String::new();
        configuration.proxy_password = Some(String::new());
    }
    Ok(configuration)
}

/// The preset proxy as a `host:port` server string, when the preset is usable.
///
/// The validation is `settings::build_proxy_address`, the very function the
/// settings store uses to spell `presetProxyServer`: a preset that would produce
/// a broken `--proxy-server` fails loudly instead of reaching the browser, and
/// the two callers cannot drift apart (a copy here used to judge IPv6 hosts
/// differently).
fn preset_proxy_server(settings: &LaunchSettings) -> Option<String> {
    build_proxy_address(
        settings.preset_proxy_scheme,
        &settings.preset_proxy_host,
        settings.preset_proxy_port,
    )
}

/// macOS `isAllowedStartURL`: http/https with a host, or a chrome/about page.
fn allowed_start_url(value: &str) -> bool {
    if value.is_empty() || value.len() > 2048 {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => has_host(rest),
        "chrome" | "about" => true,
        _ => false,
    }
}

/// Whether the part after `scheme:` carries a non-empty host.
fn has_host(rest: &str) -> bool {
    let Some(rest) = rest.strip_prefix("//") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    !host.is_empty() && !host.starts_with(':')
}

/// The vocabulary `instances.json` uses for a runtime kind (macOS raw values).
fn kind_name(kind: BrowserKind) -> &'static str {
    match kind {
        BrowserKind::Chrome => "chrome",
        BrowserKind::ChromeBeta => "chromeBeta",
        BrowserKind::Chromium => "chromium",
        BrowserKind::Edge => "edge",
        BrowserKind::ChromeForTesting => "chromeForTesting",
    }
}

/// The vocabulary `instances.json` uses for a runtime source.
fn source_name(source: RuntimeSource) -> &'static str {
    match source {
        RuntimeSource::System => "system",
        RuntimeSource::Managed => "managed",
        RuntimeSource::Custom => "local",
    }
}

// ---------------------------------------------------------------------------
// Stopping a process the manager does not own
// ---------------------------------------------------------------------------

/// Stop the process `pid` even though the manager holds no handle for it.
///
/// This is the post-restart path of ruling E: the browser survived the app, so
/// only the recorded pid is left. The caller checks the identity of the process
/// first ([`process_owns_profile`]); a process that is already gone is success.
async fn signal_until_gone(pid: u32, timeout: Duration) -> Result<()> {
    if !process_is_alive(pid) {
        return Ok(());
    }
    send_signal(pid, libc::SIGTERM)?;
    if wait_until_gone(pid, timeout).await {
        return Ok(());
    }
    send_signal(pid, libc::SIGKILL)?;
    if wait_until_gone(pid, FALLBACK_KILL_WAIT).await {
        return Ok(());
    }
    bail!(
        "浏览器进程未在 {} 秒后退出：pid={pid}",
        FALLBACK_KILL_WAIT.as_secs()
    )
}

/// Whether `pid` is the browser of the instance that owns `profile_path`.
///
/// `instances.json` outlives a reboot, so a recorded pid may name an unrelated
/// process by now (the browser is gone, its pid was reused). The identity of a
/// browser is its command line: this manager starts every instance with
/// `--user-data-dir=<profile>`, and the profile is unique to the instance, so a
/// process that does not carry that exact argument is not ours.
///
/// A command line that cannot be read (no `/proc/<pid>`, no permission to read
/// it) is treated as "not ours": a signal needs a positive identification.
fn process_owns_profile(pid: u32, profile_path: &str) -> bool {
    let wanted = profile_path.trim();
    if wanted.is_empty() {
        return false;
    }
    let Ok(command_line) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    // The arguments are NUL separated; an unreadable argument is skipped.
    command_line
        .split(|byte| *byte == 0)
        .filter_map(|argument| std::str::from_utf8(argument).ok())
        .filter_map(|argument| argument.strip_prefix("--user-data-dir="))
        .any(|value| value == wanted)
}

/// Poll `pid` until it exits or `timeout` elapses.
async fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while process_is_alive(pid) {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(FALLBACK_POLL).await;
    }
    true
}

/// Whether `pid` names a process that is still around.
///
/// A zombie (`Z`) counts as gone: it has exited and only waits to be reaped,
/// which is not something this process can do for a non-child.
fn process_is_alive(pid: u32) -> bool {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(_) => return false,
    };
    // The state is the field after the parenthesised command name, which may
    // itself contain spaces and parentheses.
    let state = match stat.rsplit_once(')') {
        Some((_, rest)) => rest.trim_start().chars().next(),
        None => None,
    };
    matches!(state, Some(state) if state != 'Z')
}

/// Send `signal` to `pid`; a process that is already gone is not an error.
fn send_signal(pid: u32, signal: libc::c_int) -> Result<()> {
    let pid =
        libc::pid_t::try_from(pid).map_err(|error| anyhow!("无法把进程号转换为 pid_t：{error}"))?;
    // SAFETY: `kill` is called with a process id and a signal number only;
    // there is no pointer to invalidate, and a stale pid can at worst fail.
    let answer = unsafe { libc::kill(pid, signal) };
    if answer == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    bail!("无法向进程 {pid} 发送信号 {signal}：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex as StdMutex;

    use crate::instances::{format_timestamp, BrowserInstance, InstanceStatus, InstanceStore};
    use crate::paths::AppPaths;
    use crate::runtime::discovery::{BrowserKind, BrowserRuntime, RuntimeSource};
    use crate::settings::{LaunchSettings, SettingsStore};
    use chrono::Utc;
    use uuid::Uuid;

    // ---------------------------------------------------------------------
    // Test doubles
    // ---------------------------------------------------------------------

    /// State of the fake launcher, so a test can inspect and steer it.
    #[derive(Default)]
    struct FakeLauncherState {
        plans: Vec<LaunchPlan>,
        stopped: Vec<u32>,
        failing: bool,
        entered: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    /// A launcher that spawns `/bin/sh -c "sleep 30"` instead of a browser.
    ///
    /// Nothing here needs Chrome, a display or the network: the child process
    /// is a plain sleep that the manager can signal like any other process.
    #[derive(Default)]
    struct FakeLauncher {
        state: StdMutex<FakeLauncherState>,
    }

    impl FakeLauncher {
        fn plans(&self) -> Vec<LaunchPlan> {
            match self.state.lock() {
                Ok(state) => state.plans.clone(),
                Err(error) => panic!("fake launcher state is poisoned: {error}"),
            }
        }

        fn stopped(&self) -> Vec<u32> {
            match self.state.lock() {
                Ok(state) => state.stopped.clone(),
                Err(error) => panic!("fake launcher state is poisoned: {error}"),
            }
        }

        fn fail(&self) {
            if let Ok(mut state) = self.state.lock() {
                state.failing = true;
            }
        }

        fn recover(&self) {
            if let Ok(mut state) = self.state.lock() {
                state.failing = false;
            }
        }

        /// Receive one message every time `spawn` is entered.
        fn watch(&self) -> tokio::sync::mpsc::UnboundedReceiver<()> {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            if let Ok(mut state) = self.state.lock() {
                state.entered = Some(sender);
            }
            receiver
        }

        /// Hold `spawn` until the semaphore gets a permit.
        fn gate(&self, semaphore: Arc<tokio::sync::Semaphore>) {
            if let Ok(mut state) = self.state.lock() {
                state.gate = Some(semaphore);
            }
        }
    }

    impl Launcher for FakeLauncher {
        fn spawn<'a>(
            &'a self,
            plan: &'a LaunchPlan,
        ) -> BoxFuture<'a, anyhow::Result<BrowserProcess>> {
            Box::pin(async move {
                let (entered, gate, failing) = match self.state.lock() {
                    Ok(state) => (state.entered.clone(), state.gate.clone(), state.failing),
                    Err(error) => panic!("fake launcher state is poisoned: {error}"),
                };
                if let Some(entered) = entered {
                    let _ = entered.send(());
                }
                if let Some(gate) = gate {
                    if let Ok(permit) = gate.acquire().await {
                        drop(permit);
                    }
                }
                if failing {
                    anyhow::bail!(
                        "无法启动浏览器：{}（fake failure）",
                        plan.executable.display()
                    );
                }
                if let Ok(mut state) = self.state.lock() {
                    state.plans.push(plan.clone());
                }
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
                if let Ok(mut state) = self.state.lock() {
                    state.stopped.push(process.pid);
                }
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

    // ---------------------------------------------------------------------
    // Harness
    // ---------------------------------------------------------------------

    struct Harness {
        _dir: tempfile::TempDir,
        paths: AppPaths,
        manager: Arc<InstanceManager>,
        store: Arc<InstanceStore>,
        launcher: Arc<FakeLauncher>,
        runtime: BrowserRuntime,
    }

    fn harness() -> Harness {
        harness_with(LaunchSettings::default(), vec![sample_runtime()])
    }

    fn harness_with(settings: LaunchSettings, runtimes: Vec<BrowserRuntime>) -> Harness {
        harness_with_focus(settings, runtimes, Arc::new(|_: &BrowserInstance| Ok(())))
    }

    fn harness_with_focus(
        settings: LaunchSettings,
        runtimes: Vec<BrowserRuntime>,
        focus: FocusHandler,
    ) -> Harness {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        std::fs::create_dir_all(&paths.data_dir).expect("the data directory");
        let settings_store = SettingsStore::new(&paths.settings_file);
        settings_store.save(&settings).expect("the settings file");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        let log = Arc::new(crate::diagnostics::DiagnosticLog::new(
            paths.logs_dir.clone(),
        ));
        let launcher = Arc::new(FakeLauncher::default());
        let runtime = runtimes.first().cloned().expect("one runtime");
        let manager = InstanceManager::with_dependencies(
            paths.clone(),
            store.clone(),
            SettingsStore::new(&paths.settings_file),
            log,
            launcher.clone(),
            Arc::new(FixedRuntimes(runtimes)),
            focus,
        );
        Harness {
            _dir: dir,
            paths,
            manager,
            store,
            launcher,
            runtime,
        }
    }

    fn uuid() -> String {
        Uuid::new_v4().to_string().to_uppercase()
    }

    fn request() -> OpenRequest {
        OpenRequest {
            instance_id: None,
            url: None,
            runtime_id: None,
            use_proxy: false,
        }
    }

    fn record(id: &str, status: InstanceStatus, badge: &str) -> BrowserInstance {
        let mut instance = BrowserInstance::sample(id);
        instance.status = status;
        instance.identity_badge = badge.to_string();
        instance.process_id = if status == InstanceStatus::Running {
            Some(4242)
        } else {
            None
        };
        instance
    }

    /// Read every diagnostic log line the manager wrote.
    fn log_text(paths: &AppPaths) -> String {
        let mut text = String::new();
        let Ok(entries) = std::fs::read_dir(&paths.logs_dir) else {
            return text;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) == Some("log") {
                if let Ok(contents) = std::fs::read_to_string(&path) {
                    text.push_str(&contents);
                }
            }
        }
        text
    }

    /// A child process that spawns a browser-shaped command line and waits for
    /// `--user-data-dir` to become readable.
    ///
    /// Between `fork` and `exec` the kernel shows an *empty* `/proc/<pid>/cmdline`
    /// for the new child, so a test that stops the pid immediately after
    /// `spawn` would race the exec. A real recorded pid has long since exec'd,
    /// so the wait belongs in the test, not in the identity check.
    #[cfg(target_os = "linux")]
    fn wait_for_profile_argument(pid: u32, profile: &str) {
        let wanted = format!("--user-data-dir={profile}");
        for _ in 0..500 {
            if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
                if bytes
                    .split(|byte| *byte == 0)
                    .any(|argument| argument == wanted.as_bytes())
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the child never showed {wanted} on its command line");
    }

    // ---------------------------------------------------------------------
    // Opening a new instance
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn open_starts_a_browser_and_records_a_running_instance() {
        // The window starts at the requested port, so the first free port of
        // `19122..19322` is handed out. A private window keeps the assertion
        // deterministic: the allocator probes a port by binding and releasing
        // it, so a parallel test holding the default 9222 for that instant
        // would shift this instance to the next port.
        let harness = harness_with(
            LaunchSettings {
                debug_port: 19122,
                ..LaunchSettings::default()
            },
            vec![sample_runtime()],
        );
        let outcome = harness.manager.open(request()).await.expect("the open");
        assert_eq!(outcome.launch_status, "starting");
        let instance = &outcome.instance;
        assert_eq!(instance.status, InstanceStatus::Running);
        assert!(
            instance.process_id.is_some(),
            "a running instance has a pid"
        );
        assert_eq!(instance.debug_port, 19122);
        assert_eq!(instance.identity_badge, "A");
        assert_eq!(instance.mode, "quick");
        // The profile keeps cookies, so it is created private (0700).
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = std::fs::metadata(&instance.profile_path).expect("the profile");
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o700,
                "the profile directory is private"
            );
        }
        assert_eq!(instance.start_url, "chrome://newtab");
        assert_eq!(instance.runtime_id, harness.runtime.id);
        assert_eq!(instance.name, "浏览器实例 1");
        let started_at = instance.started_at.clone().expect("a start time");
        assert_eq!(started_at.len(), 20, "the timestamp has the fixed format");
        assert!(started_at.ends_with('Z'), "the timestamp is UTC");
        assert!(instance
            .profile_path
            .starts_with(&harness.paths.profiles_dir.to_string_lossy().into_owned()));
        // The instance is persisted, not just returned.
        let reloaded = InstanceStore::load(&harness.paths.instances_file).expect("the file");
        let stored = reloaded.list();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, instance.id);
        assert_eq!(stored[0].status, InstanceStatus::Running);
        assert_eq!(stored[0].process_id, instance.process_id);
        // The launcher received the plan the instance describes.
        let plans = harness.launcher.plans();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].debug_port, instance.debug_port);
        assert!(plans[0]
            .args
            .contains(&format!("--user-data-dir={}", instance.profile_path)));
        assert!(plans[0]
            .args
            .contains(&format!("--remote-debugging-port={}", instance.debug_port)));
    }

    #[tokio::test]
    async fn open_records_the_runtime_facts_of_the_instance() {
        let harness = harness();
        let outcome = harness.manager.open(request()).await.expect("the open");
        assert_eq!(outcome.instance.runtime_name, "Google Chrome");
        assert_eq!(outcome.instance.runtime_version, "126.0.6478.127");
        assert_eq!(outcome.instance.runtime_kind, "chrome");
        assert_eq!(outcome.instance.runtime_source, "system");
        // The file uses the macOS vocabulary, so both apps read the same words.
        let text = std::fs::read_to_string(&harness.paths.instances_file).expect("the file");
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(json["instances"][0]["runtimeKind"], "chrome");
        assert_eq!(json["instances"][0]["runtimeSource"], "system");
        assert_eq!(json["instances"][0]["status"], "running");
    }

    #[tokio::test]
    async fn open_gives_every_instance_its_own_badge_and_profile() {
        let harness = harness();
        let first = harness.manager.open(request()).await.expect("the first");
        let second = harness.manager.open(request()).await.expect("the second");
        assert_eq!(first.instance.identity_badge, "A");
        assert_eq!(second.instance.identity_badge, "B");
        assert_ne!(first.instance.profile_path, second.instance.profile_path);
        assert_ne!(first.instance.id, second.instance.id);
        assert_eq!(second.instance.name, "浏览器实例 2");
    }

    #[tokio::test]
    async fn open_uses_the_requested_url_and_runtime() {
        let harness = harness();
        let outcome = harness
            .manager
            .open(OpenRequest {
                url: Some("  https://example.com/path  ".to_string()),
                runtime_id: Some(harness.runtime.id.to_uppercase()),
                ..request()
            })
            .await
            .expect("the open");
        assert_eq!(outcome.instance.start_url, "https://example.com/path");
        assert_eq!(
            harness.launcher.plans()[0]
                .args
                .last()
                .map(String::as_str)
                .unwrap_or_default(),
            "https://example.com/path"
        );
    }

    #[tokio::test]
    async fn open_refuses_a_url_that_is_not_a_start_url() {
        let harness = harness();
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
            "example.com",
            "",
        ] {
            let error = harness
                .manager
                .open(OpenRequest {
                    url: Some(url.to_string()),
                    ..request()
                })
                .await
                .expect_err("the url is refused");
            assert_eq!(
                error.to_string(),
                "url must use http, https, chrome, or about",
                "url {url:?}"
            );
        }
        assert!(harness.launcher.plans().is_empty());
    }

    // ---------------------------------------------------------------------
    // Argument validation (macOS `openBrowser`)
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn instance_id_cannot_be_combined_with_new_instance_options() {
        let harness = harness();
        let id = uuid();
        for extra in [
            OpenRequest {
                instance_id: Some(id.clone()),
                url: Some("https://example.com".to_string()),
                ..request()
            },
            OpenRequest {
                instance_id: Some(id.clone()),
                runtime_id: Some(Uuid::new_v4().to_string()),
                ..request()
            },
            OpenRequest {
                instance_id: Some(id.clone()),
                use_proxy: true,
                ..request()
            },
        ] {
            let error = harness.manager.open(extra).await.expect_err("the refusal");
            assert_eq!(
                error.to_string(),
                "instance_id cannot be combined with new-instance options"
            );
        }
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn open_rejects_a_runtime_id_that_is_not_a_uuid() {
        let harness = harness();
        let error = harness
            .manager
            .open(OpenRequest {
                runtime_id: Some("not-a-uuid".to_string()),
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "runtime_id is not a valid id");
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn open_rejects_a_runtime_id_this_host_does_not_have() {
        let harness = harness();
        let error = harness
            .manager
            .open(OpenRequest {
                runtime_id: Some(Uuid::new_v4().to_string()),
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "runtime_id was not found");
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn open_refuses_use_proxy_without_a_valid_preset() {
        let settings = LaunchSettings {
            preset_proxy_host: String::new(),
            ..LaunchSettings::default()
        };
        let harness = harness_with(settings, vec![sample_runtime()]);
        let error = harness
            .manager
            .open(OpenRequest {
                use_proxy: true,
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "The configured proxy is invalid");
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn open_hands_the_preset_proxy_to_the_browser_without_logging_it() {
        let settings = LaunchSettings {
            preset_proxy_host: "127.0.0.1".to_string(),
            preset_proxy_port: 8083,
            preset_proxy_username: "alice".to_string(),
            preset_proxy_password: "s3cret-proxy".to_string(),
            ..LaunchSettings::default()
        };
        let harness = harness_with(settings, vec![sample_runtime()]);
        let outcome = harness
            .manager
            .open(OpenRequest {
                use_proxy: true,
                ..request()
            })
            .await
            .expect("the open");
        let plan = harness.launcher.plans().remove(0);
        assert!(plan
            .args
            .contains(&"--proxy-server=http://127.0.0.1:8083".to_string()));
        // The credential never reaches the argv of the browser...
        assert!(!plan
            .args
            .iter()
            .any(|argument| argument.contains("s3cret-proxy")));
        // ...nor the diagnostic log...
        let text = log_text(&harness.paths);
        assert!(text.contains("instance.launch"), "the launch was logged");
        assert!(!text.contains("s3cret-proxy"), "no credential in the log");
        assert!(!text.contains("--proxy-server"), "no argv in the log");
        // ...nor the snapshot that is persisted.
        assert!(outcome.instance.settings_snapshot["proxyServer"]
            .as_str()
            .is_some_and(|value| value.contains("127.0.0.1:8083")));
        assert!(outcome
            .instance
            .settings_snapshot
            .get("proxyPassword")
            .is_none());
    }

    /// The manager does not judge a proxy preset on its own: the address it
    /// hands to the browser is the address the settings store builds, so an
    /// IPv6 host is spelled the same way in both places.
    ///
    /// The host `1::2::3` is the interesting one. It is not a valid IPv6
    /// address, but the shared rule accepts every host that looks like a
    /// bracketed IPv6 literal, so a second and stricter validator inside the
    /// manager would refuse the preset (or hand the browser an address the
    /// settings store would never build).
    #[tokio::test]
    async fn the_preset_proxy_of_an_ipv6_host_is_the_address_the_settings_store_builds() {
        for (host, expected) in [
            ("::1", "http://[::1]:8080"),
            ("[::1]", "http://[::1]:8080"),
            ("1::2::3", "http://[1::2::3]:8080"),
        ] {
            let settings = LaunchSettings {
                preset_proxy_host: host.to_string(),
                preset_proxy_port: 8080,
                ..LaunchSettings::default()
            };
            let harness = harness_with(settings.clone(), vec![sample_runtime()]);
            harness
                .manager
                .open(OpenRequest {
                    use_proxy: true,
                    ..request()
                })
                .await
                .expect("the open");
            // The address the settings store builds is the expected one.
            let built = build_proxy_address(
                settings.preset_proxy_scheme,
                &settings.preset_proxy_host,
                settings.preset_proxy_port,
            )
            .expect("the preset is usable");
            assert_eq!(built, expected, "the settings store builds {expected}");
            let plan = harness.launcher.plans().remove(0);
            let argument = plan
                .args
                .iter()
                .find(|argument| argument.starts_with("--proxy-server="))
                .expect("the proxy argument")
                .clone();
            assert_eq!(
                argument,
                format!("--proxy-server={built}"),
                "the manager uses the address of the settings store: {host}"
            );
            assert_eq!(
                argument,
                format!("--proxy-server={expected}"),
                "the address of the preset: {host}"
            );
        }
    }

    // ---------------------------------------------------------------------
    // Identity badge
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn open_refuses_a_badge_a_running_instance_already_uses() {
        let harness = harness();
        harness
            .store
            .upsert(record(&uuid(), InstanceStatus::Running, "A"))
            .expect("the running instance");
        let stopped = uuid();
        let mut history = record(&stopped, InstanceStatus::Stopped, "A");
        history.runtime_id = harness.runtime.id.clone();
        history.profile_path = harness
            .paths
            .profiles_dir
            .join("stopped-profile")
            .display()
            .to_string();
        harness.store.upsert(history).expect("the stopped instance");
        let error = harness
            .manager
            .open(OpenRequest {
                instance_id: Some(stopped),
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "Dock 角标 A 已被运行中的实例使用");
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn the_badge_allocator_skips_the_badges_in_use() {
        let harness = harness();
        harness
            .store
            .upsert(record(&uuid(), InstanceStatus::Running, "A"))
            .expect("the running instance");
        harness
            .store
            .upsert(record(&uuid(), InstanceStatus::Running, "B"))
            .expect("the running instance");
        let outcome = harness.manager.open(request()).await.expect("the open");
        assert_eq!(outcome.instance.identity_badge, "C");
    }

    // ---------------------------------------------------------------------
    // Restoring a history instance
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn open_restores_a_stopped_history_instance() {
        let harness = harness();
        let id = uuid();
        let mut history = record(&id, InstanceStatus::Stopped, "B");
        history.start_url = "https://example.com/restored".to_string();
        history.runtime_id = harness.runtime.id.clone();
        history.profile_path = harness
            .paths
            .profiles_dir
            .join("kept-profile")
            .to_string_lossy()
            .into_owned();
        history.last_page_title = Some("a page".to_string());
        harness.store.upsert(history.clone()).expect("the history");
        let outcome = harness
            .manager
            .open(OpenRequest {
                instance_id: Some(id.clone()),
                ..request()
            })
            .await
            .expect("the restore");
        assert_eq!(outcome.launch_status, "starting");
        assert_eq!(outcome.instance.id, id, "the instance keeps its id");
        assert_eq!(outcome.instance.status, InstanceStatus::Running);
        assert_eq!(outcome.instance.name, history.name, "the name is kept");
        assert_eq!(outcome.instance.identity_badge, "B", "the badge is kept");
        assert_eq!(
            outcome.instance.profile_path, history.profile_path,
            "the profile is kept"
        );
        assert_eq!(
            outcome.instance.last_page_title, history.last_page_title,
            "the last page facts are kept"
        );
        assert_eq!(outcome.instance.start_url, "https://example.com/restored");
        // A restore continues the session instead of reopening the start page.
        let plan = harness.launcher.plans().remove(0);
        assert!(plan.args.contains(&"--restore-last-session".to_string()));
        assert!(!plan
            .args
            .contains(&"https://example.com/restored".to_string()));
        assert!(plan
            .args
            .contains(&format!("--user-data-dir={}", history.profile_path)));
    }

    #[tokio::test]
    async fn open_restores_the_session_of_a_proxied_instance() {
        // macOS drops `--restore-last-session` for an instance that goes
        // through an authenticated proxy, because its proxy-auth extension
        // injects the credential only when no session is restored. Linux has no
        // such extension, so the exception is not ported: a proxied restore
        // continues the session like any other.
        let settings = LaunchSettings {
            preset_proxy_host: "127.0.0.1".to_string(),
            preset_proxy_port: 8083,
            preset_proxy_username: "alice".to_string(),
            preset_proxy_password: "s3cret-proxy".to_string(),
            ..LaunchSettings::default()
        };
        let harness = harness_with(settings, vec![sample_runtime()]);
        let id = uuid();
        let mut history = record(&id, InstanceStatus::Stopped, "B");
        history.runtime_id = harness.runtime.id.clone();
        history.profile_path = harness
            .paths
            .profiles_dir
            .join("proxied-profile")
            .to_string_lossy()
            .into_owned();
        // The snapshot of the previous run carries the proxy *and* the account:
        // exactly the shape macOS refuses to restore.
        history.settings_snapshot = serde_json::json!({
            "proxyServer": "http://127.0.0.1:8083",
            "proxyUsername": "alice",
        });
        harness.store.upsert(history).expect("the history");
        let outcome = harness
            .manager
            .open(OpenRequest {
                instance_id: Some(id),
                ..request()
            })
            .await
            .expect("the proxied restore");
        assert_eq!(outcome.instance.status, InstanceStatus::Running);
        let plan = harness.launcher.plans().remove(0);
        assert!(
            plan.args
                .contains(&"--proxy-server=http://127.0.0.1:8083".to_string()),
            "the restore keeps the proxy: {:?}",
            plan.args
        );
        assert!(
            plan.args.contains(&"--restore-last-session".to_string()),
            "a proxied restore continues the session: {:?}",
            plan.args
        );
    }

    #[tokio::test]
    async fn a_new_instance_does_not_restore_the_last_session() {
        // The other direction of the flag: with no history there is no session
        // to continue, so the browser must open the start page.
        let harness = harness();
        harness.manager.open(request()).await.expect("the open");
        let plan = harness.launcher.plans().remove(0);
        assert!(
            !plan.args.contains(&"--restore-last-session".to_string()),
            "a new instance starts at its start page: {:?}",
            plan.args
        );
    }

    #[tokio::test]
    async fn open_refuses_to_restore_a_running_instance() {
        let harness = harness();
        let id = uuid();
        harness
            .store
            .upsert(record(&id, InstanceStatus::Running, "A"))
            .expect("the running instance");
        let error = harness
            .manager
            .open(OpenRequest {
                instance_id: Some(id),
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "stopped browser instance was not found");
        assert!(harness.launcher.plans().is_empty());
    }

    #[tokio::test]
    async fn open_refuses_an_instance_id_that_is_not_a_uuid() {
        let harness = harness();
        let error = harness
            .manager
            .open(OpenRequest {
                instance_id: Some("1-2-3".to_string()),
                ..request()
            })
            .await
            .expect_err("the refusal");
        assert_eq!(error.to_string(), "instance_id is not a valid id");
    }

    // ---------------------------------------------------------------------
    // One launch at a time
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn open_starts_only_one_instance_at_a_time() {
        let harness = harness();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let mut entered = harness.launcher.watch();
        harness.launcher.gate(gate.clone());
        let manager = harness.manager.clone();
        let first = tokio::spawn(async move { manager.open(request()).await });
        entered.recv().await.expect("the launcher was entered");
        let error = harness
            .manager
            .open(request())
            .await
            .expect_err("the second launch is refused");
        assert_eq!(
            error.to_string(),
            "YTray is already starting a browser instance"
        );
        gate.add_permits(1);
        let outcome = first
            .await
            .expect("the task")
            .expect("the first launch succeeds");
        assert_eq!(outcome.instance.status, InstanceStatus::Running);
        // The guard is released: the next launch is allowed again.
        harness
            .manager
            .open(request())
            .await
            .expect("the next open");
    }

    // ---------------------------------------------------------------------
    // Failure
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn open_records_a_failed_instance_when_the_spawn_fails() {
        let harness = harness();
        harness.launcher.fail();
        let error = harness
            .manager
            .open(request())
            .await
            .expect_err("the failure");
        assert!(
            error.to_string().contains("无法启动浏览器"),
            "the launcher context is kept: {error}"
        );
        let history = harness.store.list();
        assert_eq!(history.len(), 1, "the attempt is kept as history");
        assert_eq!(history[0].status, InstanceStatus::Failed);
        assert_eq!(history[0].process_id, None);
        // A failed attempt keeps its start time: that is what keeps the record
        // in the history of its badge (`InstanceStore::consolidate_history`
        // drops a record without one).
        let started_at = history[0]
            .started_at
            .clone()
            .expect("the failed attempt has a start time");
        assert_eq!(started_at.len(), 20, "the timestamp has the fixed format");
        assert!(started_at.ends_with('Z'), "the timestamp is UTC");
        let reloaded = InstanceStore::load(&harness.paths.instances_file).expect("the file");
        assert_eq!(reloaded.list()[0].status, InstanceStatus::Failed);
        assert!(
            reloaded.list()[0].started_at.is_some(),
            "the start time survives the file"
        );
        // The failed attempt does not block the next one.
        harness.launcher.recover();
        let outcome = harness
            .manager
            .open(request())
            .await
            .expect("the next open");
        assert_eq!(outcome.instance.status, InstanceStatus::Running);
        // Both the failure and the success are recorded.
        assert_eq!(harness.store.list().len(), 2);
    }

    /// A browser whose record cannot be written is unreachable: `stop` finds
    /// the instances through the store, so the manager stops the browser right
    /// away instead of leaving it running behind the back of the user.
    ///
    /// The store keeps its records in memory first and writes them afterwards,
    /// so a failing write leaves a `running` record behind unless the manager
    /// cleans it up: the store must not report an instance that is running
    /// while nothing runs.
    #[tokio::test]
    async fn open_stops_the_browser_when_the_record_cannot_be_written() {
        let harness = harness();
        // The instance file is a directory: every write fails with
        // `Is a directory (os error 21)`.
        std::fs::create_dir_all(&harness.paths.instances_file)
            .expect("a directory in place of the instance file");
        let error = harness
            .manager
            .open(request())
            .await
            .expect_err("the failing write");
        assert!(
            error.to_string().contains("cannot write the instance file"),
            "the failure keeps its context: {error}"
        );
        assert!(
            error.to_string().contains("Is a directory"),
            "the failure names the reason: {error}"
        );
        // The browser is stopped: the launcher was asked to stop it and the
        // process is gone.
        let stopped = harness.launcher.stopped();
        assert_eq!(stopped.len(), 1, "the browser was stopped: {stopped:?}");
        assert!(
            !crate::process::testutil::process_is_running(&stopped[0].to_string()),
            "the browser of the unrecorded instance is not left running"
        );
        // The store does not report a running instance any more.
        assert!(
            harness.manager.list(false).is_empty(),
            "an instance that does not run is not reported as running"
        );
        let history = harness.store.list();
        assert_eq!(history.len(), 1, "the attempt is kept as history");
        assert_eq!(
            history[0].status,
            InstanceStatus::Failed,
            "the failed attempt is a failed instance"
        );
        assert_eq!(history[0].process_id, None);
    }

    // ---------------------------------------------------------------------
    // Stopping
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn stop_stops_the_process_and_keeps_the_history() {
        let harness = harness();
        let outcome = harness.manager.open(request()).await.expect("the open");
        let id = outcome.instance.id.clone();
        let pid = outcome.instance.process_id.expect("a pid");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the stop");
        assert!(!crate::process::testutil::process_is_running(
            &pid.to_string()
        ));
        assert_eq!(harness.launcher.stopped(), vec![pid]);
        let stored = harness.store.list();
        assert_eq!(stored.len(), 1, "the history entry survives the stop");
        assert_eq!(stored[0].status, InstanceStatus::Stopped);
        assert_eq!(stored[0].process_id, None);
        assert!(log_text(&harness.paths).contains("instance.stop"));
        // A stopped instance no longer counts as running.
        assert!(harness.manager.list(false).is_empty());
    }

    #[tokio::test]
    async fn stop_is_idempotent() {
        let harness = harness();
        let outcome = harness.manager.open(request()).await.expect("the open");
        let id = outcome.instance.id.clone();
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the first stop");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the second stop is a no-op");
        harness
            .manager
            .stop(&uuid(), Duration::from_secs(2))
            .await
            .expect("an unknown id is a no-op");
        assert_eq!(harness.launcher.stopped().len(), 1, "one stop, one signal");
        assert_eq!(harness.store.list()[0].status, InstanceStatus::Stopped);
    }

    #[tokio::test]
    async fn stop_only_stops_the_named_instance() {
        let harness = harness();
        let first = harness.manager.open(request()).await.expect("the first");
        let second = harness.manager.open(request()).await.expect("the second");
        let first_pid = first.instance.process_id.expect("a pid");
        let second_pid = second.instance.process_id.expect("a pid");
        assert_ne!(first_pid, second_pid);
        harness
            .manager
            .stop(&first.instance.id, Duration::from_secs(2))
            .await
            .expect("the stop");
        assert!(!crate::process::testutil::process_is_running(
            &first_pid.to_string()
        ));
        assert!(crate::process::testutil::process_is_running(
            &second_pid.to_string()
        ));
        let stored = harness.store.list();
        assert_eq!(stored.len(), 2);
        let remaining = stored
            .iter()
            .find(|instance| instance.id == second.instance.id)
            .expect("the second instance");
        assert_eq!(remaining.status, InstanceStatus::Running);
        harness
            .manager
            .stop(&second.instance.id, Duration::from_secs(2))
            .await
            .expect("the last stop");
    }

    /// A pid recorded before the app restarted is not a handle, so the manager
    /// identifies the process by the `--user-data-dir` on its command line
    /// before signalling it.
    #[tokio::test]
    async fn stop_signals_a_process_the_manager_does_not_own() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let profile = dir
            .path()
            .join("owned-profile")
            .to_string_lossy()
            .into_owned();
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .arg("sh")
            .arg(format!("--user-data-dir={profile}"))
            .kill_on_drop(true)
            .spawn()
            .expect("a child");
        let pid = child.id().expect("a pid");
        wait_for_profile_argument(pid, &profile);
        let id = uuid();
        let mut instance = record(&id, InstanceStatus::Running, "A");
        instance.process_id = Some(pid);
        instance.profile_path = profile;
        let harness = harness();
        harness.store.upsert(instance).expect("the record");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the stop by pid");
        assert!(
            !crate::process::testutil::process_is_running(&pid.to_string()),
            "the recorded process was signalled"
        );
        let stored = harness.store.list();
        assert_eq!(stored[0].status, InstanceStatus::Stopped);
        assert_eq!(stored[0].process_id, None);
        assert!(
            !log_text(&harness.paths).contains("未发信号"),
            "the identity matched, so a signal was sent"
        );
        let _ = child.wait().await;
    }

    /// The pid of the record now belongs to an unrelated process (a reboot
    /// happened in between, the browser is long gone): the manager must leave
    /// it alone and record the instance as stopped.
    #[tokio::test]
    async fn stop_leaves_a_reused_pid_alone() {
        let harness = harness();
        let intruder_dir = tempfile::tempdir().expect("a temp dir");
        let intruder_profile = intruder_dir
            .path()
            .join("somebody-else-profile")
            .to_string_lossy()
            .into_owned();
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .arg("sh")
            .arg(format!("--user-data-dir={intruder_profile}"))
            .kill_on_drop(true)
            .spawn()
            .expect("a child");
        let pid = child.id().expect("a pid");
        wait_for_profile_argument(pid, &intruder_profile);
        let id = uuid();
        let mut instance = record(&id, InstanceStatus::Running, "A");
        instance.process_id = Some(pid);
        instance.profile_path = harness
            .paths
            .profiles_dir
            .join("our-profile")
            .to_string_lossy()
            .into_owned();
        harness.store.upsert(instance).expect("the record");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the stop is a no-op");
        assert!(
            crate::process::testutil::process_is_running(&pid.to_string()),
            "a process that does not carry our profile is never signalled"
        );
        let stored = harness.store.list();
        assert_eq!(stored[0].status, InstanceStatus::Stopped);
        assert_eq!(stored[0].process_id, None);
        let log = log_text(&harness.paths);
        assert!(
            log.contains("未发信号"),
            "the stop explains why no signal was sent: {log}"
        );
        // The child is ours to clean up, not the manager's.
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// The identity of a browser is its exact `--user-data-dir`: a process
    /// whose profile only *starts* with the profile of the record belongs to
    /// somebody else and is never signalled.
    ///
    /// A prefix match would kill an unrelated browser that happens to live in
    /// a directory whose name begins with the profile of the instance.
    #[tokio::test]
    async fn stop_leaves_a_process_whose_profile_only_starts_like_ours_alone() {
        let harness = harness();
        let dir = tempfile::tempdir().expect("a temp dir");
        let profile = dir.path().join("profile").to_string_lossy().into_owned();
        let other_profile = format!("{profile}-other");
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .arg("sh")
            .arg(format!("--user-data-dir={other_profile}"))
            .kill_on_drop(true)
            .spawn()
            .expect("a child");
        let pid = child.id().expect("a pid");
        wait_for_profile_argument(pid, &other_profile);
        assert!(
            !process_owns_profile(pid, &profile),
            "the profile of the record is only the beginning of the profile of the process"
        );
        let id = uuid();
        let mut instance = record(&id, InstanceStatus::Running, "A");
        instance.process_id = Some(pid);
        instance.profile_path = profile;
        harness.store.upsert(instance).expect("the record");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the stop is a no-op");
        assert!(
            crate::process::testutil::process_is_running(&pid.to_string()),
            "a process whose profile only starts like ours is never signalled"
        );
        let stored = harness.store.list();
        assert_eq!(stored[0].status, InstanceStatus::Stopped);
        let log = log_text(&harness.paths);
        assert!(
            log.contains("未发信号"),
            "the stop explains why no signal was sent: {log}"
        );
        // The child is ours to clean up, not the manager's.
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn stop_succeeds_when_the_recorded_process_already_exited() {
        let harness = harness();
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("a child");
        let pid = child.id().expect("a pid");
        let _ = child.wait().await;
        let id = uuid();
        let mut instance = record(&id, InstanceStatus::Running, "A");
        instance.process_id = Some(pid);
        harness.store.upsert(instance).expect("the record");
        harness
            .manager
            .stop(&id, Duration::from_secs(2))
            .await
            .expect("the stop is a no-op");
        assert_eq!(harness.store.list()[0].status, InstanceStatus::Stopped);
    }

    // ---------------------------------------------------------------------
    // Listing, runtimes and focus
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn list_without_history_returns_only_running_instances() {
        let harness = harness();
        harness
            .store
            .upsert(record(&uuid(), InstanceStatus::Stopped, "A"))
            .expect("the stopped instance");
        harness
            .store
            .upsert(record(&uuid(), InstanceStatus::Failed, "B"))
            .expect("the failed instance");
        let running = harness.manager.open(request()).await.expect("the open");
        let listed = harness.manager.list(false);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, running.instance.id);
        let history = harness.manager.list(true);
        assert_eq!(history.len(), 3);
        assert_eq!(
            history
                .iter()
                .filter(|instance| instance.status == InstanceStatus::Running)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn runtimes_answers_with_the_injected_list() {
        let harness = harness();
        let runtimes = harness.manager.runtimes().await;
        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].id, harness.runtime.id);
    }

    #[tokio::test]
    async fn focus_delegates_to_the_handler_for_a_running_instance() {
        let calls: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorder = calls.clone();
        let harness = harness_with_focus(
            LaunchSettings::default(),
            vec![sample_runtime()],
            Arc::new(move |instance: &BrowserInstance| {
                if let Ok(mut calls) = recorder.lock() {
                    calls.push(instance.id.clone());
                }
                Ok(())
            }),
        );
        let outcome = harness.manager.open(request()).await.expect("the open");
        harness
            .manager
            .focus(&outcome.instance.id)
            .await
            .expect("the focus");
        let seen = calls.lock().map(|calls| calls.clone()).unwrap_or_default();
        assert_eq!(seen, vec![outcome.instance.id.clone()]);
        harness
            .manager
            .stop(&outcome.instance.id, Duration::from_secs(2))
            .await
            .expect("the stop");
        let error = harness
            .manager
            .focus(&outcome.instance.id)
            .await
            .expect_err("a stopped instance cannot be focused");
        assert_eq!(error.to_string(), "running browser instance was not found");
        let error = harness
            .manager
            .focus("not-a-uuid")
            .await
            .expect_err("an invalid id cannot be focused");
        assert_eq!(error.to_string(), "instance_id is not a valid id");
    }

    // ---------------------------------------------------------------------
    // Production seams
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn the_production_constructor_returns_a_usable_manager() {
        // `new` wires the real launcher and the real discovery. The test never
        // calls `open`, because this host may well have a browser installed and
        // a test must not start one.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let paths = AppPaths::resolve(None, None, dir.path());
        std::fs::create_dir_all(&paths.config_dir).expect("the config directory");
        let store = Arc::new(InstanceStore::load(&paths.instances_file).expect("a store"));
        let log = Arc::new(crate::diagnostics::DiagnosticLog::new(
            paths.logs_dir.clone(),
        ));
        let manager = InstanceManager::new(
            paths.clone(),
            store.clone(),
            SettingsStore::new(&paths.settings_file),
            log,
        );
        assert!(manager.list(true).is_empty());
        assert!(manager.list(false).is_empty());
        // Discovery answers (whatever this host has), and it answers with
        // identified runtimes.
        for runtime in manager.runtimes().await {
            assert!(!runtime.id.is_empty());
            assert!(!runtime.executable_path.as_os_str().is_empty());
        }
        // With no instance recorded, focus and stop fail or no-op, they never
        // panic.
        assert_eq!(
            manager
                .focus(&uuid())
                .await
                .expect_err("no instance")
                .to_string(),
            "running browser instance was not found"
        );
        manager
            .stop(&uuid(), Duration::from_millis(10))
            .await
            .expect("stopping an unknown instance is a no-op");
    }

    #[test]
    fn pick_runtime_explains_that_there_is_no_browser() {
        let error = pick_runtime(&[], None).expect_err("no runtime");
        assert_eq!(
            error.to_string(),
            "没有可用浏览器；请选择本机浏览器，或安装一个 Chrome for Testing 版本"
        );
    }

    #[test]
    fn pick_runtime_prefers_the_requested_runtime() {
        let first = sample_runtime();
        let second = sample_runtime();
        let runtimes = vec![first.clone(), second.clone()];
        let wanted = Uuid::parse_str(&second.id).expect("a uuid");
        let chosen = pick_runtime(&runtimes, Some(wanted)).expect("a runtime");
        assert_eq!(chosen.id, second.id, "the requested runtime wins");
        let fallback = pick_runtime(&runtimes, None).expect("a runtime");
        assert_eq!(fallback.id, first.id, "without a request the first wins");
        let missing = Uuid::new_v4();
        assert!(pick_runtime(&runtimes, Some(missing)).is_err());
    }

    #[test]
    fn the_preset_proxy_is_validated_like_the_settings_store_does() {
        let mut settings = LaunchSettings {
            preset_proxy_host: "127.0.0.1".to_string(),
            preset_proxy_port: 8083,
            ..LaunchSettings::default()
        };
        assert_eq!(
            preset_proxy_server(&settings).as_deref(),
            Some("http://127.0.0.1:8083")
        );
        settings.preset_proxy_host = "::1".to_string();
        assert_eq!(
            preset_proxy_server(&settings).as_deref(),
            Some("http://[::1]:8083")
        );
        settings.preset_proxy_host = String::new();
        assert_eq!(preset_proxy_server(&settings), None);
        settings.preset_proxy_host = "http://example.com".to_string();
        assert_eq!(preset_proxy_server(&settings), None);
        settings.preset_proxy_host = "example.com".to_string();
        settings.preset_proxy_port = 0;
        assert_eq!(preset_proxy_server(&settings), None);
    }

    #[test]
    fn the_badge_allocator_matches_the_macos_order() {
        assert_eq!(default_label(1), "A");
        assert_eq!(default_label(26), "Z");
        assert_eq!(default_label(27), "AA");
        assert_eq!(default_label(52), "AZ");
        assert_eq!(default_label(53), "BA");
        assert_eq!(default_label(702), "ZZ");
        assert_eq!(normalize_badge(" a ").expect("a badge"), "A");
        assert_eq!(normalize_badge("ab").expect("a badge"), "AB");
        assert_eq!(
            normalize_badge("abc").expect_err("a bad badge").to_string(),
            "Dock 角标只能是 1–2 个英文字母"
        );
        assert_eq!(
            normalize_badge("A1").expect_err("a bad badge").to_string(),
            "Dock 角标只能是 1–2 个英文字母"
        );
    }

    #[test]
    fn the_timestamp_helper_keeps_the_instance_format() {
        let stamp = format_timestamp(&Utc::now());
        assert_eq!(stamp.len(), 20);
        assert!(stamp.ends_with('Z'));
    }

    #[tokio::test]
    async fn a_second_launch_succeeds_after_a_failed_one() {
        // `spawn` failing must not leave the `isLaunching` guard closed.
        let harness = harness();
        harness.launcher.fail();
        let _ = harness
            .manager
            .open(request())
            .await
            .expect_err("the failure");
        harness.launcher.recover();
        harness
            .manager
            .open(request())
            .await
            .expect("the next open");
    }

    #[tokio::test]
    async fn open_keeps_the_running_flag_free_for_a_parallel_stop() {
        // A stop during a launch must not deadlock: the launch guard is not
        // the process map.
        let harness = harness();
        let outcome = harness.manager.open(request()).await.expect("the open");
        let (stop, launch) = tokio::join!(
            harness
                .manager
                .stop(&outcome.instance.id, Duration::from_secs(2)),
            harness.manager.open(request())
        );
        stop.expect("the stop");
        launch.expect("the open");
        assert_eq!(
            harness.launcher.plans().len(),
            2,
            "the first launch and the parallel one"
        );
    }

    #[tokio::test]
    async fn the_manager_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InstanceManager>();
        let _ = AtomicBool::new(false);
    }

    #[test]
    fn open_outcome_carries_the_macos_launch_status() {
        let outcome = OpenOutcome {
            instance: record(&uuid(), InstanceStatus::Running, "A"),
            launch_status: STARTING,
        };
        assert_eq!(outcome.launch_status, "starting");
    }
}

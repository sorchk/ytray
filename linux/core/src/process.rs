//! Starting and stopping the browser instances.
//!
//! The module is the Linux port of the process handling of the macOS
//! `darwin/Sources/YTray/InstanceStore.swift`: the port of the debugging
//! interface is reserved before the browser starts, the browser is started
//! with the argument vector of [`crate::launcher`], and the browser is asked
//! to leave before it is killed.
//!
//! The differences to the macOS implementation are documented on the
//! functions that carry them.

use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

use crate::diagnostics::DiagnosticLog;
use crate::launcher::LaunchPlan;
use crate::paths::AppPaths;

/// The browser process of an instance.
///
/// The struct owns the child: dropping it kills the browser
/// (`kill_on_drop`), so a browser never outlives its instance by accident.
#[derive(Debug)]
pub struct BrowserProcess {
    /// The process identifier of the browser.
    pub pid: u32,
    /// The child handle, used to wait for the browser and to collect it.
    pub child: Child,
}

/// The diagnostic log of the process handling.
///
/// The macOS `DiagnosticLog` is a global singleton, and the pinned signature
/// of [`spawn_browser`] carries no log handle, so the Linux log follows the
/// same shape: the log lives in the log directory of the application.
fn diagnostic_log() -> &'static DiagnosticLog {
    static LOG: OnceLock<DiagnosticLog> = OnceLock::new();
    LOG.get_or_init(|| DiagnosticLog::new(AppPaths::from_env().logs_dir))
}

/// Reserve a debugging port of the loopback interface.
///
/// The ports from `start` to `limit` are tried one after the other — the
/// upper bound is **excluded** — and the first port that can be bound is
/// returned.
///
/// # Race
///
/// The port is probed and released again before the browser binds it, so
/// another process may take it in between. The macOS implementation has the
/// same race (`nextAvailablePort` binds the port, closes the socket and
/// hands the number over), so the Linux port does not solve it here either:
/// the browser reports the port it actually listens on, and the launch path
/// of the later tasks re-probes the port before it starts the browser.
pub async fn allocate_debug_port(start: u16, limit: u16) -> Result<u16> {
    let mut port = start;
    while port < limit {
        // Port 0 is not a port of the range: the kernel would answer a
        // random one, and the caller would wait for a port nobody listens
        // on.
        if port != 0 {
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
                // The listener is closed again right away: the browser needs
                // the port for itself.
                drop(listener);
                return Ok(port);
            }
        }
        port += 1;
    }
    bail!("没有可用的调试端口：{start}..{limit}")
}

/// Start a browser instance.
///
/// The executable of the plan must exist and must be executable, the
/// argument vector of the plan is handed over unchanged, and the browser is
/// killed when the returned [`BrowserProcess`] is dropped.
///
/// # Difference to macOS
///
/// The macOS implementation writes the standard output and the standard
/// error of the browser into a log file of the instance
/// (`<app>/Logs/<uuid>.log`). The Linux [`LaunchPlan`] carries no log path,
/// so the three standard streams of the browser are sent to `/dev/null`
/// here. A later task that needs the output of the browser has to extend
/// [`LaunchPlan`] with the path of the log file of the instance.
///
/// The diagnostic log of the launch only carries the number of the arguments
/// and never the arguments themselves: an argument vector may hold the
/// credentials of a proxy (`--proxy-server=http://user:pass@host`).
///
/// # Errors
///
/// The function fails when the executable is missing or is not executable,
/// and when the process cannot be started.
pub async fn spawn_browser(plan: &LaunchPlan) -> Result<BrowserProcess> {
    ensure_executable(&plan.executable).await?;

    let mut command = Command::new(&plan.executable);
    command
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            diagnostic_log().error(
                "instance.launch",
                format!(
                    "spawn failed; executable={}; error={error}",
                    plan.executable.display()
                ),
            );
            return Err(anyhow!(
                "无法启动浏览器：{}（{error}）",
                plan.executable.display()
            ));
        }
    };

    let pid = child.id().ok_or_else(|| {
        anyhow!(
            "无法启动浏览器：{}（进程没有标识符）",
            plan.executable.display()
        )
    })?;

    diagnostic_log().info(
        "instance.launch",
        format!(
            "process created; pid={pid}; debugPort={}; profile={}; arguments={}; executable={}",
            plan.debug_port,
            plan.profile_path.display(),
            plan.args.len(),
            plan.executable.display()
        ),
    );

    Ok(BrowserProcess { pid, child })
}

/// Stop a browser instance.
///
/// The browser is asked to leave with a `SIGTERM` and is given `timeout` to
/// do so. A browser that is still there after the timeout is killed with a
/// `SIGKILL`. In both cases the browser is collected, so it does not stay
/// behind as a zombie.
///
/// Stopping a browser that has already stopped succeeds: the function is
/// idempotent.
///
/// The signals are sent with `libc::kill`, the direct dependency of the
/// crate: the `kill` command of the host is not guaranteed to exist on
/// every distribution, and the Rust standard library has no way to send a
/// signal to a process that is not a child of the current one.
pub async fn stop_browser(process: &mut BrowserProcess, timeout: Duration) -> Result<()> {
    let pid = process.pid;
    diagnostic_log().info("instance.stop", format!("stop requested; pid={pid}"));

    // The browser is already gone: nothing to signal, but the child may
    // still have to be collected.
    if reap_if_exited(&mut process.child).await? {
        diagnostic_log().info("instance.stop", format!("process stopped; pid={pid}"));
        return Ok(());
    }

    send_signal(pid, libc::SIGTERM);

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if reap_if_exited(&mut process.child).await? {
            diagnostic_log().info(
                "instance.stop",
                format!("process stopped; pid={pid}; signal=SIGTERM"),
            );
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The browser ignored the polite request.
    send_signal(pid, libc::SIGKILL);
    process.child.wait().await?;
    diagnostic_log().info(
        "instance.stop",
        format!("process stopped; pid={pid}; signal=SIGKILL"),
    );
    Ok(())
}

/// Send a signal to a process.
///
/// A process that is gone already is not an error: the caller only wants
/// the signal to be delivered if the process is still there.
fn send_signal(pid: u32, signal: libc::c_int) {
    // The call is safe: `kill` only reads its arguments and sends a signal.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

/// Collect the child if it has already stopped.
///
/// The function answers whether the child has been collected: a child that
/// has exited is collected here, so it does not stay behind as a zombie.
async fn reap_if_exited(child: &mut Child) -> Result<bool> {
    match child.try_wait() {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(error) => Err(anyhow!("无法读取浏览器进程状态：{error}")),
    }
}

/// Check that the path is a file that can be executed.
async fn ensure_executable(path: &Path) -> Result<()> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(anyhow!(
                "浏览器可执行文件无效：{}（{error}）",
                path.display()
            ))
        }
    };
    if !metadata.is_file() {
        bail!("浏览器可执行文件无效：{}", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            bail!("浏览器可执行文件不可执行：{}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use crate::launcher::{build_launch_args, LaunchArgsInput};
    use crate::runtime::discovery::BrowserKind;

    /// Write an executable stand-in script.
    fn write_script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}")).expect("write file");
        let mut permissions = fs::metadata(path).expect("stat file").permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o755);
        }
        fs::set_permissions(path, permissions).expect("set permissions");
    }

    /// Whether the process still runs.
    ///
    /// A process that was killed but not collected yet is a zombie: it is
    /// dead, it only waits for its parent to collect it.
    fn process_is_running(pid: &str) -> bool {
        let stat = Path::new("/proc").join(pid).join("stat");
        let text = match fs::read_to_string(&stat) {
            Ok(text) => text,
            // The process is gone.
            Err(_) => return false,
        };
        let Some((_, rest)) = text.rsplit_once(')') else {
            return false;
        };
        let state = rest.split_whitespace().next().unwrap_or("");
        state != "Z"
    }

    /// Wait until the process is gone, at most `timeout`.
    async fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !process_is_running(&pid.to_string()) {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn launch_plan(executable: PathBuf) -> LaunchPlan {
        let input = LaunchArgsInput {
            profile_path: PathBuf::from("/tmp/profile"),
            debug_port: 9222,
            proxy_server: String::new(),
            extensions: Vec::new(),
            runtime_kind: BrowserKind::ChromeForTesting,
            runtime_version: "126.0.6478.127".into(),
            restore_last_session: false,
            additional_flags: String::new(),
            identity_badge: String::new(),
            home_url: "about:blank".into(),
            ignore_certificate_errors: false,
            use_test_type: false,
            restrict_web_rtc: false,
            disable_notifications: false,
            isolated: false,
        };
        LaunchPlan {
            executable,
            args: build_launch_args(&input).expect("arguments"),
            debug_port: input.debug_port,
            profile_path: input.profile_path.clone(),
        }
    }

    #[tokio::test]
    async fn allocates_a_port_of_the_range() {
        let port = allocate_debug_port(9200, 9300).await.expect("a port");
        assert!((9200..9300).contains(&port), "port: {port}");
    }

    #[tokio::test]
    async fn fails_when_every_port_of_the_range_is_taken() {
        // The port is taken by this test itself.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let error = allocate_debug_port(port, port + 1)
            .await
            .expect_err("the range is taken");
        assert!(
            error.to_string().contains(&port.to_string()),
            "the error must name the range: {error}"
        );
    }

    #[tokio::test]
    async fn fails_when_the_range_is_empty() {
        assert!(allocate_debug_port(9300, 9300).await.is_err());
        assert!(allocate_debug_port(9400, 9300).await.is_err());
    }

    #[tokio::test]
    async fn starts_and_stops_a_browser() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        // The stand-in blocks until it is signalled.
        write_script(&executable, "exec sleep 30\n");

        let plan = launch_plan(executable);
        let mut process = spawn_browser(&plan).await.expect("spawn");
        assert!(process.pid > 0, "pid: {}", process.pid);
        assert!(
            process_is_running(&process.pid.to_string()),
            "the browser must run"
        );

        stop_browser(&mut process, Duration::from_secs(2))
            .await
            .expect("stop");
        assert!(
            wait_until_gone(process.pid, Duration::from_secs(5)).await,
            "the browser must be gone"
        );
    }

    #[tokio::test]
    async fn stops_a_browser_that_ignores_the_polite_request() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        // The stand-in ignores the SIGTERM.
        write_script(&executable, "trap '' TERM\nexec sleep 30\n");

        let plan = launch_plan(executable);
        let mut process = spawn_browser(&plan).await.expect("spawn");

        stop_browser(&mut process, Duration::from_millis(200))
            .await
            .expect("stop");
        assert!(
            wait_until_gone(process.pid, Duration::from_secs(5)).await,
            "the browser must be gone"
        );
    }

    #[tokio::test]
    async fn stops_a_browser_that_has_already_stopped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        write_script(&executable, "exit 0\n");

        let plan = launch_plan(executable);
        let mut process = spawn_browser(&plan).await.expect("spawn");
        // The browser leaves on its own.
        tokio::time::sleep(Duration::from_millis(200)).await;

        stop_browser(&mut process, Duration::from_secs(2))
            .await
            .expect("stop");
    }

    #[tokio::test]
    async fn refuses_a_missing_executable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let plan = launch_plan(dir.path().join("missing"));
        assert!(spawn_browser(&plan).await.is_err());
    }

    #[tokio::test]
    async fn refuses_an_executable_that_is_not_executable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        fs::write(&executable, "#!/bin/sh\nexec sleep 30\n").expect("write file");
        let mut permissions = fs::metadata(&executable).expect("stat file").permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o644);
        }
        fs::set_permissions(&executable, permissions).expect("set permissions");

        let plan = launch_plan(executable);
        assert!(spawn_browser(&plan).await.is_err());
    }
}

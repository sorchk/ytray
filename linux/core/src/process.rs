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

use std::path::{Path, PathBuf};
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

/// The upper bound of the wait for a browser that was killed.
///
/// A `SIGKILL` cannot be caught, blocked or ignored, so the browser leaves
/// right away. The bound is here for the case in which the kernel does not
/// deliver the signal at all: the wait must never hang forever.
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a browser is started again while its binary is busy.
pub const SPAWN_RETRIES: usize = 10;

/// The longest wait between two attempts to start a busy browser.
pub const SPAWN_RETRY_DELAY: Duration = Duration::from_millis(50);

/// The diagnostic log of the process handling.
///
/// The macOS `DiagnosticLog` is a global singleton, and the pinned signature
/// of [`spawn_browser`] carries no log handle, so the Linux log follows the
/// same shape: the log lives in the log directory of the application.
fn diagnostic_log() -> &'static DiagnosticLog {
    static LOG: OnceLock<DiagnosticLog> = OnceLock::new();
    LOG.get_or_init(|| DiagnosticLog::new(diagnostic_log_root()))
}

/// The root directory of the diagnostic log.
///
/// The production build writes into the log directory of the application
/// (`~/.local/share/ytray/logs`). The test build writes into a directory of
/// the temporary directory that belongs to this process alone, so that a test
/// run never creates files in the home of the user and the parallel tests do
/// not tread on each other.
fn diagnostic_log_root() -> PathBuf {
    #[cfg(not(test))]
    {
        AppPaths::from_env().logs_dir
    }
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("ytray-test-logs-{}", std::process::id()))
    }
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

/// Start a child process, retrying while the binary is busy.
///
/// `execve()` refuses to execute a file that is still open for writing
/// somewhere else and reports `ETXTBSY`. A browser binary is rewritten
/// while it is started — the installer replaces a managed runtime in place —
/// and a process that is started at the same moment inherits the descriptor
/// of the writer and keeps the file busy until that process has exec'd. The
/// condition is transient, so the start is repeated while the binary is
/// busy.
///
/// Only `ETXTBSY` is retried; every other error is handed to the caller
/// right away. The command is reused for every attempt, and the error of
/// the last attempt is handed to the caller when no attempt succeeds.
///
/// # Errors
///
/// The error of the last attempt, when every attempt failed.
pub async fn spawn_with_retry(command: &mut Command) -> std::io::Result<Child> {
    spawn_with_retry_limited(command, SPAWN_RETRIES).await
}

/// Start a child process, retrying at most `retries` times.
///
/// The variant exists for the tests, which lower the number of attempts to
/// prove that the retries are what makes the start succeed. A number of
/// `0` means: a single attempt, without any repetition.
///
/// # Errors
///
/// The error of the last attempt, when every attempt failed.
pub async fn spawn_with_retry_limited(
    command: &mut Command,
    retries: usize,
) -> std::io::Result<Child> {
    let mut delay = Duration::from_millis(1);
    for _ in 0..retries {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(SPAWN_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
    // The last attempt reports the error to the caller.
    command.spawn()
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

    let mut command = browser_command(plan);

    let child = match spawn_with_retry(&mut command).await {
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

/// The command that starts the browser of a plan.
///
/// The browser is killed when it is dropped, and its three standard streams
/// are sent to `/dev/null`.
fn browser_command(plan: &LaunchPlan) -> Command {
    let mut command = Command::new(&plan.executable);
    command
        .args(&plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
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

    if let Err(error) = send_signal(pid, libc::SIGTERM) {
        // A signal that cannot be delivered is not fatal: the process is
        // most likely gone already, and the loop below collects it.
        diagnostic_log().error(
            "instance.stop",
            format!("signal failed; pid={pid}; signal=SIGTERM; error={error}"),
        );
    }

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
    if let Err(error) = send_signal(pid, libc::SIGKILL) {
        diagnostic_log().error(
            "instance.stop",
            format!("signal failed; pid={pid}; signal=SIGKILL; error={error}"),
        );
    }
    // The wait is bounded: a browser that does not leave even after the
    // `SIGKILL` must not hang the caller forever.
    match tokio::time::timeout(KILL_WAIT_TIMEOUT, process.child.wait()).await {
        Ok(result) => {
            result?;
        }
        Err(_) => {
            diagnostic_log().error(
                "instance.stop",
                format!(
                    "the process did not leave after the SIGKILL; pid={pid}; timeout={}s",
                    KILL_WAIT_TIMEOUT.as_secs()
                ),
            );
            return Err(anyhow!(
                "浏览器进程未在 {} 秒后退出：pid={pid}",
                KILL_WAIT_TIMEOUT.as_secs()
            ));
        }
    }
    diagnostic_log().info(
        "instance.stop",
        format!("process stopped; pid={pid}; signal=SIGKILL"),
    );
    Ok(())
}

/// Send a signal to a process.
///
/// The answer of the system call is checked: a signal that cannot be
/// delivered is reported with the errno of the system, so that the caller
/// can write it into the diagnostic log.
///
/// # Errors
///
/// The function fails when the signal cannot be delivered, e.g. because the
/// process is gone already (`ESRCH`) or the caller may not signal it
/// (`EPERM`).
fn send_signal(pid: u32, signal: libc::c_int) -> Result<()> {
    // The call is safe: `kill` only reads its arguments and sends a signal.
    let answer = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if answer == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    let errno = error.raw_os_error().unwrap_or(-1);
    bail!(
        "无法向进程 {pid} 发送信号 {}：{error}（errno={errno}）",
        signal_name(signal)
    )
}

/// The name of a signal, for the diagnostic log.
fn signal_name(signal: libc::c_int) -> &'static str {
    match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGTERM => "SIGTERM",
        libc::SIGKILL => "SIGKILL",
        libc::SIGQUIT => "SIGQUIT",
        _ => "SIG?",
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

/// The helpers the tests of the crate share.
///
/// The helpers live in the crate itself, so that every test module of the
/// crate can use them without a new top level module.
#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::path::Path;

    /// Whether the process still runs.
    ///
    /// A process that was killed but not collected yet is a zombie: it is
    /// dead, it only waits for its parent to collect it. A process that is
    /// gone is dead as well.
    pub fn process_is_running(pid: &str) -> bool {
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

    /// Wait until the process is gone, at most `timeout`.
    async fn wait_until_gone(pid: u32, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !crate::process::testutil::process_is_running(&pid.to_string()) {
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
            crate::process::testutil::process_is_running(&process.pid.to_string()),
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

    // ------------------------------------------------------------------
    // The tests of the review fixes of Task 8.
    // ------------------------------------------------------------------

    /// The wait after the `SIGKILL` must have an explicit upper bound.
    #[test]
    fn the_wait_after_the_kill_has_an_explicit_upper_bound() {
        assert_eq!(super::KILL_WAIT_TIMEOUT, Duration::from_secs(5));
    }

    /// A signal that cannot be delivered must be reported with the errno.
    #[test]
    fn a_signal_to_a_dead_process_is_reported_with_the_errno() {
        // A pid above the highest one the kernel hands out is never alive.
        let error = super::send_signal(4_000_000, libc::SIGTERM).expect_err("the pid is dead");
        let text = error.to_string();
        assert!(
            text.contains("SIGTERM"),
            "the error must name the signal: {text}"
        );
        assert!(
            text.contains("errno="),
            "the error must carry the errno: {text}"
        );
    }

    /// Stopping a browser that left on its own succeeds and stays idempotent.
    #[tokio::test]
    async fn the_stop_of_a_browser_that_left_already_succeeds() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        write_script(&executable, "exit 0\n");

        let plan = launch_plan(executable);
        let mut process = spawn_browser(&plan).await.expect("spawn");
        // The browser leaves on its own.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let started = tokio::time::Instant::now();
        stop_browser(&mut process, Duration::from_secs(2))
            .await
            .expect("stop");
        assert!(
            started.elapsed() < super::KILL_WAIT_TIMEOUT,
            "the stop must not wait for the upper bound: {:?}",
            started.elapsed()
        );
        // A second stop of the same process succeeds as well.
        stop_browser(&mut process, Duration::from_secs(2))
            .await
            .expect("the stop is idempotent");
    }

    /// A child that leaves right away must not make the stop hang.
    #[tokio::test]
    async fn the_stop_of_a_child_that_leaves_immediately_returns() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        write_script(&executable, "exit 0\n");

        let plan = launch_plan(executable);
        let mut process = spawn_browser(&plan).await.expect("spawn");

        let started = tokio::time::Instant::now();
        stop_browser(&mut process, Duration::from_millis(100))
            .await
            .expect("stop");
        assert!(
            started.elapsed() < super::KILL_WAIT_TIMEOUT,
            "the wait path must return before the upper bound: {:?}",
            started.elapsed()
        );
    }

    /// A binary that somebody else holds open for writing cannot be
    /// executed; the shared helper waits for the writer instead of giving up.
    #[tokio::test]
    async fn the_launch_waits_for_a_browser_that_is_still_being_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let executable = dir.path().join("browser");
        // The stand-in blocks until it is signalled.
        write_script(&executable, "exec sleep 30\n");

        // The writer holds the browser open for writing until the release
        // file exists. The marker tells the test that the file is open.
        let marker = dir.path().join("writer-is-ready");
        let release = dir.path().join("writer-may-close");
        let mut writer = start_writer(&executable, &marker, &release);
        for _ in 0..200 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(marker.exists(), "the writer did not open the browser");

        let plan = launch_plan(executable);

        // Without a single attempt to repeat, the start fails right away.
        let mut command = super::browser_command(&plan);
        let error = spawn_with_retry_limited(&mut command, 0)
            .await
            .expect_err("the browser is busy");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::ExecutableFileBusy,
            "the error must be the busy browser: {error}"
        );
        assert!(
            error.to_string().contains("Text file busy"),
            "the error must name the busy browser: {error}"
        );

        // With the retries of the shared helper the launch waits for the
        // writer: the browser starts as soon as the writer lets go.
        let task_plan = plan.clone();
        let launch = tokio::spawn(async move { spawn_browser(&task_plan).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // The writer may close the browser now.
        fs::write(&release, "").expect("release the writer");
        let mut process = launch
            .await
            .expect("the launch task")
            .expect("the browser must start");
        let _ = writer.wait();

        assert!(process.pid > 0, "pid: {}", process.pid);
        assert!(
            crate::process::testutil::process_is_running(&process.pid.to_string()),
            "the browser must run"
        );
        stop_browser(&mut process, Duration::from_secs(2))
            .await
            .expect("stop");
    }

    /// A writer that holds a file open for writing.
    ///
    /// The file is opened for appending, so its content survives. The writer
    /// holds the file open until the release file exists; the marker tells
    /// the test that the file is open.
    fn start_writer(path: &Path, marker: &Path, release: &Path) -> std::process::Child {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 3>>\"$1\"; : > \"$2\"; while [ ! -e \"$3\" ]; do sleep 0.01; done")
            .arg("writer")
            .arg(path)
            .arg(marker)
            .arg(release)
            .spawn()
            .expect("writer")
    }

    /// The test build must not write the diagnostic log into the home of the
    /// user.
    #[test]
    fn the_test_build_writes_the_log_into_a_temporary_root() {
        let root = super::diagnostic_log_root();
        assert!(
            root.starts_with(std::env::temp_dir()),
            "the log root of the test build must be temporary: {root:?}"
        );
        assert_ne!(
            root,
            AppPaths::from_env().logs_dir,
            "the test build must not write into the home of the user"
        );
        // The global log really uses that root.
        let date = chrono::Utc::now().date_naive();
        assert_eq!(
            super::diagnostic_log().path_for(date).parent(),
            Some(root.as_path()),
            "the global log must live in the temporary root"
        );
    }

    /// The shared helper sees a process that runs.
    #[test]
    fn the_shared_helper_sees_a_running_process() {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .expect("spawn");
        let pid = child.id().to_string();
        assert!(
            crate::process::testutil::process_is_running(&pid),
            "the process {pid} must run"
        );
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
    }

    /// The shared helper sees a process that left.
    #[test]
    fn the_shared_helper_sees_a_process_that_left() {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn");
        let pid = child.id().to_string();
        let mut child = child;
        let _ = child.wait();
        assert!(
            !crate::process::testutil::process_is_running(&pid),
            "the process {pid} is gone"
        );
    }

    /// The shared helper treats a zombie as dead.
    #[test]
    fn the_shared_helper_treats_a_zombie_as_dead() {
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30")
            .spawn()
            .expect("spawn");
        let pid = child.id().to_string();
        let mut child = child;
        // The child is killed but not collected: it stays a zombie.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGKILL);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut state = String::new();
        while std::time::Instant::now() < deadline {
            state = read_process_state(&pid);
            if state == "Z" {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(state, "Z", "the child {pid} must be a zombie");
        assert!(
            !crate::process::testutil::process_is_running(&pid),
            "a zombie is dead"
        );
        let _ = child.wait();
    }

    /// The state of a process, as the kernel reports it.
    fn read_process_state(pid: &str) -> String {
        let stat = Path::new("/proc").join(pid).join("stat");
        let Ok(text) = fs::read_to_string(&stat) else {
            return String::new();
        };
        let Some((_, rest)) = text.rsplit_once(')') else {
            return String::new();
        };
        rest.split_whitespace().next().unwrap_or("").to_string()
    }
}

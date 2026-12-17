use std::{
    future::Future,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, bail};
use ostool::board::{
    RunBoardOptions,
    config::BoardRunConfig,
    global_config::{BoardEndpoint, DEFAULT_BOARD_SERVER},
};
use tokio::time::Instant;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const SERVICE_CHILD_ENV: &str = "AXBUILD_INTERNAL_OSTOOL_SERVICE_CHILD";

/// Returns whether the current process was spawned to serve the local ostool service.
pub(crate) fn is_service_child() -> bool {
    std::env::var_os(SERVICE_CHILD_ENV).is_some()
}

/// Serves the per-user ostool service until it is stopped or receives SIGINT.
pub(crate) async fn serve_child() -> anyhow::Result<()> {
    ostool_service::lifecycle::run().await
}

/// Makes the local ostool service reachable for a runner invocation.
///
/// An existing user service is reused. Otherwise an independent service child
/// is spawned so its lifetime and SIGINT handling are isolated from this
/// command; concurrent commands share the running service.
pub(crate) async fn ensure_running() -> anyhow::Result<()> {
    ensure_until_ready(
        || async { ostool_service::lifecycle::connect(false).await.map(|_| ()) },
        || spawn_service_child().map(ChildService),
        STARTUP_TIMEOUT,
        POLL_INTERVAL,
    )
    .await
}

/// Ensures the local service only for a local board endpoint.
pub(crate) async fn ensure_for_board_endpoint(endpoint: &BoardEndpoint) -> anyhow::Result<()> {
    if board_endpoint_is_local(endpoint) {
        ensure_running().await
    } else {
        Ok(())
    }
}

/// Ensures the local service only when the board configuration resolves to a local server.
pub(crate) async fn ensure_for_board_run(
    board_config: &BoardRunConfig,
    options: Option<&RunBoardOptions>,
) -> anyhow::Result<()> {
    ensure_for_board_server(configured_board_server(board_config, options)).await
}

fn configured_board_server<'a>(
    board_config: &'a BoardRunConfig,
    options: Option<&'a RunBoardOptions>,
) -> Option<&'a str> {
    options
        .and_then(|options| options.server.as_deref())
        .or(board_config.server.as_deref())
}

/// Ensures the local service only when the configured board server is local or defaulted.
pub(crate) async fn ensure_for_board_server(configured_server: Option<&str>) -> anyhow::Result<()> {
    let local = match configured_server {
        Some(server) => board_server_is_local(server),
        None => {
            let loaded = ostool::board::load_board_global_config_with_notice()?;
            board_server_is_local(&loaded.board.server)
        }
    };
    if local {
        ensure_running().await
    } else {
        Ok(())
    }
}

pub(crate) fn board_endpoint_is_local(endpoint: &BoardEndpoint) -> bool {
    endpoint.base_url.scheme() == "local"
}

pub(crate) fn board_server_is_local(server: &str) -> bool {
    server.trim() == DEFAULT_BOARD_SERVER
}

fn spawn_service_child() -> anyhow::Result<Child> {
    let exe = std::env::current_exe()
        .context("failed to resolve current executable for the local ostool service")?;
    service_child_command(&exe)
        .spawn()
        .context("failed to spawn local ostool service process")
}

fn service_child_command(exe: &Path) -> Command {
    let mut command = Command::new(exe);
    command
        .env(SERVICE_CHILD_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // The service outlives its caller; a new session keeps terminal
        // signals and the caller's session-scoped process tracking away from it.
        // Inherited descriptors must not keep caller pipes open after exit.
        // SAFETY: `setsid` and fd flag updates are async-signal-safe and run
        // in the forked child between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                close_inherited_fds_on_exec();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

#[cfg(unix)]
fn close_inherited_fds_on_exec() {
    #[cfg(target_os = "linux")]
    {
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
        // SAFETY: `close_range` only changes descriptor flags in the forked
        // child and is async-signal-safe.
        let result = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3 as libc::c_uint,
                libc::c_uint::MAX,
                CLOSE_RANGE_CLOEXEC,
            )
        };
        if result == 0 {
            return;
        }
    }
    for fd in 3..4096 {
        // SAFETY: `fcntl` only changes descriptor flags; unsupported fds fail harmlessly.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChildState {
    Running,
    Succeeded,
    Failed(String),
}

trait ServiceChild {
    fn state(&mut self) -> std::io::Result<ChildState>;
    fn kill(&mut self) -> std::io::Result<()>;
}

struct ChildService(Child);

impl ServiceChild for ChildService {
    fn state(&mut self) -> std::io::Result<ChildState> {
        Ok(match self.0.try_wait()? {
            None => ChildState::Running,
            Some(status) if status.success() => ChildState::Succeeded,
            Some(status) => ChildState::Failed(status.to_string()),
        })
    }

    fn kill(&mut self) -> std::io::Result<()> {
        Child::kill(&mut self.0)
    }
}

async fn ensure_until_ready<F, Fut, C, L>(
    mut connect: F,
    launch: L,
    timeout: Duration,
    poll_interval: Duration,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
    C: ServiceChild,
    L: FnOnce() -> anyhow::Result<C>,
{
    let deadline = Instant::now() + timeout;
    let initial_error = match tokio::time::timeout_at(deadline, connect()).await {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error)) => error,
        Err(_) => {
            bail!("timed out after {timeout:?} waiting for local ostool service before startup")
        }
    };

    let mut child = match launch() {
        Ok(child) => child,
        Err(error) => {
            let detail = format!("{error:#}");
            return Err(initial_error.context(format!(
                "failed to launch local ostool service process: {detail}"
            )));
        }
    };
    let mut child_state = ChildState::Running;
    let mut last_error = None;
    loop {
        match tokio::time::timeout_at(deadline, connect()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => last_error = Some(format!("{error:#}")),
            Err(_) => {
                return Err(timeout_error(
                    initial_error,
                    last_error.as_deref(),
                    &child_state,
                    timeout,
                    &mut child,
                ));
            }
        }
        if child_state == ChildState::Running {
            child_state = child
                .state()
                .context("failed to poll local ostool service process")?;
        }
        if let ChildState::Failed(status) = &child_state {
            let detail = last_error.as_deref().unwrap_or("none");
            return Err(initial_error.context(format!(
                "local ostool service process exited ({status}); last connect error: {detail}"
            )));
        }
        if Instant::now() >= deadline {
            return Err(timeout_error(
                initial_error,
                last_error.as_deref(),
                &child_state,
                timeout,
                &mut child,
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
}

fn timeout_error<C: ServiceChild>(
    initial_error: anyhow::Error,
    last_error: Option<&str>,
    child_state: &ChildState,
    timeout: Duration,
    child: &mut C,
) -> anyhow::Error {
    let mut situation = match child_state {
        ChildState::Succeeded => {
            "another process holds the local service lock but it did not become ready".to_string()
        }
        ChildState::Running => {
            let mut situation = "local ostool service process did not become ready".to_string();
            if let Err(error) = child.kill() {
                situation.push_str(&format!("; failed to stop service process: {error}"));
            }
            situation
        }
        ChildState::Failed(_) => "local ostool service process exited".to_string(),
    };
    if let Some(last) = last_error {
        situation.push_str(&format!("; last connect error: {last}"));
    }
    initial_error.context(format!(
        "timed out after {timeout:?} waiting for local ostool service ({situation})"
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        rc::Rc,
    };

    use anyhow::anyhow;
    use ostool::board::{
        RunBoardOptions,
        config::BoardRunConfig,
        global_config::{AuthMode, BoardEndpoint},
    };

    use super::*;

    struct FakeChild {
        states: VecDeque<ChildState>,
        killed: Rc<Cell<bool>>,
    }

    impl ServiceChild for FakeChild {
        fn state(&mut self) -> std::io::Result<ChildState> {
            Ok(self.states.pop_front().unwrap_or(ChildState::Running))
        }

        fn kill(&mut self) -> std::io::Result<()> {
            self.killed.set(true);
            Ok(())
        }
    }

    fn fake_launcher(
        states: impl IntoIterator<Item = ChildState>,
    ) -> (Rc<Cell<bool>>, impl FnOnce() -> anyhow::Result<FakeChild>) {
        let launched = Rc::new(Cell::new(false));
        let launched_in_child = launched.clone();
        let killed = Rc::new(Cell::new(false));
        let states = Rc::new(RefCell::new(states.into_iter().collect::<VecDeque<_>>()));
        let launch = move || {
            launched_in_child.set(true);
            let states = states.borrow_mut().drain(..).collect();
            Ok(FakeChild { states, killed })
        };
        (launched, launch)
    }

    #[test]
    fn board_endpoint_local_detection_matches_scheme() {
        let local = BoardEndpoint::new("local://service/", None, AuthMode::Disabled).unwrap();
        let remote =
            BoardEndpoint::new("https://board.example/", None, AuthMode::Disabled).unwrap();
        assert!(board_endpoint_is_local(&local));
        assert!(!board_endpoint_is_local(&remote));
        assert!(board_server_is_local(" local://service/ "));
        assert!(!board_server_is_local("http://127.0.0.1:2999"));
    }

    #[test]
    fn board_run_server_prefers_options_and_classifies_local() {
        let config = BoardRunConfig {
            server: Some("http://remote.example:2999".into()),
            ..Default::default()
        };
        let remote = configured_board_server(&config, None).unwrap();
        assert!(!board_server_is_local(remote));

        let local_options = RunBoardOptions {
            server: Some(" local://service/ ".into()),
            ..Default::default()
        };
        let local = configured_board_server(&config, Some(&local_options)).unwrap();
        assert!(board_server_is_local(local));

        let local_config = BoardRunConfig {
            server: Some("local://service/".into()),
            ..Default::default()
        };
        let remote_options = RunBoardOptions {
            server: Some("https://lab.example/".into()),
            ..Default::default()
        };
        assert!(!board_server_is_local(
            configured_board_server(&local_config, Some(&remote_options)).unwrap()
        ));
    }

    #[tokio::test]
    async fn connect_success_skips_service_launch() {
        let launched = Rc::new(Cell::new(false));
        let launch = {
            let launched = launched.clone();
            move || -> anyhow::Result<FakeChild> {
                launched.set(true);
                bail!("launch should not run")
            }
        };
        ensure_until_ready(
            || async { Ok(()) },
            launch,
            Duration::from_millis(50),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert!(!launched.get());
    }

    #[tokio::test]
    async fn retries_until_service_becomes_ready() {
        let (launched, launch) = fake_launcher([
            ChildState::Running,
            ChildState::Running,
            ChildState::Running,
        ]);
        let attempts = Cell::new(0usize);
        ensure_until_ready(
            || {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                async move {
                    if attempt < 2 {
                        bail!("connect attempt {attempt} failed")
                    }
                    Ok(())
                }
            },
            launch,
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert!(launched.get());
        assert_eq!(attempts.get(), 3);
    }

    #[tokio::test]
    async fn launch_failure_preserves_initial_connect_error() {
        let error = ensure_until_ready(
            || async { Err(anyhow!("initial connect refused")) },
            || -> anyhow::Result<FakeChild> { bail!("spawn denied") },
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("initial connect refused"), "{message}");
        assert!(message.contains("spawn denied"), "{message}");
    }

    #[tokio::test]
    async fn service_child_failure_preserves_initial_connect_error() {
        let (_, launch) = fake_launcher([ChildState::Failed("exit status: 1".into())]);
        let error = ensure_until_ready(
            || async { Err(anyhow!("initial connect refused")) },
            launch,
            Duration::from_millis(200),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("initial connect refused"), "{message}");
        assert!(message.contains("exit status: 1"), "{message}");
    }

    #[tokio::test]
    async fn other_instance_lock_timeout_is_reported_with_first_error() {
        let (_, launch) = fake_launcher([ChildState::Succeeded]);
        let started = std::time::Instant::now();
        let error = ensure_until_ready(
            || async { Err(anyhow!("service starting in another process")) },
            launch,
            Duration::from_millis(30),
            Duration::from_millis(2),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("another process holds"), "{message}");
        assert!(
            message.contains("service starting in another process"),
            "{message}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait used more than one deadline: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn running_child_timeout_kills_service_and_preserves_first_error() {
        let killed = Rc::new(Cell::new(false));
        let killed_clone = killed.clone();
        let started = std::time::Instant::now();
        let error = ensure_until_ready(
            || async { Err(anyhow!("no endpoint yet")) },
            move || {
                Ok(FakeChild {
                    states: VecDeque::new(),
                    killed: killed_clone,
                })
            },
            Duration::from_millis(30),
            Duration::from_millis(2),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("did not become ready"), "{message}");
        assert!(message.contains("no endpoint yet"), "{message}");
        assert!(killed.get());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn service_child_command_marks_child_environment() {
        let command = service_child_command(Path::new("/tmp/example"));
        assert!(command.get_args().next().is_none());
        assert!(command.get_envs().any(|(key, value)| {
            key == std::ffi::OsStr::new(SERVICE_CHILD_ENV)
                && value == Some(std::ffi::OsStr::new("1"))
        }));
    }
}

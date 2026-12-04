//! Built-in tools: file read/write, shell execution, and git operations.
//!
//! Tools are workspace-relative: relative paths and commands resolve against
//! the [`ToolSet`] working directory so a task cannot silently wander off.

pub mod git;

use std::{
    cell::RefCell,
    fmt, fs,
    io::Read,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::api::{AgentEvent, protocol::ToolSpec};

/// Result of a shell command: both output streams and the process exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

impl fmt::Display for ShellOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "exit_code: {}\nstdout:\n{}\nstderr:\n{}",
            self.exit_code, self.stdout, self.stderr
        )
    }
}

/// Read a UTF-8 file, naming the path in any failure.
pub fn read_file(path: &Path) -> anyhow::Result<String> {
    fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}

/// Write a UTF-8 file, creating missing parent directories.
pub fn write_file(path: &Path, content: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

/// Run `command` through `sh -c` inside `workdir`, blocking until it exits.
///
/// A non-zero exit is data, not an error: spawn failures return `Err`, while
/// command failures are reported through [`ShellOutput::exit_code`].
pub fn run_shell(command: &str, workdir: &Path) -> anyhow::Result<ShellOutput> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(workdir)
        .output()
        .with_context(|| format!("failed to spawn shell for command: {command}"))?;
    let exit_code = output
        .status
        .code()
        .unwrap_or_else(|| 128 + output.status.signal().unwrap_or(0));
    Ok(ShellOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code,
    })
}

/// A task's tool surface: every tool resolves against one working directory.
pub struct ToolSet {
    workdir: PathBuf,
    /// PID of the shell child spawned by the tracked execution path; also
    /// the process-group id of that child while the group has members.
    ///
    /// Invariant: set on this thread after spawn and cleared on this thread
    /// on every exit path of `run_shell_tracked` — after the child is
    /// reaped only once both output pipes reached EOF, because background
    /// descendants keep the group signalable exactly as long as they can
    /// still hold those pipes.
    active_child: RefCell<Option<u32>>,
}

impl ToolSet {
    pub fn new(workdir: impl Into<PathBuf>) -> Self {
        Self {
            workdir: workdir.into(),
            active_child: RefCell::new(None),
        }
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// JSON-schema tool specifications advertised to the model.
    pub fn specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "read_file".into(),
                description: "Read a UTF-8 file and return its contents as text.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path, absolute or relative to the working directory"
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "write_file".into(),
                description: "Create or overwrite a UTF-8 file with the given content; parent \
                              directories are created."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "File path, absolute or relative to the working directory"
                        },
                        "content": {
                            "type": "string",
                            "description": "Full file content to write"
                        }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "run_shell".into(),
                description: "Run a shell command in the working directory and return stdout, \
                              stderr, and the exit code."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "Command line passed to sh -c"
                        }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "git".into(),
                description: "Run a git subcommand in the working directory and return its stdout."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "args": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Arguments after `git`, e.g. [\"status\", \"--porcelain\"]"
                        }
                    },
                    "required": ["args"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    /// Execute a tool by name and return the text handed back to the model.
    ///
    /// Errors are returned to the caller so the agent loop can forward them as
    /// `is_error` tool results instead of aborting the task.
    pub fn execute(&self, name: &str, input: &Value) -> anyhow::Result<String> {
        self.execute_with_tick(name, input, None)
    }

    /// Execute a tool, emitting [`AgentEvent::Tick`] while a shell command is
    /// running so the interactive UI can pump Ctrl+C.
    pub fn execute_with_tick(
        &self,
        name: &str,
        input: &Value,
        tick: Option<&mut dyn FnMut(AgentEvent)>,
    ) -> anyhow::Result<String> {
        match name {
            "read_file" => {
                let path = self.resolve_path(input)?;
                read_file(&path)
            }
            "write_file" => {
                let path = self.resolve_path(input)?;
                // Schema `required` is not enforced at dispatch, so validate
                // here: a missing body must error instead of silently
                // truncating an existing file. An explicit empty string is a
                // deliberate truncate and stays allowed.
                let content = input
                    .get("content")
                    .and_then(Value::as_str)
                    .with_context(|| "missing or non-string `content` argument")?;
                write_file(&path, content)?;
                Ok(format!("wrote {}", path.display()))
            }
            "run_shell" => {
                let command = required_str(input, "command")?;
                let output = self.run_shell_tracked(command, tick)?;
                Ok(output.to_string())
            }
            "git" => {
                let args = required_str_list(input, "args")?;
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let stdout = git::run(&self.workdir, &refs)?;
                Ok(format!("exit_code: 0\n{stdout}"))
            }
            other => bail!("unknown tool: {other}"),
        }
    }

    /// Send `SIGTERM` to the active shell job's process group.
    ///
    /// Returns `true` when a signal was delivered to a live group; `false`
    /// when no shell is running or the group has already exited.
    ///
    /// `SIGTERM` rather than `SIGINT`: non-interactive shells start
    /// asynchronous children with `SIGINT`/`SIGQUIT` ignored (POSIX), so a
    /// background descendant that holds the output pipes would survive an
    /// interrupt meant to stop it. `SIGTERM` is the standard job-control
    /// termination signal and is not among the ignored pair.
    pub fn interrupt_active(&self) -> bool {
        let Some(pid) = *self.active_child.borrow() else {
            return false;
        };
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: `pid` comes from `Child::id()` after spawn and is cleared
        // only by `run_shell_tracked` on this thread, after that child is
        // reaped and its output pipes closed — so while the handle is set
        // the pid still names our child's process group (child alive, or
        // background members that inherited the pipes and the group), not a
        // recycled id. A negative pid targets only that group. If every
        // member already left, `kill` reports ESRCH; EPERM is likewise
        // surfaced through the return value. Neither failure mode can cause
        // undefined behavior.
        let delivered = unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
        delivered == 0
    }

    /// Run a shell command while polling for completion and ticking `tick`.
    ///
    /// When `tick` is provided (interactive path) the child gets its own
    /// process group so [`ToolSet::interrupt_active`] can signal the whole
    /// job without touching the harness's own group; stdout/stderr are drained
    /// by reader threads so a chatty command cannot deadlock the wait loop.
    /// The group handle stays registered until both output pipes reach EOF,
    /// so background descendants that inherit those pipes remain reachable
    /// by [`ToolSet::interrupt_active`] while their output drains.
    fn run_shell_tracked(
        &self,
        command: &str,
        mut tick: Option<&mut dyn FnMut(AgentEvent)>,
    ) -> anyhow::Result<ShellOutput> {
        let mut builder = Command::new("sh");
        builder
            .arg("-c")
            .arg(command)
            .current_dir(&self.workdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if tick.is_some() {
            builder.process_group(0);
        }
        let mut child = builder
            .spawn()
            .with_context(|| format!("failed to spawn shell for command: {command}"))?;
        let pid = child.id();

        let stdout_pipe = child.stdout.take().context("missing stdout pipe")?;
        let stderr_pipe = child.stderr.take().context("missing stderr pipe")?;
        let stdout_reader = thread::spawn(move || {
            let mut pipe = stdout_pipe;
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        });
        let stderr_reader = thread::spawn(move || {
            let mut pipe = stderr_pipe;
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        });
        // Register the job group only after every fallible setup step above
        // has passed, so no early return can leave a stale handle behind.
        *self.active_child.borrow_mut() = Some(pid);

        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if let Some(callback) = tick.as_mut() {
                        callback(AgentEvent::Tick);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => {
                    // Roll back the group handle before propagating; the
                    // reader threads finish on their own once the child dies.
                    *self.active_child.borrow_mut() = None;
                    return Err(error).context("failed to poll shell child");
                }
            }
        };

        // The direct shell has exited, but background descendants may still
        // hold the output pipes open. Drain with ticks and the group handle
        // still registered: clearing the handle first would strand the tool
        // in an unclosable `join` with no way for Ctrl+C to reach whoever
        // keeps the pipes open.
        while !stdout_reader.is_finished() || !stderr_reader.is_finished() {
            if let Some(callback) = tick.as_mut() {
                callback(AgentEvent::Tick);
            }
            thread::sleep(Duration::from_millis(50));
        }
        *self.active_child.borrow_mut() = None;

        let exit_code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        Ok(ShellOutput {
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            exit_code,
        })
    }

    fn resolve_path(&self, input: &Value) -> anyhow::Result<PathBuf> {
        let raw = required_str(input, "path")?;
        let path = Path::new(raw);
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        })
    }
}

fn required_str<'a>(input: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing or empty `{key}` argument"))
}

fn required_str_list(input: &Value, key: &str) -> anyhow::Result<Vec<String>> {
    let list = input
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("missing `{key}` argument"))?;
    list.iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .with_context(|| format!("`{key}` entries must be strings"))
        })
        .collect()
}

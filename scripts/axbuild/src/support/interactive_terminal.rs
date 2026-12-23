//! Restore the real terminal for interactive serial sessions.
//!
//! The execution recording wrapper (`xtask/src/record.rs`) re-execs the
//! command with piped stdout/stderr so it can tee the output into a log file.
//! That hides the terminal from ostool's serial terminal, which disables
//! keyboard input unless both stdin and stdout are TTYs — breaking interactive
//! QEMU/U-Boot/board sessions. This module re-attaches the terminal for
//! sessions that genuinely need it, decided where the parsed QEMU config is
//! available.

use std::io::IsTerminal;

use ostool::run::qemu::QemuConfig;

/// Re-attach the real terminal on stdout for interactive QEMU sessions.
///
/// A session is interactive when its config carries no `shell_check_steps`:
/// automated sessions receive their commands from the check driver and must
/// keep the recorder's pipes so stray keystrokes cannot interleave with the
/// injected input (and terminal query replies cannot leak into the guest).
///
/// The terminal is only restored when the recorder itself piped the stdio
/// (`TG_EXECUTION_PIPED_FROM_TTY`) and the caller still holds a TTY on stdin.
/// A user-installed pipe such as `| tee` does not set that marker, so it keeps
/// working unchanged.
pub(crate) fn restore_terminal_stdout(qemu: &QemuConfig) {
    if !qemu.shell_check_steps.is_empty() {
        return;
    }
    if std::env::var_os("TG_EXECUTION_PIPED_FROM_TTY").is_none() {
        return;
    }
    if !std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return;
    }
    #[cfg(unix)]
    unsafe {
        // stdin is still the real terminal (the recorder only pipes stdout
        // and stderr), so sharing it with stdout reproduces the exact stdio
        // layout of a direct terminal run.
        libc::dup2(libc::STDIN_FILENO, libc::STDOUT_FILENO);
    }
}

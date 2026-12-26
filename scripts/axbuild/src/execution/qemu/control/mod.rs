use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

use anyhow::bail;

mod commands;
#[cfg(unix)]
pub(crate) use commands::begin_quit;
pub(crate) use commands::{QmpCommand, execute_commands};
const QMP_CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const QMP_CONNECT_RETRIES: usize = 10;
const QMP_EXIT_WAIT: Duration = Duration::from_secs(4);
const QMP_READ_POLL_INTERVAL: Duration = Duration::from_millis(100);
const QMP_QUIT_RETRIES: usize = 4;

/// Quit QEMU by connecting to its QMP monitor socket and issuing `quit`. The
/// socket path comes from the `-qmp unix:...,server=on,wait=off` argument the
/// runner added. Returns once QEMU has begun exiting, or `Ok` after all retries
/// are exhausted (the runner's case timeout then fails the run — a stuck QEMU
/// must not be reported as a probe success).
///
/// Two QEMU quirks shape this routine:
///
/// - A `quit` that arrives while the guest is still tearing a VM down is
///   silently dropped (the QMP monitor stays responsive, but no shutdown
///   happens). The probe's final poll can see the VM removed from the HTTP layer
///   before the guest's `Dropping VM[..]` cleanup finishes, so the guard may
///   send `quit` into that window. To avoid every probe case hitting the case
///   timeout on this race, re-issue `quit` on a fresh connection if QEMU is
///   still alive after a wait window.
/// - QEMU only shuts down cleanly when the `quit` connection stays open: closing
///   it right after writing `quit` makes QEMU hang during exit while the guest
///   vCPU spins in a tight PL011 poll (TCG cannot preempt the translation block,
///   so the exit never completes). The guard therefore keeps the connection
///   alive and waits for the exit signal — EOF on the held stream, or the
///   listener socket refusing new connects.
#[cfg(unix)]
pub(crate) fn request_qmp_quit(socket: &Path) -> anyhow::Result<()> {
    use std::{
        io::{ErrorKind, Read},
        os::unix::net::UnixStream,
    };

    for attempt in 0..QMP_QUIT_RETRIES {
        let stream = connect_with_retries(socket)?;
        let mut stream = match begin_quit(stream) {
            Ok(stream) => stream,
            // A busy guest can delay the greeting during reboot. Reconnect within
            // the existing quit budget, without retrying protocol rejections.
            Err(error)
                if attempt + 1 < QMP_QUIT_RETRIES
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|err| err.kind() == ErrorKind::TimedOut) =>
            {
                continue;
            }
            // An earlier quit may have closed the listener during negotiation.
            Err(_) if UnixStream::connect(socket).is_err() => return Ok(()),
            Err(error) => return Err(error.context("failed to send QMP quit")),
        };

        // Keep the connection open and wait for QEMU to exit. EOF on the held
        // stream, or the listener refusing connects, means QEMU is shutting
        // down; a still-connectable listener after the wait window means QEMU
        // dropped the `quit` (guest teardown in flight), so retry on a fresh
        // connection.
        let wait_started = Instant::now();
        loop {
            if wait_started.elapsed() >= QMP_EXIT_WAIT {
                break;
            }
            let mut buf = [0_u8; 512];
            match stream.read(&mut buf) {
                Ok(0) => return Ok(()), // EOF: QEMU closed the connection
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if UnixStream::connect(socket).is_err() {
                        return Ok(()); // listener gone: QEMU exiting/exited
                    }
                }
                Err(_) => return Ok(()), // connection reset: QEMU gone
                Ok(_) => {}              // SHUTDOWN event / response; keep waiting
            }
            thread::sleep(QMP_READ_POLL_INTERVAL);
        }
    }
    Ok(())
}

#[cfg(unix)]
/// Connect with retries, reporting the last error if QEMU never bound the
/// socket.
fn connect_with_retries(socket: &Path) -> anyhow::Result<std::os::unix::net::UnixStream> {
    use std::os::unix::net::UnixStream;
    let mut last_err = None;
    for _ in 0..QMP_CONNECT_RETRIES {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                last_err = Some(err);
                thread::sleep(QMP_CONNECT_RETRY_INTERVAL);
            }
        }
    }
    bail!(
        "failed to connect QMP socket {}: {}",
        socket.display(),
        last_err.as_ref().expect("at least one connect attempted")
    )
}

#[cfg(not(unix))]
pub(crate) fn request_qmp_quit(_socket: &Path) -> anyhow::Result<()> {
    bail!("QMP unix sockets are not supported on this host")
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
    };

    use super::*;

    #[test]
    fn shutdown_retries_a_stalled_greeting_but_stops_on_rejection() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("qmp.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        thread::scope(|scope| {
            let client = scope.spawn(|| request_qmp_quit(&socket));
            // Withhold the first greeting until the client abandons this connection.
            let (stalled, _) = listener.accept().unwrap();
            stalled
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = String::new();
            assert_eq!(BufReader::new(stalled).read_line(&mut request).unwrap(), 0);

            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut peer = BufReader::new(stream);
            peer.get_mut().write_all(b"{\"QMP\":{}}\n").unwrap();
            peer.read_line(&mut request).unwrap();
            let request: serde_json::Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["execute"], "qmp_capabilities");
            writeln!(
                peer.get_mut(),
                r#"{{"error":{{"desc":"rejected"}},"id":{}}}"#,
                request["id"]
            )
            .unwrap();
            let mut next = String::new();
            peer.read_line(&mut next).unwrap();
            drop(peer);
            assert!(next.is_empty(), "unexpected command {next}");
            assert!(format!("{:#}", client.join().unwrap().unwrap_err()).contains("rejected"));
        });
    }
}

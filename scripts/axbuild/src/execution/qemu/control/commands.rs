//! Bounded, correlated QMP commands for guest-driven test interactions.

use std::{path::Path, sync::atomic::AtomicBool, time::Instant};

use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QmpCommand {
    pub(crate) execute: String,
    #[serde(default = "empty_arguments")]
    pub(crate) arguments: Value,
}

fn empty_arguments() -> Value {
    serde_json::json!({})
}

pub(crate) fn execute_commands(
    socket: &Path,
    commands: &[QmpCommand],
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<()> {
    #[cfg(unix)]
    {
        unix::execute(socket, commands, deadline, cancelled)
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, commands, deadline, cancelled);
        anyhow::bail!("QMP test interactions require Unix sockets")
    }
}

#[cfg(unix)]
mod unix {
    use std::{
        io::{BufRead, BufReader, ErrorKind, Write},
        os::unix::net::UnixStream,
        sync::atomic::Ordering,
        time::Duration,
    };

    use anyhow::{Context, ensure};

    use super::*;

    const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
    const IO_POLL: Duration = Duration::from_millis(50);

    struct Connection<'a> {
        reader: BufReader<UnixStream>,
        deadline: Instant,
        cancelled: &'a AtomicBool,
    }

    pub(super) fn execute(
        socket: &Path,
        commands: &[QmpCommand],
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        ensure!(!cancelled.load(Ordering::Acquire), "QMP command cancelled");
        ensure!(Instant::now() < deadline, "QMP command deadline expired");
        let stream = UnixStream::connect(socket).context("connect QMP interaction socket")?;
        let mut connection = Connection::negotiate(stream, deadline, cancelled)?;
        for (index, command) in commands.iter().enumerate() {
            connection.command(index + 1, &command.execute, &command.arguments)?;
        }
        Ok(())
    }

    /// Quit can close the socket before a reply. Leave exit observation to the caller.
    pub(crate) fn begin_quit(stream: UnixStream) -> Result<BufReader<UnixStream>> {
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut connection = Connection::negotiate(stream, deadline, &cancelled)?;
        connection.send(1, "quit", &empty_arguments())?;
        Ok(connection.reader)
    }

    impl<'a> Connection<'a> {
        fn negotiate(
            stream: UnixStream,
            deadline: Instant,
            cancelled: &'a AtomicBool,
        ) -> Result<Self> {
            let mut connection = Connection {
                reader: BufReader::new(stream),
                deadline,
                cancelled,
            };
            ensure!(
                connection.receive()?.get("QMP").is_some(),
                "invalid QMP greeting"
            );
            connection.command(0, "qmp_capabilities", &empty_arguments())?;
            Ok(connection)
        }

        fn command(&mut self, id: usize, execute: &str, arguments: &Value) -> Result<()> {
            self.send(id, execute, arguments)?;
            loop {
                let reply = self.receive()?;
                if reply.get("id").and_then(Value::as_u64) != Some(id as u64) {
                    continue;
                }
                ensure!(
                    reply.get("error").is_none(),
                    "QMP {execute}: {}",
                    reply["error"]
                );
                ensure!(reply.get("return").is_some(), "QMP reply has no result");
                return Ok(());
            }
        }

        fn send(&mut self, id: usize, execute: &str, arguments: &Value) -> Result<()> {
            let mut request = serde_json::to_vec(&serde_json::json!({
                "execute": execute, "arguments": arguments, "id": id,
            }))?;
            ensure!(
                request.len() < MAX_MESSAGE_BYTES,
                "QMP command exceeds size limit"
            );
            request.push(b'\n');
            let mut sent = 0;
            while sent < request.len() {
                let remaining = self.remaining()?;
                self.reader
                    .get_ref()
                    .set_write_timeout(Some(remaining.min(IO_POLL)))?;
                match self.reader.get_mut().write(&request[sent..]) {
                    Ok(count) => {
                        ensure!(count != 0, "QMP closed while sending a command");
                        sent += count;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(error).context("send QMP command"),
                }
            }
            Ok(())
        }

        fn receive(&mut self) -> Result<Value> {
            let mut message = Vec::new();
            loop {
                let remaining = self.remaining()?;
                self.reader
                    .get_ref()
                    .set_read_timeout(Some(remaining.min(IO_POLL)))?;
                let bytes = match self.reader.fill_buf() {
                    Ok(bytes) => bytes,
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error).context("read QMP reply"),
                };
                ensure!(!bytes.is_empty(), "QMP closed before a complete reply");
                let end = bytes.iter().position(|byte| *byte == b'\n');
                let count = end.map_or(bytes.len(), |index| index + 1);
                ensure!(
                    message.len() + count <= MAX_MESSAGE_BYTES,
                    "QMP reply exceeds size limit"
                );
                message.extend_from_slice(&bytes[..count]);
                self.reader.consume(count);
                if end.is_some() {
                    return serde_json::from_slice(&message).context("decode QMP reply");
                }
            }
        }

        fn remaining(&self) -> Result<Duration> {
            ensure!(
                !self.cancelled.load(Ordering::Acquire),
                "QMP command cancelled"
            );
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "QMP command deadline expired",
                )
                .into());
            }
            Ok(remaining)
        }
    }
}

#[cfg(unix)]
pub(crate) use unix::begin_quit;

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn commands_require_complete_correlated_replies_and_report_remote_failure() {
        for outcome in ["success", "remote-error", "closed-frame", "cancelled"] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("qmp.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let cancelled = Arc::new(AtomicBool::new(false));
            let peer_cancelled = cancelled.clone();
            let peer = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                stream.get_mut().write_all(b"{\"QMP\":{}}\n").unwrap();
                let mut request = String::new();
                stream.read_line(&mut request).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&request).unwrap()["execute"],
                    "qmp_capabilities"
                );
                stream
                    .get_mut()
                    .write_all(b"{\"return\":{},\"id\":0}\n")
                    .unwrap();
                request.clear();
                stream.read_line(&mut request).unwrap();
                let request = serde_json::from_str::<Value>(&request).unwrap();
                assert_eq!(request["id"], 1);
                assert_eq!(request["execute"], "input-send-event");
                if outcome == "cancelled" {
                    peer_cancelled.store(true, Ordering::Release);
                    assert_eq!(
                        stream.read_line(&mut String::new()).unwrap(),
                        0,
                        "cancellation must release the live connection"
                    );
                    return;
                }
                // Neither asynchronous events nor another request's response
                // may acknowledge this interaction.
                stream
                    .get_mut()
                    .write_all(b"{\"event\":\"RESUME\"}\n{\"return\":{},\"id\":99}\n")
                    .unwrap();
                let reply = match outcome {
                    "success" => b"{\"return\":{},\"id\":1}\n".as_slice(),
                    "remote-error" => {
                        b"{\"error\":{\"desc\":\"input rejected\"},\"id\":1}\n".as_slice()
                    }
                    _ => b"{\"return\":{},\"id\":1".as_slice(),
                };
                for fragment in reply.chunks(3) {
                    stream.get_mut().write_all(fragment).unwrap();
                }
            });
            let command = QmpCommand {
                execute: "input-send-event".into(),
                arguments: empty_arguments(),
            };
            let result = execute_commands(
                &socket,
                &[command],
                Instant::now() + Duration::from_secs(5),
                &cancelled,
            );
            peer.join().unwrap();
            match outcome {
                "success" => result.unwrap(),
                "remote-error" => {
                    assert!(format!("{:#}", result.unwrap_err()).contains("input rejected"))
                }
                "cancelled" => assert!(result.unwrap_err().to_string().contains("cancelled")),
                _ => assert!(format!("{:#}", result.unwrap_err()).contains("complete reply")),
            }
        }
    }

    #[test]
    fn stopped_or_expired_interactions_do_not_connect() {
        let missing = Path::new("/does-not-exist/qmp.sock");
        let cancelled = execute_commands(
            missing,
            &[],
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(cancelled.to_string().contains("cancelled"));
        let expired = execute_commands(
            missing,
            &[],
            Instant::now() - Duration::from_secs(1),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(expired.to_string().contains("deadline"));
    }
}

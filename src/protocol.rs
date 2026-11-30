use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_REPLY: u64 = 64 * 1024 * 1024;
const FILE_CHUNK: usize = 64 * 1024;

pub struct Connection {
    stream: BufReader<UnixStream>,
    id: u64,
}

impl Connection {
    fn new(stream: UnixStream, timeout: Duration) -> Result<Self> {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self {
            stream: BufReader::new(stream),
            id: 0,
        })
    }

    pub fn qmp(stream: UnixStream, timeout: Duration) -> Result<Self> {
        let mut connection = Self::new(stream, timeout)?;
        ensure!(
            connection.message()?.get("QMP").is_some(),
            "invalid QMP greeting"
        );
        connection.call("qmp_capabilities", json!({}))?;
        Ok(connection)
    }

    pub fn guest_agent(stream: UnixStream, timeout: Duration) -> Result<Self> {
        let mut connection = Self::new(stream, timeout)?;
        let mut cookie = [0_u8; 8];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut cookie)?;
        let cookie = u64::from_ne_bytes(cookie) & (i64::MAX as u64);
        connection.stream.get_mut().write_all(&[0xff])?;
        connection.send(json!({
            "execute": "guest-sync-delimited",
            "arguments": { "id": cookie },
            "id": 0
        }))?;
        loop {
            let mut prefix = Vec::new();
            connection
                .stream
                .by_ref()
                .take(MAX_REPLY)
                .read_until(0xff, &mut prefix)?;
            ensure!(
                prefix.last() == Some(&0xff),
                "guest agent did not send a delimiter"
            );
            let response = connection.message()?;
            if response["return"].as_u64() == Some(cookie) {
                return Ok(connection);
            }
        }
    }

    pub fn call(&mut self, command: &str, arguments: Value) -> Result<Value> {
        self.id += 1;
        self.send(json!({
            "execute": command,
            "arguments": arguments,
            "id": self.id
        }))?;
        loop {
            let message = self
                .message()
                .with_context(|| format!("read {command} response"))?;
            if message["id"].as_u64() != Some(self.id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                bail!(
                    "{command}: {}",
                    error["desc"].as_str().unwrap_or("unknown protocol error")
                );
            }
            return message
                .get("return")
                .cloned()
                .context("reply had no result");
        }
    }

    pub fn qmp_quit(&mut self) -> Result<()> {
        self.send(json!({"execute": "quit"}))
    }

    pub fn request_guest_shutdown(&mut self) -> Result<()> {
        self.send(json!({"execute": "guest-shutdown", "arguments": {"mode": "powerdown"}}))
            .context("request Windows shutdown")
    }

    pub fn wait_for_guest_shutdown(&mut self, deadline: Instant) -> Result<()> {
        loop {
            let timeout = deadline.saturating_duration_since(Instant::now());
            ensure!(!timeout.is_zero(), "timed out waiting for Windows shutdown");
            self.stream.get_mut().set_read_timeout(Some(timeout))?;
            let message = self.message().context("wait for Windows shutdown")?;
            if message["event"] == "SHUTDOWN" {
                let data = &message["data"];
                ensure!(
                    data["guest"] == true && data["reason"] == "guest-shutdown",
                    "QEMU stopped without a clean guest shutdown ({data})"
                );
                return Ok(());
            }
        }
    }

    fn send(&mut self, request: Value) -> Result<()> {
        let stream = self.stream.get_mut();
        serde_json::to_writer(&mut *stream, &request)?;
        stream.write_all(b"\n")?;
        Ok(())
    }

    fn message(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        self.stream
            .by_ref()
            .take(MAX_REPLY)
            .read_until(b'\n', &mut line)?;
        ensure!(!line.is_empty(), "socket closed");
        ensure!(
            line.last() == Some(&b'\n'),
            "incomplete or oversized response"
        );
        Ok(serde_json::from_slice(&line)?)
    }

    pub fn guest_exec(
        &mut self,
        argv: &[String],
        deadline: Option<Instant>,
    ) -> Result<GuestOutput> {
        let (program, arguments) = argv.split_first().context("provide a guest executable")?;
        ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "guest command deadline passed before launch"
        );
        let pid = self.call(
            "guest-exec",
            json!({ "path": program, "arg": arguments, "capture-output": true }),
        )?["pid"]
            .as_u64()
            .context("guest-exec reply did not include a PID")?;
        while deadline.is_none_or(|deadline| Instant::now() < deadline) {
            let response = self.call("guest-exec-status", json!({ "pid": pid }))?;
            let status: GuestExecStatus = serde_json::from_value(response)?;
            if status.exited {
                return status.into_output();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("timed out waiting for guest PID {pid}; it may still be running")
    }

    pub fn upload(
        &mut self,
        path: &str,
        mut source: impl Read,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.with_guest_file(path, "wb", deadline, |connection, handle| {
            let mut buffer = vec![0; FILE_CHUNK];
            loop {
                let size = source.read(&mut buffer)?;
                if size == 0 {
                    return Ok(());
                }
                let mut pending = &buffer[..size];
                while !pending.is_empty() {
                    check_transfer_deadline(deadline)?;
                    let reply = connection.call(
                        "guest-file-write",
                        json!({"handle": handle, "buf-b64": STANDARD.encode(pending)}),
                    )?;
                    let count = transfer_count(&reply, pending.len())?;
                    ensure!(count > 0, "guest file write made no progress");
                    pending = &pending[count..];
                }
            }
        })
    }

    pub fn download(
        &mut self,
        path: &str,
        mut target: impl Write,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.with_guest_file(path, "rb", deadline, |connection, handle| {
            loop {
                check_transfer_deadline(deadline)?;
                let reply = connection.call(
                    "guest-file-read",
                    json!({"handle": handle, "count": FILE_CHUNK}),
                )?;
                let count = transfer_count(&reply, FILE_CHUNK)?;
                let eof = reply["eof"]
                    .as_bool()
                    .context("missing guest file EOF flag")?;
                let encoded = reply["buf-b64"].as_str().unwrap_or_default();
                ensure!(
                    encoded.len() <= FILE_CHUNK.div_ceil(3) * 4,
                    "oversized guest file data"
                );
                let bytes = STANDARD.decode(encoded)?;
                ensure!(bytes.len() == count, "invalid guest file data length");
                target.write_all(&bytes)?;
                if eof {
                    return Ok(());
                }
                ensure!(count > 0, "guest file read made no progress");
            }
        })
    }

    fn with_guest_file(
        &mut self,
        path: &str,
        mode: &str,
        deadline: Option<Instant>,
        transfer: impl FnOnce(&mut Self, i64) -> Result<()>,
    ) -> Result<()> {
        check_transfer_deadline(deadline)?;
        let handle = self
            .call("guest-file-open", json!({"path": path, "mode": mode}))?
            .as_i64()
            .context("guest file open did not return a handle")?;
        let result = transfer(self, handle);
        let close = self.call("guest-file-close", json!({"handle": handle}));
        result.and(close.map(|_| ()))
    }
}

fn check_transfer_deadline(deadline: Option<Instant>) -> Result<()> {
    ensure!(
        deadline.is_none_or(|deadline| Instant::now() < deadline),
        "timed out transferring guest files"
    );
    Ok(())
}

fn transfer_count(reply: &Value, limit: usize) -> Result<usize> {
    let count = reply["count"]
        .as_u64()
        .context("missing guest file byte count")?;
    ensure!(count <= limit as u64, "invalid guest file byte count");
    Ok(count as usize)
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct GuestExecStatus {
    exited: bool,
    exitcode: Option<i64>,
    signal: Option<i64>,
    out_data: Option<String>,
    err_data: Option<String>,
    #[serde(default)]
    out_truncated: bool,
    #[serde(default)]
    err_truncated: bool,
}

pub enum GuestTermination {
    Exited(u32),
    Exception(u32),
}

pub struct GuestOutput {
    pub termination: GuestTermination,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

impl GuestOutput {
    pub fn exit_code(&self) -> Option<u32> {
        match self.termination {
            GuestTermination::Exited(code) => Some(code),
            GuestTermination::Exception(_) => None,
        }
    }
}

impl GuestExecStatus {
    fn into_output(self) -> Result<GuestOutput> {
        let termination = match (self.exitcode, self.signal) {
            (Some(code), None) => GuestTermination::Exited(windows_code(code)?),
            (None, Some(code)) => GuestTermination::Exception(windows_code(code)?),
            _ => bail!("guest command did not return exactly one exit or exception code"),
        };
        Ok(GuestOutput {
            termination,
            stdout: STANDARD.decode(self.out_data.as_deref().unwrap_or(""))?,
            stderr: STANDARD.decode(self.err_data.as_deref().unwrap_or(""))?,
            truncated: self.out_truncated || self.err_truncated,
        })
    }
}

fn windows_code(code: i64) -> Result<u32> {
    if let Ok(code) = u32::try_from(code) {
        return Ok(code);
    }
    let signed = i32::try_from(code).context("Windows code exceeds 32 bits")?;
    Ok(signed.cast_unsigned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(peer: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        peer.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(peer: &mut BufReader<UnixStream>, value: Value) {
        writeln!(peer.get_mut(), "{value}").unwrap();
    }

    #[test]
    fn qmp_ignores_events_while_waiting_for_a_reply() {
        let (client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut peer = BufReader::new(server);
            reply(&mut peer, json!({"QMP": {}}));
            let handshake = request(&mut peer);
            assert_eq!(handshake["execute"], "qmp_capabilities");
            reply(&mut peer, json!({"return": {}, "id": handshake["id"]}));
            let query = request(&mut peer);
            assert_eq!(query["execute"], "query-status");
            reply(&mut peer, json!({"event": "RESUME"}));
            reply(
                &mut peer,
                json!({"return": {"running": true}, "id": query["id"]}),
            );
        });
        let mut monitor = Connection::qmp(client, Duration::from_secs(1)).unwrap();
        assert_eq!(
            monitor.call("query-status", json!({})).unwrap()["running"],
            true
        );
        worker.join().unwrap();
    }

    #[test]
    fn base_shutdown_requires_a_guest_poweroff() {
        for (guest, reason, succeeds) in [
            (true, "guest-shutdown", true),
            (true, "guest-panic", false),
            (false, "host-qmp-quit", false),
        ] {
            let (client, server) = UnixStream::pair().unwrap();
            let mut peer = BufReader::new(server);
            reply(&mut peer, json!({"event": "POWERDOWN"}));
            reply(
                &mut peer,
                json!({"event": "SHUTDOWN", "data": {"guest": guest, "reason": reason}}),
            );
            let mut monitor = Connection::new(client, Duration::from_secs(1)).unwrap();
            assert_eq!(
                monitor
                    .wait_for_guest_shutdown(Instant::now() + Duration::from_secs(1))
                    .is_ok(),
                succeeds,
                "{reason}"
            );
        }
    }

    #[test]
    fn guest_exec_preserves_arguments_output_and_exit_code() {
        let (client, server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut peer = BufReader::new(server);
            let mut delimiter = [0];
            peer.read_exact(&mut delimiter).unwrap();
            assert_eq!(delimiter, [0xff]);
            let sync = request(&mut peer);
            peer.get_mut().write_all(b"stale output\xff").unwrap();
            reply(
                &mut peer,
                json!({"return": sync["arguments"]["id"], "id": sync["id"]}),
            );
            let execute = request(&mut peer);
            assert_eq!(execute["execute"], "guest-exec");
            assert_eq!(execute["arguments"]["path"], "program.exe");
            assert_eq!(execute["arguments"]["arg"], json!(["one argument", ""]));
            reply(
                &mut peer,
                json!({"return": {"pid": 42}, "id": execute["id"]}),
            );
            let status = request(&mut peer);
            assert_eq!(status["arguments"]["pid"], 42);
            reply(
                &mut peer,
                json!({
                    "return": {
                        "exited": true,
                        "exitcode": 23,
                        "out-data": STANDARD.encode(b"stdout\n"),
                        "err-data": STANDARD.encode(b"\0stderr\n"),
                    },
                    "id": status["id"]
                }),
            );
        });
        let mut guest = Connection::guest_agent(client, Duration::from_secs(1)).unwrap();
        let output = guest
            .guest_exec(
                &["program.exe".into(), "one argument".into(), "".into()],
                Some(Instant::now() + Duration::from_secs(1)),
            )
            .unwrap();
        assert_eq!(output.exit_code(), Some(23));
        assert_eq!(output.stdout, b"stdout\n");
        assert_eq!(output.stderr, b"\0stderr\n");
        assert!(!output.truncated);
        worker.join().unwrap();
    }

    #[test]
    fn windows_exception_codes_preserve_the_unsigned_value() {
        let value = json!({"exited": true, "signal": 0xc000_0005_u32 as i32});
        let status: GuestExecStatus = serde_json::from_value(value).unwrap();
        assert!(matches!(
            status.into_output().unwrap().termination,
            GuestTermination::Exception(0xc000_0005)
        ));
    }

    #[test]
    fn windows_exit_codes_preserve_all_32_bits() {
        for exitcode in [i64::from(u32::MAX), -1] {
            let value = json!({"exited": true, "exitcode": exitcode});
            let status: GuestExecStatus = serde_json::from_value(value).unwrap();
            assert_eq!(status.into_output().unwrap().exit_code(), Some(u32::MAX));
        }

        let invalid = json!({"exited": true, "exitcode": i64::from(u32::MAX) + 1});
        let status: GuestExecStatus = serde_json::from_value(invalid).unwrap();
        assert!(status.into_output().is_err());
    }

    #[test]
    fn expired_deadline_does_not_launch_a_guest_command() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let mut agent = Connection::new(client, Duration::from_secs(1)).unwrap();
        assert!(
            agent
                .guest_exec(&["program.exe".into()], Some(Instant::now()))
                .is_err()
        );
        drop(agent);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert!(received.is_empty());
    }
}

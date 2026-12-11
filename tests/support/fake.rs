use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{self, Command};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};

const WORKSPACE_ROOT: &str = r"C:\Temp\job";
pub const TOOLS: [&str; 4] = ["prepare-media", "qemu-img", "swtpm", "qemu"];

pub fn start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)
        .map(str::to_owned)
}

fn record(event: &str, mut data: Value) -> Result<()> {
    data["event"] = json!(event);
    data["pid"] = json!(process::id());
    let mut bytes = serde_json::to_vec(&data)?;
    bytes.push(b'\n');
    OpenOptions::new()
        .append(true)
        .open(env::var_os("WINVM_TEST_EVENTS").context("events file")?)?
        .write_all(&bytes)?;
    Ok(())
}

pub fn run(tool: &str) -> Result<()> {
    record(
        "spawn",
        json!({"tool": tool, "started": start_time(process::id())}),
    )?;
    let scenario = env::var("WINVM_TEST_SCENARIO")?;
    match tool {
        "prepare-media" => prepare_media(&scenario),
        "qemu-img" => {
            let args = env::args_os().collect::<Vec<_>>();
            File::create(&args[args.len() - 2])?;
            Ok(())
        }
        "swtpm" => {
            let _socket = UnixListener::bind("tpm.sock")?;
            thread::sleep(Duration::from_secs(60));
            Ok(())
        }
        "qemu" => qemu(&scenario),
        _ => anyhow::bail!("unknown fake tool {tool}"),
    }
}

fn prepare_media(scenario: &str) -> Result<()> {
    let args = env::args_os().collect::<Vec<_>>();
    let staging = Path::new(&args[2]);
    let state = staging.parent().context("staging parent")?;
    let password = Path::new(&args[4]);
    let secret = fs::read_to_string(password)?;
    let secret = secret.trim();
    let digest = Command::new("sha256sum")
        .stdin(File::open(password)?)
        .output()?;
    ensure!(digest.status.success(), "could not hash test password");
    let digest = std::str::from_utf8(&digest.stdout)?
        .split_whitespace()
        .next();
    record(
        "prepare",
        json!({
            "state": state,
            "state_mode": fs::metadata(state)?.permissions().mode() & 0o7777,
            "password_mode": fs::metadata(password)?.permissions().mode() & 0o7777,
            "password_digest": digest,
            "password_ok": secret.len() >= 20 && secret.is_ascii()
                && secret.bytes().any(|b| b.is_ascii_uppercase())
                && secret.bytes().any(|b| b.is_ascii_lowercase())
                && secret.bytes().any(|b| b.is_ascii_digit()),
        }),
    )?;
    match scenario {
        "setup-failed" => process::exit(12),
        "large-exit" => println!("installer diagnostics"),
        "prepare-timeout" => {
            let mut child = Command::new(env::current_exe()?)
                .arg("--fake-descendant")
                .spawn()?;
            record(
                "descendant",
                json!({"pid": child.id(), "started": start_time(child.id())}),
            )?;
            child.wait()?;
        }
        "combined-timeout" => thread::sleep(Duration::from_secs(3)),
        _ => {}
    }
    if let Some(gate) = env::var_os("WINVM_TEST_GATE") {
        while !Path::new(&gate).exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    for name in ["setup.iso", "answer.iso"] {
        File::create(staging.join(name))?;
    }
    Ok(())
}

type Stream = BufReader<UnixStream>;

fn send(stream: &mut Stream, response: Value) -> Result<()> {
    let socket = stream.get_mut();
    serde_json::to_writer(&mut *socket, &response)?;
    socket.write_all(b"\n")?;
    Ok(())
}

fn handle_requests(
    stream: &mut Stream,
    mut handle: impl FnMut(&mut Stream, &str, &Value) -> Result<Value>,
) -> Result<()> {
    let mut line = String::new();
    while stream.read_line(&mut line)? != 0 {
        let request: Value = serde_json::from_str(&line)?;
        line.clear();
        let command = request["execute"].as_str().context("execute command")?;
        let mut response = handle(stream, command, &request["arguments"])?;
        response["id"] = request["id"].clone();
        send(stream, response)?;
    }
    Ok(())
}

fn serve(listen: UnixListener, mut handler: impl FnMut(&mut Stream) -> Result<()>) -> Result<()> {
    for socket in listen.incoming() {
        if let Err(error) = handler(&mut BufReader::new(socket?)) {
            let disconnected = error
                .chain()
                .filter_map(|cause| cause.downcast_ref::<io::Error>())
                .any(|cause| {
                    matches!(
                        cause.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    )
                });
            if !disconnected {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn qemu(scenario: &str) -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let devices: Vec<_> = args
        .windows(2)
        .filter_map(|pair| (pair[0] == "-device").then_some(&pair[1]))
        .filter(|device| device.starts_with("qemu-xhci,") || device.starts_with("usb-host,"))
        .collect();
    record("qemu-devices", json!({"devices": devices}))?;
    let qmp = UnixListener::bind("qmp.sock")?;
    let agent = UnixListener::bind("agent.sock")?;
    thread::spawn(move || {
        let mut running = false;
        serve(qmp, |stream| {
            send(stream, json!({"QMP": {}}))?;
            handle_requests(stream, |_stream, command, _args| {
                let result = match command {
                    "quit" => process::exit(0),
                    "cont" => {
                        running = true;
                        json!({})
                    }
                    "query-kvm" => json!({"enabled": true}),
                    "query-status" => json!({"running": running}),
                    "query-named-block-nodes" => json!([]),
                    _ => json!({}),
                };
                Ok(json!({"return": result}))
            })
        })
        .expect("fake QMP server");
    });
    let mut files = HashMap::new();
    serve(agent, |stream| guest_agent(stream, scenario, &mut files))
}

enum Pending {
    Provision,
    Command,
    Workspace(Value),
}

fn guest_agent(
    stream: &mut Stream,
    scenario: &str,
    files: &mut HashMap<String, Vec<u8>>,
) -> Result<()> {
    let mut prefix = [0];
    if stream.read(&mut prefix)? == 0 {
        return Ok(());
    }
    ensure!(prefix == [0xff], "missing guest agent sync prefix");
    let mut pending = Pending::Provision;
    let mut open_file: Option<(String, Cursor<Vec<u8>>)> = None;
    handle_requests(stream, |stream, command, args| {
        let value = match command {
            "guest-sync-delimited" => {
                stream.get_mut().write_all(&[0xff])?;
                args["id"].clone()
            }
            "guest-ping" => json!({}),
            "guest-exec" => {
                let argv = args["arg"].as_array().context("guest arguments")?;
                pending = match scenario {
                    "workspace-artifact" | "workspace-success"
                        if argv.iter().any(|arg| arg == "-EncodedCommand") =>
                    {
                        let code = if scenario == "workspace-artifact" {
                            23
                        } else {
                            0
                        };
                        Pending::Workspace(workspace_command(argv, files, code)?)
                    }
                    _ if args["path"] == "job.exe" => {
                        record("guest", json!({"args": argv}))?;
                        Pending::Command
                    }
                    _ => {
                        record("provision", json!({}))?;
                        Pending::Provision
                    }
                };
                json!({"pid": 42})
            }
            "guest-exec-status" => match &pending {
                Pending::Workspace(status) => status.clone(),
                Pending::Provision => {
                    json!({"exited": true, "exitcode": if scenario == "unready" { 11 } else { 0 }})
                }
                Pending::Command => match scenario {
                    "combined-timeout" => json!({"exited": false}),
                    "cancel" => {
                        thread::sleep(Duration::from_secs(60));
                        guest_output(0)
                    }
                    "large-exit" => guest_output(256),
                    "ordinary-failure" => guest_output(23),
                    _ => guest_output(0),
                },
            },
            "guest-file-open" => {
                let path = args["path"].as_str().context("guest file path")?;
                let data = if args["mode"] == "rb" {
                    let Some(contents) = files.get(path) else {
                        return Ok(
                            json!({"error": {"class": "GenericError", "desc": "guest artifact is missing"}}),
                        );
                    };
                    contents.clone()
                } else {
                    Vec::new()
                };
                open_file = Some((path.to_owned(), Cursor::new(data)));
                json!(1)
            }
            "guest-file-write" => {
                let data = BASE64.decode(args["buf-b64"].as_str().context("file write bytes")?)?;
                let (_, file) = open_file.as_mut().context("file open for write")?;
                file.write_all(&data)?;
                json!({"count": data.len(), "eof": false})
            }
            "guest-file-read" => {
                let mut buffer =
                    vec![0; args["count"].as_u64().context("file read length")? as usize];
                let (_, file) = open_file.as_mut().context("file open for read")?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    json!({"count": 0, "eof": true})
                } else {
                    json!({"count": count, "eof": false, "buf-b64": BASE64.encode(&buffer[..count])})
                }
            }
            "guest-file-close" => {
                let (path, contents) = open_file.take().context("file to close")?;
                files.insert(path, contents.into_inner());
                json!({})
            }
            _ => anyhow::bail!("unexpected guest agent command {command}"),
        };
        Ok(json!({"return": value}))
    })
}

fn guest_output(exitcode: u32) -> Value {
    json!({
        "exited": true,
        "exitcode": exitcode,
        "out-data": BASE64.encode(b"guest output\n"),
        "err-data": BASE64.encode(b"guest diagnostics\n"),
    })
}

fn workspace_command(
    argv: &[Value],
    files: &mut HashMap<String, Vec<u8>>,
    exitcode: u32,
) -> Result<Value> {
    let script = BASE64.decode(
        argv.last()
            .and_then(Value::as_str)
            .context("encoded workspace script")?,
    )?;
    let (units, tail) = script.as_chunks::<2>();
    ensure!(
        tail.is_empty(),
        "workspace script has a truncated UTF-16 code unit"
    );
    let units: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    let script = String::from_utf16(&units)?;
    let operation = BASE64.decode(
        script
            .lines()
            .next()
            .and_then(|line| line.split('\'').nth(1))
            .context("workspace operation")?,
    )?;
    match operation.as_slice() {
        b"init" => Ok(
            json!({"exited": true, "exitcode": 0, "out-data": BASE64.encode(BASE64.encode(WORKSPACE_ROOT))}),
        ),
        b"run" => {
            let request: Value =
                serde_json::from_slice(&files[&format!(r"{WORKSPACE_ROOT}\request.json")])?;
            ensure!(request["program"] == "job.exe", "expected job.exe");
            let mut report = b"report: ".to_vec();
            report.extend_from_slice(
                &files[&format!(r"{WORKSPACE_ROOT}\workspace\inputs\fixture.dat")],
            );
            files.insert(
                format!(r"{WORKSPACE_ROOT}\workspace\-reports\test result.log"),
                report,
            );
            Ok(guest_output(exitcode))
        }
        b"prepare" | b"check" | b"remove" => Ok(json!({"exited": true, "exitcode": 0})),
        _ => anyhow::bail!("unexpected workspace operation"),
    }
}

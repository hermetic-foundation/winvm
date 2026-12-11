#[path = "support/fake.rs"]
mod fake;
#[path = "support/temp_dir.rs"]
mod temp_dir;

use std::cell::Cell;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, PipeReader};
use std::os::unix::fs::symlink;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use temp_dir::TempDir;

const BINARY: &str = env!("CARGO_BIN_EXE_winvm");

fn main() -> Result<()> {
    let mut args = env::args_os();
    let executable = args.next().context("test executable")?;
    let executable = Path::new(&executable);
    if let Some(tool) = executable.file_name().and_then(|name| name.to_str())
        && fake::TOOLS.contains(&tool)
    {
        return fake::run(tool);
    }
    if args.next().as_deref() == Some("--fake-descendant".as_ref()) {
        thread::sleep(Duration::from_secs(60));
        return Ok(());
    }

    type TestCase = (&'static str, fn(&Fixture));
    let tests: &[TestCase] = &[
        (
            "USB devices belong to the job",
            usb_devices_belong_to_the_job,
        ),
        ("parallel jobs", parallel_jobs),
        ("JSON exit codes and output", json_exit_codes),
        ("workspace artifacts and outcomes", workspace_artifacts),
        (
            "workspace and cache overlap",
            workspace_and_cache_cannot_overlap,
        ),
        (
            "setup timeout and descendant reclamation",
            setup_timeout_reclaims_descendant,
        ),
        (
            "setup failure and state reclamation",
            setup_failure_removes_state,
        ),
        ("cache waiter timeout", cache_waiter_leaves_builder_running),
        (
            "readiness timeout and helper reclamation",
            readiness_timeout_reclaims_helpers,
        ),
        (
            "execution shares setup deadline",
            execution_shares_setup_deadline,
        ),
        (
            "SIGTERM while guest command is running",
            sigterm_reclaims_guest,
        ),
        (
            "SIGTERM with blocked signal and closed stderr",
            sigterm_with_blocked_signal_and_closed_stderr,
        ),
        (
            "launcher group death",
            launcher_group_death_reclaims_helpers,
        ),
    ];
    for (name, test) in tests {
        eprintln!("test {name}");
        test(&Fixture::new()?);
    }
    Ok(())
}

struct Fixture {
    root: TempDir,
    next_job: Cell<usize>,
}

#[derive(Default)]
struct JobOptions<'a> {
    gate: Option<&'a Path>,
    cache: Option<&'a Path>,
    json: bool,
    block_sigterm: bool,
    args: Vec<OsString>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = TempDir::new("winvm-job-test")?;
        let directory = &root.0;
        fs::create_dir(directory.join("tmp"))?;
        fs::create_dir(directory.join("persistent"))?;
        File::create(directory.join("persistent/sentinel"))?;
        let iso = directory.join("source.iso");
        File::create(&iso)?;
        let me = env::current_exe()?;
        for tool in fake::TOOLS {
            symlink(&me, directory.join(tool))?;
        }
        let profile = File::create(directory.join("profile.json"))?;
        serde_json::to_writer(
            profile,
            &json!({
                "name": "winvm",
                "cpus": 2,
                "memoryMiB": 4096,
                "diskGiB": 80,
                "imageName": "Windows 11 Enterprise LTSC",
                "localUser": "winvm",
                "qemu": directory.join("qemu"),
                "qemuImg": directory.join("qemu-img"),
                "swtpm": directory.join("swtpm"),
                "firmware": iso,
                "variablesMs": iso,
                "virtioIso": iso,
            }),
        )?;
        Ok(Self {
            root,
            next_job: Cell::new(0),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.0.join(name)
    }

    fn start(&self, scenario: &str, timeout: &str, options: JobOptions<'_>) -> Job {
        self.spawn(scenario, timeout, options).expect("start winvm")
    }

    fn spawn(&self, scenario: &str, timeout: &str, options: JobOptions<'_>) -> io::Result<Job> {
        let id = self.next_job.get();
        self.next_job.set(id + 1);
        let events = self.path(&format!("{id}.jsonl"));
        let stdout = self.path(&format!("{id}.out"));
        let stderr = self.path(&format!("{id}.err"));
        File::create(&events)?;
        let mut command = Command::new(BINARY);
        command
            .arg("run")
            .arg("--iso")
            .arg(self.path("source.iso"))
            .args(["--timeout", timeout])
            .env("TMPDIR", self.path("tmp"))
            .env("WINVM_PROFILE", self.path("profile.json"))
            .env("WINVM_PREPARE_MEDIA", self.path("prepare-media"))
            .env("WINVM_STATE_DIR", self.path("persistent"))
            .env("WINVM_PASSWORD_FILE", self.path("missing-password"))
            .env("WINVM_TEST_EVENTS", &events)
            .env("WINVM_TEST_SCENARIO", scenario)
            .env_remove("WINVM_TEST_GATE")
            .stdout(File::create(&stdout)?);
        if let Some(gate) = options.gate {
            command.env("WINVM_TEST_GATE", gate);
        }
        if let Some(cache) = options.cache {
            command.arg("--base-cache").arg(cache);
        }
        if options.json {
            command.arg("--json");
        }
        command
            .args(options.args)
            .args(["--", "job.exe", "one argument", ""]);
        let stderr_file = File::create(&stderr)?;
        let stderr_pipe = if options.block_sigterm {
            let (reader, writer) = io::pipe()?;
            command.stderr(Stdio::from(writer));
            Some(reader)
        } else {
            command.stderr(stderr_file);
            None
        };
        let block_sigterm = options.block_sigterm;
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if block_sigterm {
                    let mut signals = std::mem::zeroed();
                    libc::sigemptyset(&mut signals);
                    libc::sigaddset(&mut signals, libc::SIGTERM);
                    if libc::sigprocmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut()) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        Ok(Job {
            child: command.spawn()?,
            events,
            stdout,
            stderr,
            stderr_pipe,
        })
    }

    fn assert_reclaimed(&self, job: &Job) {
        let temp = self.path("tmp");
        assert!(fs::read_dir(&temp).unwrap().next().is_none());
        assert!(
            job.live_helpers().unwrap().is_empty(),
            "helper survived: {:?}",
            job.events()
        );
        let persistent = fs::read_dir(self.path("persistent"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(persistent, ["sentinel"]);
    }

    fn assert_timeout(&self, job: &mut Job, json: bool) {
        let output = job.finish(8);
        exit_code(&output, 124);
        if json {
            let result = result(&output);
            assert_eq!(result["outcome"], "timeout");
            assert!(result["exitCode"].is_null());
            assert_eq!(result["error"], "job deadline exceeded");
        } else {
            assert!(stderr(&output).contains("job deadline exceeded"));
        }
        self.assert_reclaimed(job);
    }
}

struct Job {
    child: Child,
    events: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
    stderr_pipe: Option<PipeReader>,
}

impl Job {
    fn events(&self) -> Result<Vec<Value>> {
        fs::read(&self.events)?
            .split_inclusive(|&byte| byte == b'\n')
            .take_while(|line| line.ends_with(b"\n"))
            .map(|line| Ok(serde_json::from_slice(line)?))
            .collect()
    }

    fn wait_event(&mut self, event: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let events = self.events().unwrap();
            if let Some(value) = events.iter().find(|value| value["event"] == event) {
                return value.clone();
            }
            if self.child.try_wait().unwrap().is_some() {
                panic!(
                    "winvm exited before {event}: {:?}, events: {events:?}",
                    self.finish(2)
                );
            }
            assert!(
                Instant::now() < deadline,
                "no {event} event from winvm: {events:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn live_helpers(&self) -> Result<Vec<u32>> {
        Ok(self
            .events()?
            .iter()
            .filter_map(|event| {
                if !matches!(event["event"].as_str(), Some("spawn" | "descendant")) {
                    return None;
                }
                let pid = u32::try_from(event["pid"].as_u64()?).ok()?;
                let started = event["started"].as_str()?;
                (fake::start_time(pid).as_deref() == Some(started)).then_some(pid)
            })
            .collect())
    }

    fn finish(&mut self, seconds: u64) -> Output {
        assert!(
            wait_until(seconds, || self.child.try_wait().unwrap().is_some()),
            "winvm timed out"
        );
        Output {
            status: self.child.wait().unwrap(),
            stdout: fs::read(&self.stdout).unwrap(),
            stderr: fs::read(&self.stderr).unwrap(),
        }
    }

    fn signal(&self, signal: libc::c_int) {
        send_signal(self.child.id() as libc::pid_t, signal).unwrap();
    }

    fn kill_group(&self) {
        send_signal(-(self.child.id() as libc::pid_t), libc::SIGKILL).unwrap();
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        for pid in self.live_helpers().unwrap_or_default() {
            let _ = send_signal(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

fn send_signal(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    if unsafe { libc::kill(pid, signal) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_until(seconds: u64, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn exit_code(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        stderr(output)
    );
}

fn stderr(output: &Output) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(&output.stderr)
}

fn result(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("job result JSON")
}

fn assert_guest_streams(result: &Value) {
    assert_eq!(
        BASE64
            .decode(result["stdoutBase64"].as_str().unwrap())
            .unwrap(),
        b"guest output\n"
    );
    assert_eq!(
        BASE64
            .decode(result["stderrBase64"].as_str().unwrap())
            .unwrap(),
        b"guest diagnostics\n"
    );
}

fn usb_devices_belong_to_the_job(fixture: &Fixture) {
    let usb_args = || {
        ["--usb", "001/005", "--usb", "001/006"]
            .map(OsString::from)
            .to_vec()
    };
    let mut job = fixture.start(
        "success",
        "10s",
        JobOptions {
            args: usb_args(),
            ..Default::default()
        },
    );
    exit_code(&job.finish(10), 0);
    assert_eq!(
        job.wait_event("qemu-devices")["devices"],
        json!([
            "qemu-xhci,id=winvm-usb",
            "usb-host,bus=winvm-usb.0,hostbus=1,hostaddr=5",
            "usb-host,bus=winvm-usb.0,hostbus=1,hostaddr=6",
        ])
    );
    fixture.assert_reclaimed(&job);

    let mut builder = fixture.start(
        "unready",
        "15s",
        JobOptions {
            cache: Some(&fixture.path("base-cache")),
            args: usb_args(),
            ..Default::default()
        },
    );
    assert_eq!(builder.wait_event("qemu-devices")["devices"], json!([]));
    builder.signal(libc::SIGTERM);
    exit_code(&builder.finish(5), 143);
    fixture.assert_reclaimed(&builder);
}

fn parallel_jobs(fixture: &Fixture) {
    let gate = fixture.path("gate");
    let mut jobs = [0, 1].map(|_| {
        fixture.start(
            "ordinary-failure",
            "15s",
            JobOptions {
                gate: Some(&gate),
                ..Default::default()
            },
        )
    });
    let [first, second] = jobs.each_mut().map(|job| job.wait_event("prepare"));
    assert_ne!(first["state"], second["state"]);
    assert_ne!(first["password_digest"], second["password_digest"]);
    for event in [first, second] {
        assert_eq!(
            Path::new(event["state"].as_str().unwrap()).parent(),
            Some(fixture.path("tmp").as_path())
        );
        assert_eq!(event["state_mode"], 0o700);
        assert_eq!(event["password_mode"], 0o600);
        assert_eq!(event["password_ok"], true);
    }
    File::create(gate).unwrap();
    for job in &mut jobs {
        let output = job.finish(10);
        exit_code(&output, 1);
        assert_eq!(output.stdout, b"guest output\n");
        assert!(stderr(&output).contains("guest diagnostics\n"));
        assert_eq!(job.wait_event("guest")["args"], json!(["one argument", ""]));
    }
    for job in &jobs {
        fixture.assert_reclaimed(job);
    }
}

fn json_exit_codes(fixture: &Fixture) {
    for (scenario, code, status, outcome) in [
        ("success", 0, 0, "success"),
        ("large-exit", 256, 1, "testFailure"),
    ] {
        let mut job = fixture.start(
            scenario,
            "10s",
            JobOptions {
                json: true,
                ..Default::default()
            },
        );
        let output = job.finish(10);
        exit_code(&output, status);
        let result = result(&output);
        assert_eq!(result["schemaVersion"], 1);
        assert_eq!(result["outcome"], outcome);
        assert_eq!(result["exitCode"], code);
        assert_guest_streams(&result);
        if scenario == "large-exit" {
            assert!(stderr(&output).contains("installer diagnostics"));
        }
        fixture.assert_reclaimed(&job);
    }
}

fn workspace_artifacts(fixture: &Fixture) {
    let artifact = "-reports/test result.log";
    let missing = "reports/missing.xml";
    let cases = [
        ("workspace-artifact", false, 1, 23, "testFailure"),
        ("workspace-artifact", true, 1, 23, "testFailure"),
        ("workspace-success", true, 125, 0, "hostError"),
    ];
    for (index, (scenario, request_missing, status, code, outcome)) in cases.into_iter().enumerate()
    {
        let workspace = fixture.path(&format!("test workspace {index}"));
        fs::create_dir_all(workspace.join("inputs")).unwrap();
        fs::write(workspace.join("inputs/fixture.dat"), b"\0input\xff").unwrap();
        let mut args = vec!["--workspace".into(), workspace.clone().into_os_string()];
        if request_missing {
            args.push(format!("--artifact={missing}").into());
        }
        args.push(format!("--artifact={artifact}").into());
        let mut job = fixture.start(
            scenario,
            "15s",
            JobOptions {
                json: true,
                args,
                ..Default::default()
            },
        );
        let output = job.finish(15);
        exit_code(&output, status);
        let result = result(&output);
        assert_eq!(result["outcome"], outcome);
        assert_eq!(result["exitCode"], code);
        assert_guest_streams(&result);
        if request_missing {
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("copy artifact {missing}"))
            );
            assert!(!workspace.join(missing).exists());
        } else {
            assert!(result["error"].is_null());
        }
        assert_eq!(
            fs::read(workspace.join(artifact)).unwrap(),
            b"report: \0input\xff"
        );
        fixture.assert_reclaimed(&job);
    }
}

fn workspace_and_cache_cannot_overlap(fixture: &Fixture) {
    let workspace = fixture.path("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut job = fixture.start(
        "setup-failed",
        "5s",
        JobOptions {
            cache: Some(&workspace.join("base-cache")),
            json: true,
            args: vec!["--workspace".into(), workspace.as_os_str().into()],
            ..Default::default()
        },
    );
    let output = job.finish(5);
    exit_code(&output, 125);
    let result = result(&output);
    assert_eq!(result["outcome"], "hostError");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("workspace and Windows base cache directories must not overlap")
    );
    assert!(job.events().unwrap().is_empty());
    fixture.assert_reclaimed(&job);
}

fn setup_timeout_reclaims_descendant(fixture: &Fixture) {
    let mut job = fixture.start("prepare-timeout", "2s", JobOptions::default());
    job.wait_event("descendant");
    fixture.assert_timeout(&mut job, false);
}

fn setup_failure_removes_state(fixture: &Fixture) {
    let mut job = fixture.start(
        "setup-failed",
        "5s",
        JobOptions {
            json: true,
            ..Default::default()
        },
    );
    let output = job.finish(5);
    exit_code(&output, 125);
    let result = result(&output);
    assert_eq!(result["outcome"], "hostError");
    assert!(result["exitCode"].is_null());
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Windows media preparation failed")
    );
    fixture.assert_reclaimed(&job);
}

fn cache_waiter_leaves_builder_running(fixture: &Fixture) {
    let cache = fixture.path("base-cache");
    let mut builder = fixture.start(
        "prepare-timeout",
        "15s",
        JobOptions {
            cache: Some(&cache),
            ..Default::default()
        },
    );
    builder.wait_event("descendant");
    let entries = fs::read_dir(&cache)
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one cache entry");
    };
    let entry = entry.path();
    let builds = fs::read_dir(&entry)
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    let builds = builds
        .iter()
        .filter(|build| build.file_name().to_string_lossy().starts_with("build-"))
        .collect::<Vec<_>>();
    let [abandoned] = builds.as_slice() else {
        panic!("expected one pending build");
    };
    let abandoned = abandoned.path();

    let mut waiter = fixture.start(
        "success",
        "1s",
        JobOptions {
            cache: Some(&cache),
            json: true,
            ..Default::default()
        },
    );
    let output = waiter.finish(5);
    exit_code(&output, 124);
    let result = result(&output);
    assert_eq!(result["outcome"], "timeout");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("job deadline exceeded")
    );
    assert!(waiter.events().unwrap().is_empty());
    assert!(builder.child.try_wait().unwrap().is_none());
    assert!(abandoned.is_dir());

    builder.signal(libc::SIGTERM);
    exit_code(&builder.finish(5), 143);
    fixture.assert_reclaimed(&builder);
    assert!(!entry.join("base").exists());

    let mut retry = fixture.start(
        "setup-failed",
        "5s",
        JobOptions {
            cache: Some(&cache),
            ..Default::default()
        },
    );
    let output = retry.finish(5);
    exit_code(&output, 125);
    assert!(stderr(&output).contains("Windows media preparation failed"));
    fixture.assert_reclaimed(&retry);
    assert!(!abandoned.exists());
    assert!(!entry.join("base").exists());
}

fn readiness_timeout_reclaims_helpers(fixture: &Fixture) {
    let mut job = fixture.start("unready", "4s", JobOptions::default());
    job.wait_event("provision");
    fixture.assert_timeout(&mut job, false);
    assert!(
        job.events()
            .unwrap()
            .iter()
            .all(|event| event["event"] != "guest")
    );
}

fn execution_shares_setup_deadline(fixture: &Fixture) {
    let start = Instant::now();
    let mut job = fixture.start(
        "combined-timeout",
        "6s",
        JobOptions {
            json: true,
            ..Default::default()
        },
    );
    job.wait_event("guest");
    fixture.assert_timeout(&mut job, true);
    assert!(start.elapsed() < Duration::from_millis(7_500));
}

fn sigterm_reclaims_guest(fixture: &Fixture) {
    let mut job = fixture.start(
        "cancel",
        "15s",
        JobOptions {
            json: true,
            ..Default::default()
        },
    );
    job.wait_event("guest");
    job.signal(libc::SIGTERM);
    let output = job.finish(5);
    exit_code(&output, 143);
    assert_eq!(result(&output)["outcome"], "cancelled");
    fixture.assert_reclaimed(&job);
}

fn sigterm_with_blocked_signal_and_closed_stderr(fixture: &Fixture) {
    let mut job = fixture.start(
        "prepare-timeout",
        "15s",
        JobOptions {
            block_sigterm: true,
            ..Default::default()
        },
    );
    job.wait_event("descendant");
    drop(job.stderr_pipe.take().unwrap());
    job.signal(libc::SIGTERM);
    exit_code(&job.finish(5), 143);
    fixture.assert_reclaimed(&job);
}

fn launcher_group_death_reclaims_helpers(fixture: &Fixture) {
    for (scenario, event) in [("prepare-timeout", "descendant"), ("cancel", "guest")] {
        let mut job = fixture.start(scenario, "15s", JobOptions::default());
        job.wait_event(event);
        job.kill_group();
        assert_eq!(job.finish(5).status.signal(), Some(libc::SIGKILL));
        assert!(
            wait_until(5, || {
                fs::read_dir(fixture.path("tmp")).unwrap().next().is_none()
                    && job.live_helpers().unwrap().is_empty()
            }),
            "orphan cleanup did not finish: {:?}",
            job.events()
        );
        fixture.assert_reclaimed(&job);
    }
}

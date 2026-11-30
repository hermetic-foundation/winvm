use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

const POLL: Duration = Duration::from_millis(25);
static CANCEL_SIGNAL: AtomicI32 = AtomicI32::new(0);

pub fn run(
    iso: Option<&Path>,
    base_cache: Option<&Path>,
    timeout: Duration,
    argv: &[String],
) -> Result<i32> {
    let deadline = monotonic_now()? + timeout;
    watch_for_cancellation()?;

    let (launcher, owner) = UnixStream::pair().context("create job cancellation channel")?;
    owner.set_nonblocking(true)?;
    let owner: OwnedFd = owner.into();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("run-owner")
        .arg("--deadline-ns")
        .arg(deadline.as_nanos().to_string())
        .env_remove("WINVM_STATE_DIR")
        .env_remove("WINVM_PASSWORD_FILE")
        .stdin(owner);
    append_guest_args(&mut command, iso, base_cache, argv);
    crate::vm::start_session(&mut command);

    ensure!(monotonic_now()? < deadline, "job deadline exceeded");
    let mut child = command.spawn().context("start job owner")?;
    loop {
        if let Some(status) = child.try_wait().context("wait for job owner")? {
            return status.code().with_context(|| format!("job owner {status}"));
        }
        let signal = CANCEL_SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            drop(launcher);
            child.wait().context("wait for job cleanup")?;
            return Ok(128 + signal);
        }
        thread::sleep(POLL);
    }
}

pub fn own(
    iso: Option<&Path>,
    base_cache: Option<&Path>,
    deadline_ns: u64,
    argv: &[String],
) -> Result<i32> {
    let deadline = Duration::from_nanos(deadline_ns);
    watch_for_cancellation()?;
    // Adopt orphaned VM and setup processes so they can be reaped before deleting state.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error()).context("own job subprocesses");
    }
    if let Some(reason) = interruption(deadline)? {
        return reason.exit_code();
    }
    let dir = job_directory()?;
    let outcome = run_worker(&dir, iso, base_cache, argv, deadline);
    fs::remove_dir_all(&dir).with_context(|| format!("remove job state {}", dir.display()))?;
    outcome
}

fn job_directory() -> Result<PathBuf> {
    let path = std::env::temp_dir().join("winvm-job.XXXXXX");
    let mut template = CString::new(path.as_os_str().as_bytes())?.into_bytes_with_nul();
    let dir = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
    if dir.is_null() {
        return Err(io::Error::last_os_error()).context("create private job state directory");
    }
    let path = unsafe { CStr::from_ptr(dir) };
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn append_guest_args(
    command: &mut Command,
    iso: Option<&Path>,
    base_cache: Option<&Path>,
    argv: &[String],
) {
    if let Some(iso) = iso {
        command.arg("--iso").arg(iso);
    }
    if let Some(cache) = base_cache {
        command.arg("--base-cache").arg(cache);
    }
    command.arg("--").args(argv);
}

fn run_worker(
    dir: &Path,
    iso: Option<&Path>,
    base_cache: Option<&Path>,
    argv: &[String],
    deadline: Duration,
) -> Result<i32> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("run-worker")
        .arg("--job-dir")
        .arg(dir)
        .stdin(Stdio::null());
    append_guest_args(&mut command, iso, base_cache, argv);
    crate::vm::start_session(&mut command);
    crate::vm::kill_on_parent_exit(&mut command);

    if let Some(reason) = interruption(deadline)? {
        return reason.exit_code();
    }
    let mut worker = command.spawn().context("start job worker")?;
    let outcome = wait_for_worker(worker.id(), deadline);
    let status = stop_worker_group(&mut worker)?;
    match outcome? {
        Some(reason) => reason.exit_code(),
        None => status
            .code()
            .with_context(|| format!("job worker {status}")),
    }
}

enum Interruption {
    Deadline,
    Cancelled(i32),
}

impl Interruption {
    fn exit_code(self) -> Result<i32> {
        match self {
            Self::Deadline => bail!("job deadline exceeded"),
            Self::Cancelled(signal) => Ok(128 + signal),
        }
    }
}

fn wait_for_worker(pid: u32, deadline: Duration) -> Result<Option<Interruption>> {
    loop {
        if let Some(reason) = interruption(deadline)? {
            return Ok(Some(reason));
        }

        // Keep the worker PID reserved until the signal has reached its process group.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("wait for job worker");
        }
        if unsafe { info.si_pid() } != 0 {
            return interruption(deadline);
        }
        thread::sleep(POLL.min(deadline.saturating_sub(monotonic_now()?)));
    }
}

fn interruption(deadline: Duration) -> Result<Option<Interruption>> {
    let signal = CANCEL_SIGNAL.load(Ordering::Relaxed);
    if signal != 0 {
        return Ok(Some(Interruption::Cancelled(signal)));
    }
    // The launcher closes its end of the socket on cancellation or when it dies.
    match io::stdin().read(&mut [0]) {
        Ok(0) => return Ok(Some(Interruption::Cancelled(libc::SIGTERM))),
        Ok(_) => bail!("unexpected data on job cancellation channel"),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error).context("read job cancellation channel"),
    }
    Ok((monotonic_now()? >= deadline).then_some(Interruption::Deadline))
}

fn monotonic_now() -> Result<Duration> {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } < 0 {
        return Err(io::Error::last_os_error()).context("read monotonic clock for job deadline");
    }
    Ok(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

fn stop_worker_group(worker: &mut Child) -> Result<std::process::ExitStatus> {
    let group = -(worker.id() as libc::pid_t);
    if unsafe { libc::kill(group, libc::SIGKILL) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("stop job processes");
        }
    }
    let status = worker.wait().context("reap job worker")?;
    loop {
        if unsafe { libc::waitpid(group, std::ptr::null_mut(), 0) } >= 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return Ok(status),
            _ => return Err(error).context("reap job processes"),
        }
    }
}

fn watch_for_cancellation() -> Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = cancel as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) < 0 {
                return Err(io::Error::last_os_error()).context("handle job cancellation");
            }
            libc::sigaddset(&mut signals, signal);
        }
        action.sa_sigaction = libc::SIG_DFL;
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) < 0 {
            return Err(io::Error::last_os_error()).context("enable reaping job processes");
        }
        if libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) < 0 {
            return Err(io::Error::last_os_error()).context("unblock job cancellation signals");
        }
    }
    Ok(())
}

extern "C" fn cancel(signal: libc::c_int) {
    let _ = CANCEL_SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);
const PASSWORD: &str = "  café example-secret 密码  \n";
const PROMPT: &[u8] = b"Windows password: ";

fn check(binary: &Path, directory: &Path) -> Result<()> {
    for (name, input) in [
        ("entered", Input::Password),
        ("interrupted", Input::Interrupt),
        ("eof", Input::EndOfFile),
        ("terminated", Input::Terminate),
    ] {
        check_terminal(binary, &directory.join(name), input)
            .with_context(|| format!("password terminal case: {name}"))?;
    }
    Ok(())
}

enum Input {
    Password,
    Interrupt,
    EndOfFile,
    Terminate,
}

fn check_terminal(binary: &Path, path: &Path, input: Input) -> Result<()> {
    let (mut master, terminal) = open_pty()?;
    let original = terminal_settings(&terminal)?;
    ensure!(
        original.c_lflag & libc::ECHO != 0,
        "test terminal starts with echo disabled"
    );
    let mut process = Process(
        Command::new(binary)
            .args(["create-password-file", "--stdin"])
            .arg(path)
            .stdin(Stdio::from(terminal.try_clone()?))
            .stdout(Stdio::from(terminal.try_clone()?))
            .stderr(Stdio::from(terminal.try_clone()?))
            .spawn()?,
    );

    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    let deadline = Instant::now() + TIMEOUT;
    while !contains(&output, PROMPT) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero() && readable(&master, remaining)?,
            "password prompt timed out"
        );
        let count = master.read(&mut buffer)?;
        ensure!(count > 0, "terminal closed before the password prompt");
        output.extend_from_slice(&buffer[..count]);
    }
    ensure!(
        terminal_settings(&terminal)?.c_lflag & (libc::ECHO | libc::ECHONL) == 0,
        "the password prompt left echo enabled"
    );

    let expected_status = match input {
        Input::Password => {
            master.write_all(PASSWORD.as_bytes())?;
            0
        }
        Input::Interrupt => {
            master.write_all(b"example-secret")?;
            master.write_all(&[original.c_cc[libc::VINTR]])?;
            125
        }
        Input::EndOfFile => {
            master.write_all(&[original.c_cc[libc::VEOF]])?;
            125
        }
        Input::Terminate => {
            if unsafe { libc::kill(process.0.id() as libc::pid_t, libc::SIGTERM) } < 0 {
                return Err(io::Error::last_os_error()).context("send SIGTERM");
            }
            128 + libc::SIGTERM
        }
    };
    let status = process.wait()?;
    let restored = terminal_settings(&terminal)?;
    ensure!(
        restored.c_iflag == original.c_iflag
            && restored.c_oflag == original.c_oflag
            && restored.c_cflag == original.c_cflag
            && restored.c_lflag == original.c_lflag
            && restored.c_line == original.c_line
            && restored.c_cc == original.c_cc
            && restored.c_ispeed == original.c_ispeed
            && restored.c_ospeed == original.c_ospeed,
        "password entry did not restore the terminal settings"
    );

    while readable(&master, Duration::ZERO)? {
        let count = master.read(&mut buffer)?;
        ensure!(count > 0, "terminal closed while collecting output");
        output.extend_from_slice(&buffer[..count]);
    }
    ensure!(
        !contains(&output, b"example-secret"),
        "password appeared in terminal output"
    );
    ensure!(
        status.code() == Some(expected_status),
        "expected exit code {expected_status}, got {status}"
    );
    if matches!(input, Input::Password) {
        ensure!(
            fs::read(path)? == PASSWORD.as_bytes(),
            "password file bytes changed"
        );
        ensure!(
            fs::metadata(path)?.permissions().mode() & 0o7777 == 0o600,
            "password file mode differs from 0600"
        );
    } else {
        ensure!(
            !path.try_exists()?,
            "cancelled password entry created a file"
        );
    }
    Ok(())
}

fn open_pty() -> Result<(File, File)> {
    let mut master = 0;
    let mut terminal = 0;
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut terminal,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error()).context("open pseudoterminal");
    }
    let master = unsafe { File::from_raw_fd(master) };
    let terminal = unsafe { File::from_raw_fd(terminal) };
    for file in [&master, &terminal] {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error()).context("set close-on-exec on pseudoterminal");
        }
    }
    Ok((master, terminal))
}

fn terminal_settings(terminal: &File) -> Result<libc::termios> {
    let mut settings = MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error()).context("read terminal settings");
    }
    Ok(unsafe { settings.assume_init() })
}

fn readable(file: &File, duration: Duration) -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let milliseconds = duration.as_millis().try_into()?;
    if unsafe { libc::poll(&mut fd, 1, milliseconds) } < 0 {
        return Err(io::Error::last_os_error()).context("poll terminal output");
    }
    Ok(fd.revents & libc::POLLIN != 0)
}

fn contains(output: &[u8], needle: &[u8]) -> bool {
    output.windows(needle.len()).any(|window| window == needle)
}

struct Process(Child);

impl Process {
    fn wait(&mut self) -> Result<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                bail!("password command timed out");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[path = "support/temp_dir.rs"]
mod temp_dir;

#[test]
fn restores_the_terminal_without_echoing_the_password() -> Result<()> {
    let directory = temp_dir::TempDir::new("winvm-tty-test")?;
    let binary =
        std::env::var_os("WINVM_TEST_BINARY").unwrap_or_else(|| env!("CARGO_BIN_EXE_winvm").into());
    check(Path::new(&binary), &directory.0)
}

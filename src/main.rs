mod base;
mod instance;
mod job;
mod job_result;
mod protocol;
mod usb;
mod vm;
mod workspace;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use crate::usb::UsbDevice;
use crate::vm::BootOptions;
use crate::workspace::WorkspaceArgs;

#[derive(Parser)]
#[command(about = "Install and manage an unattended Windows VM on KVM")]
struct Cli {
    /// Private directory for a persistent VM's disk, firmware and TPM state.
    #[arg(long, global = true, env = "WINVM_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct UsbArgs {
    /// Pass a host USB device from lsusb to this VM. Repeat for multiple devices.
    #[arg(long, value_name = "BUS/DEVICE")]
    usb: Vec<UsbDevice>,
}

#[derive(Subcommand)]
enum Command {
    /// Create a private file for the initial Windows password.
    CreatePasswordFile {
        /// Read the password from stdin and fail if the destination exists.
        #[arg(long)]
        stdin: bool,
        /// Destination path. By default, generate a password or reuse a valid file.
        path: PathBuf,
    },
    /// Run one command in a private VM and discard the VM afterwards.
    Run {
        /// Reuse an installed Windows base from this private runner cache.
        #[arg(long)]
        base_cache: Option<PathBuf>,
        /// Return a JSON result with separate base64-encoded guest logs.
        #[arg(long)]
        json: bool,
        /// Use a local LTSC ISO instead of downloading Microsoft's evaluation ISO.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// Total time for installation, provisioning, guest execution and file transfers.
        #[arg(long, default_value = "45m", value_parser = duration)]
        timeout: Duration,
        #[command(flatten)]
        usb: UsbArgs,
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Install a new VM or start an existing VM.
    Up {
        /// Reuse an installed Windows base from this private runner cache.
        #[arg(long)]
        base_cache: Option<PathBuf>,
        /// Use a local LTSC ISO instead of downloading Microsoft's evaluation ISO.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// File containing the initial Windows password on one UTF-8 line.
        #[arg(long, env = "WINVM_PASSWORD_FILE")]
        password_file: Option<PathBuf>,
        /// Open the Windows console in a local window.
        #[arg(long)]
        gui: bool,
        /// Wait for Windows setup, provisioning and the local account.
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value = "45m", value_parser = duration)]
        timeout: Duration,
        #[command(flatten)]
        usb: UsbArgs,
    },
    /// Report the current machine and guest status.
    Status {
        /// Return a single machine-readable JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Run a command as the Windows guest agent service account.
    Exec {
        #[arg(long, default_value = "5m", value_parser = duration)]
        timeout: Duration,
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Shut down Windows and wait for the virtual machine to exit.
    Stop {
        #[arg(long, default_value = "2m", value_parser = duration)]
        timeout: Duration,
        /// Power off immediately. Unsaved guest data can be lost.
        #[arg(long)]
        force: bool,
    },
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        console: bool,
        #[command(flatten)]
        usb: UsbArgs,
    },
    #[command(hide = true)]
    RunOwner {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        deadline_ns: u64,
        #[arg(long, allow_hyphen_values = true)]
        base_cache: Option<PathBuf>,
        #[arg(long, allow_hyphen_values = true)]
        iso: Option<PathBuf>,
        #[command(flatten)]
        usb: UsbArgs,
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    #[command(hide = true)]
    RunWorker {
        #[arg(long, allow_hyphen_values = true)]
        job_dir: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        base_cache: Option<PathBuf>,
        #[arg(long, allow_hyphen_values = true)]
        iso: Option<PathBuf>,
        #[command(flatten)]
        usb: UsbArgs,
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

fn duration(value: &str) -> std::result::Result<Duration, String> {
    let duration = humantime::parse_duration(value).map_err(|error| error.to_string())?;
    if duration.is_zero() || duration > Duration::from_secs(86_400) {
        return Err("expected a duration between 1 ns and 24 h".into());
    }
    Ok(duration)
}

fn run() -> Result<u8> {
    let cli = Cli::parse();
    let command = match cli.command {
        Command::CreatePasswordFile { stdin, path } => {
            unsafe { libc::umask(0o077) };
            let source = if stdin {
                instance::PasswordFileSource::Stdin
            } else {
                instance::PasswordFileSource::Generated
            };
            instance::create_password_file(&path, source)?;
            return Ok(0);
        }
        Command::Run {
            base_cache,
            iso,
            timeout,
            usb: UsbArgs { usb },
            workspace,
            argv,
            json,
        } => {
            return job::run(
                BootOptions {
                    iso: iso.as_deref(),
                    base_cache: base_cache.as_deref(),
                    usb: &usb,
                },
                timeout,
                &workspace,
                &argv,
                json,
            );
        }
        Command::RunOwner {
            deadline_ns,
            base_cache,
            iso,
            usb: UsbArgs { usb },
            workspace,
            argv,
            json,
        } => {
            return job::own(
                BootOptions {
                    iso: iso.as_deref(),
                    base_cache: base_cache.as_deref(),
                    usb: &usb,
                },
                deadline_ns,
                &workspace,
                &argv,
                json,
            );
        }
        Command::RunWorker {
            job_dir,
            base_cache,
            iso,
            usb: UsbArgs { usb },
            workspace,
            argv,
        } => {
            job::work(
                &job_dir,
                BootOptions {
                    iso: iso.as_deref(),
                    base_cache: base_cache.as_deref(),
                    usb: &usb,
                },
                &workspace,
                &argv,
            )?;
            return Ok(0);
        }
        command => command,
    };
    let (profile, profile_bytes) = instance::Profile::load()?;
    let dir = match (&command, cli.state_dir) {
        (_, Some(dir)) => dir,
        (
            Command::Up {
                base_cache: Some(_),
                ..
            },
            None,
        ) => {
            bail!("--base-cache requires --state-dir or WINVM_STATE_DIR for this job")
        }
        (_, None) => instance::default_directory(&profile.name)?,
    };
    let instance = instance::Instance::open(&dir, profile, profile_bytes)?;
    match command {
        Command::Up {
            base_cache,
            iso,
            password_file,
            gui,
            wait,
            timeout,
            usb: UsbArgs { usb },
        } => vm::up(
            &instance,
            BootOptions {
                iso: iso.as_deref(),
                base_cache: base_cache.as_deref(),
                usb: &usb,
            },
            password_file.as_deref(),
            gui,
            wait,
            timeout,
        )?,
        Command::Status { json } => {
            let status = vm::status(&instance)?;
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                println!(
                    "{}: {} (ready: {}, installed: {})",
                    instance.profile.name, status.state, status.ready, status.installed
                );
            }
        }
        Command::Exec {
            timeout,
            workspace,
            argv,
        } => {
            let workspace = workspace.open(&instance.dir, None)?;
            return job_result::report_exec(vm::exec(
                &instance,
                &argv,
                workspace.as_ref(),
                Some(timeout),
            )?);
        }
        Command::Stop { timeout, force } => vm::stop(&instance, timeout, force)?,
        Command::Supervise {
            console,
            usb: UsbArgs { usb },
        } => vm::supervise(&instance, console, &usb).context("VM supervisor")?,
        Command::CreatePasswordFile { .. }
        | Command::Run { .. }
        | Command::RunOwner { .. }
        | Command::RunWorker { .. } => unreachable!(),
    }
    Ok(0)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(code) => std::process::ExitCode::from(code),
        Err(error) => {
            eprintln!("winvm: {error:#}");
            std::process::ExitCode::from(125)
        }
    }
}

mod instance;
mod job;
mod job_result;
mod protocol;
mod vm;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Install and manage an unattended Windows VM on KVM")]
struct Cli {
    /// Private directory for a persistent VM's disk, firmware and TPM state.
    #[arg(long, global = true, env = "WINVM_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run one command in a fresh VM and discard the VM afterwards.
    Run {
        /// Return a JSON result with separate base64-encoded guest logs.
        #[arg(long)]
        json: bool,
        /// Use a local LTSC ISO instead of downloading Microsoft's evaluation ISO.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// Total time for installation, boot, provisioning and guest execution.
        #[arg(long, default_value = "45m", value_parser = duration)]
        timeout: Duration,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Install a new VM or start an existing VM.
    Up {
        /// Use a local LTSC ISO instead of downloading Microsoft's evaluation ISO.
        #[arg(long)]
        iso: Option<PathBuf>,
        /// File containing the initial Windows password on one UTF-8 line.
        #[arg(long, env = "WINVM_PASSWORD_FILE")]
        password_file: Option<PathBuf>,
        /// Wait for Windows setup, provisioning and the local account.
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value = "45m", value_parser = duration)]
        timeout: Duration,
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
    Supervise,
    #[command(hide = true)]
    RunOwner {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        deadline_ns: u64,
        #[arg(long, allow_hyphen_values = true)]
        iso: Option<PathBuf>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    #[command(hide = true)]
    RunWorker {
        #[arg(long, allow_hyphen_values = true)]
        job_dir: PathBuf,
        #[arg(long, allow_hyphen_values = true)]
        iso: Option<PathBuf>,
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
        Command::Run {
            iso,
            timeout,
            argv,
            json,
        } => return job::run(iso.as_deref(), timeout, &argv, json),
        Command::RunOwner {
            deadline_ns,
            iso,
            argv,
            json,
        } => return job::own(iso.as_deref(), deadline_ns, &argv, json),
        Command::RunWorker { job_dir, iso, argv } => {
            job::work(&job_dir, iso.as_deref(), &argv)?;
            return Ok(0);
        }
        command => command,
    };
    let (profile, profile_bytes) = instance::Profile::load()?;
    let dir = match cli.state_dir {
        Some(dir) => dir,
        None => instance::default_directory(&profile.name)?,
    };
    let instance = instance::Instance::open(&dir, profile, profile_bytes)?;
    match command {
        Command::Up {
            iso,
            password_file,
            wait,
            timeout,
        } => vm::up(
            &instance,
            iso.as_deref(),
            password_file.as_deref(),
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
        Command::Exec { timeout, argv } => {
            return job_result::report_exec(vm::exec(&instance, &argv, Some(timeout))?);
        }
        Command::Stop { timeout, force } => vm::stop(&instance, timeout, force)?,
        Command::Supervise => vm::supervise(&instance).context("VM supervisor")?,
        Command::Run { .. } | Command::RunOwner { .. } | Command::RunWorker { .. } => {
            unreachable!()
        }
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

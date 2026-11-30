mod base;
mod instance;
mod protocol;
mod vm;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Install and manage an unattended Windows VM on KVM")]
struct Cli {
    /// Private directory for this VM's disk, firmware and TPM state.
    #[arg(long, global = true, env = "WINVM_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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
}

fn duration(value: &str) -> std::result::Result<Duration, String> {
    let duration = humantime::parse_duration(value).map_err(|error| error.to_string())?;
    if duration.is_zero() || duration > Duration::from_secs(86_400) {
        return Err("expected a duration between 1 ns and 24 h".into());
    }
    Ok(duration)
}

fn run() -> Result<i32> {
    let cli = Cli::parse();
    let (profile, profile_bytes) = instance::Profile::load()?;
    let dir = match (&cli.command, cli.state_dir) {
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
    match cli.command {
        Command::Up {
            base_cache,
            iso,
            password_file,
            wait,
            timeout,
        } => vm::up(
            &instance,
            base_cache.as_deref(),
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
        Command::Exec { timeout, argv } => return vm::exec(&instance, &argv, timeout),
        Command::Stop { timeout, force } => vm::stop(&instance, timeout, force)?,
        Command::Supervise => vm::supervise(&instance).context("VM supervisor")?,
    }
    Ok(0)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(code) => std::process::ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("winvm: {error:#}");
            std::process::ExitCode::from(125)
        }
    }
}

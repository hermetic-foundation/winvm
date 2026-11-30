use std::io::{self, Write};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

use crate::protocol::GuestTermination;
use crate::vm::Execution;

const TRUNCATED: &str = "the guest agent truncated command output";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Success,
    TestFailure,
    Timeout,
    HostError,
    Cancelled,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobReport {
    schema_version: u32,
    outcome: Outcome,
    exit_code: Option<u32>,
    exception_code: Option<u32>,
    error: Option<String>,
    stdout_base64: Option<String>,
    stderr_base64: Option<String>,
    output_truncated: bool,
    #[serde(skip)]
    cancellation_signal: Option<u8>,
}

impl JobReport {
    fn new(outcome: Outcome, error: Option<String>) -> Self {
        Self {
            schema_version: 1,
            outcome,
            exit_code: None,
            exception_code: None,
            error,
            stdout_base64: None,
            stderr_base64: None,
            output_truncated: false,
            cancellation_signal: None,
        }
    }

    pub fn host_error(error: anyhow::Error) -> Self {
        Self::new(Outcome::HostError, Some(format!("{error:#}")))
    }

    pub fn fail_cleanup(&mut self, error: anyhow::Error) {
        self.outcome = Outcome::HostError;
        self.append_error(error);
    }

    fn append_error(&mut self, error: anyhow::Error) {
        let message = format!("{error:#}");
        match &mut self.error {
            Some(previous) => {
                previous.push('\n');
                previous.push_str(&message);
            }
            None => self.error = Some(message),
        }
    }

    pub fn timeout() -> Self {
        Self::new(Outcome::Timeout, Some("job deadline exceeded".into()))
    }

    pub fn cancelled(signal: u8) -> Self {
        Self {
            cancellation_signal: Some(signal),
            ..Self::new(Outcome::Cancelled, None)
        }
    }

    pub fn from_execution(execution: Result<Execution>) -> Self {
        let Execution {
            output,
            artifact_errors,
        } = match execution {
            Ok(execution) => execution,
            Err(error) => return Self::host_error(error),
        };
        let (outcome, error) = if output.truncated {
            (Outcome::HostError, Some(TRUNCATED.into()))
        } else {
            match output.termination {
                GuestTermination::Exited(0) => (Outcome::Success, None),
                GuestTermination::Exited(_) => (Outcome::TestFailure, None),
                GuestTermination::Exception(code) => (
                    Outcome::TestFailure,
                    Some(format!(
                        "guest command ended with Windows exception {code:#010x}"
                    )),
                ),
            }
        };
        let mut report = Self {
            exit_code: output.exit_code(),
            exception_code: match output.termination {
                GuestTermination::Exited(_) => None,
                GuestTermination::Exception(code) => Some(code),
            },
            stdout_base64: Some(STANDARD.encode(&output.stdout)),
            stderr_base64: Some(STANDARD.encode(&output.stderr)),
            output_truncated: output.truncated,
            ..Self::new(outcome, error)
        };
        if !artifact_errors.is_empty() && matches!(report.outcome, Outcome::Success) {
            report.outcome = Outcome::HostError;
        }
        for error in artifact_errors {
            report.append_error(error);
        }
        report
    }

    pub fn write_json(&self, mut writer: impl Write) -> Result<()> {
        serde_json::to_writer(&mut writer, self).context("write job result")?;
        writer.write_all(b"\n").context("write job result")?;
        writer.flush().context("write job result")
    }

    pub fn emit(&self, json: bool) -> Result<()> {
        if json {
            return self.write_json(io::stdout().lock());
        }
        let stdout = STANDARD.decode(self.stdout_base64.as_deref().unwrap_or(""))?;
        let stderr = STANDARD.decode(self.stderr_base64.as_deref().unwrap_or(""))?;
        write_logs(&stdout, &stderr)?;
        if let Some(error) = &self.error {
            writeln!(io::stderr(), "winvm: {error}")?;
        }
        Ok(())
    }

    pub fn status(&self) -> u8 {
        match self.outcome {
            Outcome::Success => 0,
            Outcome::TestFailure => 1,
            Outcome::Timeout => 124,
            Outcome::HostError => 125,
            Outcome::Cancelled => 128 + self.cancellation_signal.unwrap_or(libc::SIGTERM as u8),
        }
    }
}

pub fn report_exec(execution: Execution) -> Result<u8> {
    let Execution {
        output,
        artifact_errors,
    } = execution;
    write_logs(&output.stdout, &output.stderr)?;
    for error in &artifact_errors {
        writeln!(io::stderr(), "winvm: {error:#}")?;
    }
    ensure!(!output.truncated, "{TRUNCATED}");
    match output.termination {
        GuestTermination::Exited(0) if !artifact_errors.is_empty() => Ok(125),
        GuestTermination::Exited(code) => match u8::try_from(code) {
            Ok(status) => Ok(status),
            Err(_) => {
                let status = code.to_le_bytes()[0].max(1);
                writeln!(
                    io::stderr(),
                    "winvm: guest exit code {code} exceeds the Unix range. Returning {status}."
                )?;
                Ok(status)
            }
        },
        GuestTermination::Exception(code) => {
            bail!("guest command ended with Windows exception {code:#010x}")
        }
    }
}

fn write_logs(stdout: &[u8], stderr: &[u8]) -> Result<()> {
    let mut host_stdout = io::stdout().lock();
    host_stdout
        .write_all(stdout)
        .context("write guest stdout")?;
    host_stdout.flush().context("write guest stdout")?;
    io::stderr().write_all(stderr).context("write guest stderr")
}

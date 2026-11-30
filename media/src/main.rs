mod answer;
mod listing;

use std::env;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("prepare-media: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, path] if command == "media-paths" => {
            listing::write_paths(Path::new(path), io::stdout().lock())
        }
        [command, template, account, password, image] if command == "render-answer" => {
            answer::render(
                Path::new(template),
                utf8(account)?,
                Path::new(password),
                utf8(image)?,
                io::stdout().lock(),
            )
        }
        _ => bail!("invalid media helper arguments"),
    }
}

fn utf8(argument: &OsStr) -> Result<&str> {
    argument
        .to_str()
        .context("account and image names must be valid UTF-8")
}

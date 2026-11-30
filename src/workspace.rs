use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use serde_json::json;

use crate::instance::open_private_directory;
use crate::protocol::{Connection, GuestOutput};

#[derive(Args)]
pub struct WorkspaceArgs {
    /// Copy this host directory into the guest and run the command there.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Copy this workspace-relative file back, even when the command fails. Repeat to select more files.
    #[arg(long = "artifact", value_name = "PATH", requires = "workspace")]
    artifacts: Vec<String>,
}

impl WorkspaceArgs {
    pub fn open(&self, state: &Path, base_cache: Option<&Path>) -> Result<Option<Workspace>> {
        self.workspace
            .as_deref()
            .map(|root| Workspace::open(root, &self.artifacts, state, base_cache))
            .transpose()
    }

    pub fn append_args(&self, command: &mut Command) {
        if let Some(root) = &self.workspace {
            let mut argument = OsString::from("--workspace=");
            argument.push(root);
            command.arg(argument);
        }
        for artifact in &self.artifacts {
            command.arg(format!("--artifact={artifact}"));
        }
    }
}

pub struct Workspace {
    root: File,
    artifacts: Vec<RelativePath>,
}

impl Workspace {
    fn open(
        root: &Path,
        artifacts: &[String],
        state: &Path,
        base_cache: Option<&Path>,
    ) -> Result<Self> {
        let artifacts = artifacts
            .iter()
            .map(|path| RelativePath::parse(Path::new(path)))
            .collect::<Result<_>>()?;
        let root = root
            .canonicalize()
            .with_context(|| format!("resolve workspace {}", root.display()))?;
        ensure!(
            !paths_overlap(&root, state),
            "workspace and VM state directories must not overlap"
        );
        let directory =
            open_directory(&root).with_context(|| format!("open workspace {}", root.display()))?;
        if let Some(cache) = base_cache {
            let cache = open_private_directory(cache).context("open the Windows base cache")?;
            let cache =
                fs::canonicalize(fd_path(&cache)).context("resolve the Windows base cache")?;
            ensure!(
                !paths_overlap(&root, &cache),
                "workspace and Windows base cache directories must not overlap"
            );
        }
        Ok(Self {
            root: directory,
            artifacts,
        })
    }

    pub fn exec(
        &self,
        agent: &mut Connection,
        argv: &[String],
        deadline: Option<Instant>,
    ) -> Result<(GuestOutput, Vec<anyhow::Error>)> {
        let mut tree = WorkspaceTree::default();
        tree.scan(&self.root, Path::new(""), deadline)?;

        let encoded = run_helper(agent, "init", "", "", deadline)?;
        let root = String::from_utf8(STANDARD.decode(encoded)?)?;
        ensure!(
            !root.is_empty(),
            "guest did not provide a workspace directory"
        );
        if let Err(error) = self.upload(agent, &root, &tree, argv, deadline) {
            cleanup(agent, &root);
            return Err(error);
        }

        let output = agent
            .guest_exec(&helper("run", &root, ""), deadline)
            .with_context(|| format!("run command in guest workspace {root}\\workspace"))?;
        let errors = self
            .artifacts
            .iter()
            .filter_map(|artifact| {
                self.download(agent, &root, artifact, deadline)
                    .with_context(|| format!("copy artifact {}", artifact.0))
                    .err()
            })
            .collect();
        cleanup(agent, &root);
        Ok((output, errors))
    }

    fn upload(
        &self,
        agent: &mut Connection,
        root: &str,
        tree: &WorkspaceTree,
        argv: &[String],
        deadline: Option<Instant>,
    ) -> Result<()> {
        let (program, args) = argv.split_first().context("provide a guest executable")?;
        ensure!(
            argv.iter().all(|arg| !arg.contains('\0')),
            "guest command arguments must not contain NUL"
        );
        let request = serde_json::to_vec(&json!({
            "directories": tree.directories.iter().map(RelativePath::windows).collect::<Vec<_>>(),
            "files": tree.files.iter().map(RelativePath::windows).collect::<Vec<_>>(),
            "program": program,
            "arguments": args.iter().map(|arg| quote_windows_arg(arg)).collect::<Vec<_>>().join(" "),
        }))?;
        agent
            .upload(&format!(r"{root}\request.json"), &request[..], deadline)
            .context("send guest workspace manifest")?;
        run_helper(agent, "prepare", root, "", deadline)?;
        for path in &tree.files {
            self.upload_file(agent, root, path, deadline)
                .with_context(|| format!("upload workspace file {}", path.0))?;
        }
        Ok(())
    }

    fn upload_file(
        &self,
        agent: &mut Connection,
        root: &str,
        path: &RelativePath,
        deadline: Option<Instant>,
    ) -> Result<()> {
        let (parent, name) = path.open_parent(&self.root, false)?;
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(fd_path(&parent).join(name))?;
        ensure!(source.metadata()?.is_file(), "expected a regular file");
        agent.upload(&path.in_guest(root), source, deadline)
    }

    fn download(
        &self,
        agent: &mut Connection,
        root: &str,
        path: &RelativePath,
        deadline: Option<Instant>,
    ) -> Result<()> {
        run_helper(agent, "check", root, &path.windows(), deadline)?;
        let (directory, name) = path.open_parent(&self.root, true)?;
        let parent = fd_path(&directory);
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let stage = parent.join(format!(".winvm-{:032x}.part", u128::from_ne_bytes(random)));
        let mut file = OpenOptions::new()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&stage)?;
        let result = agent
            .download(&path.in_guest(root), &mut file, deadline)
            .and_then(|()| fs::rename(&stage, parent.join(name)).context("replace host artifact"));
        if result.is_err() {
            let _ = fs::remove_file(stage);
        }
        result
    }
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

#[derive(Default)]
struct WorkspaceTree {
    directories: Vec<RelativePath>,
    files: Vec<RelativePath>,
}

impl WorkspaceTree {
    fn scan(&mut self, directory: &File, relative: &Path, deadline: Option<Instant>) -> Result<()> {
        let root = fd_path(directory);
        for entry in fs::read_dir(&root)? {
            ensure!(
                deadline.is_none_or(|deadline| Instant::now() < deadline),
                "timed out reading workspace"
            );
            let entry = entry?;
            let relative = relative.join(entry.file_name());
            let path = RelativePath::parse(&relative)?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.directories.push(path);
                let child = open_directory(&entry.path())
                    .with_context(|| format!("open workspace directory {}", relative.display()))?;
                self.scan(&child, &relative, deadline)?;
            } else if kind.is_file() {
                self.files.push(path);
            } else {
                bail!(
                    "workspace entry {} is not a regular file or directory",
                    relative.display()
                );
            }
        }
        Ok(())
    }
}

struct RelativePath(String);

impl RelativePath {
    fn parse(path: &Path) -> Result<Self> {
        let mut parts = Vec::new();
        for component in path.components() {
            let part = match component {
                Component::Normal(part) => {
                    part.to_str().context("workspace paths must be UTF-8")?
                }
                Component::CurDir => continue,
                _ => bail!("expected a path within the workspace: {}", path.display()),
            };
            ensure!(
                valid_windows_name(part),
                "invalid Windows path: {}",
                path.display()
            );
            parts.push(part);
        }
        ensure!(!parts.is_empty(), "expected a workspace-relative path");
        Ok(Self(parts.join("/")))
    }

    fn windows(&self) -> String {
        self.0.replace('/', "\\")
    }

    fn in_guest(&self, root: &str) -> String {
        format!(r"{root}\workspace\{}", self.windows())
    }

    fn open_parent<'a>(&'a self, root: &File, create: bool) -> Result<(File, &'a str)> {
        let mut parts = self.0.split('/');
        let name = parts.next_back().expect("validated nonempty relative path");
        let mut directory = root.try_clone()?;
        for part in parts {
            let path = fd_path(&directory).join(part);
            if create {
                match DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error).context("create host artifact directory"),
                }
            }
            directory = open_directory(&path).with_context(|| format!("open directory {part}"))?;
        }
        Ok((directory, name))
    }
}

fn valid_windows_name(name: &str) -> bool {
    if name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|c| c <= '\u{1f}' || r#"<>:"/\|?*"#.contains(c))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].into_iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn helper(operation: &str, root: &str, path: &str) -> Vec<String> {
    let literal = |value: &str| {
        format!(
            "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))",
            STANDARD.encode(value)
        )
    };
    let script = format!(
        "$operation = {}\n$root = {}\n$artifact = {}\n{}",
        literal(operation),
        literal(root),
        literal(path),
        include_str!("workspace.ps1")
    );
    let utf16: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-EncodedCommand".into(),
        STANDARD.encode(utf16),
    ]
}

fn run_helper(
    agent: &mut Connection,
    operation: &str,
    root: &str,
    path: &str,
    deadline: Option<Instant>,
) -> Result<Vec<u8>> {
    let output = agent.guest_exec(&helper(operation, root, path), deadline)?;
    ensure!(
        output.exit_code() == Some(0) && !output.truncated,
        "guest workspace {operation} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn cleanup(agent: &mut Connection, root: &str) {
    if let Err(error) = run_helper(
        agent,
        "remove",
        root,
        "",
        Some(Instant::now() + Duration::from_secs(5)),
    ) {
        eprintln!("winvm: remove guest workspace {root}: {error:#}");
    }
}

fn quote_windows_arg(arg: &str) -> String {
    let wrap = arg.is_empty() || arg.contains([' ', '\t']);
    let mut quoted = String::new();
    if wrap {
        quoted.push('"');
    }
    let mut backslashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        let escapes = if ch == '"' {
            2 * backslashes + 1
        } else {
            backslashes
        };
        quoted.extend(std::iter::repeat_n('\\', escapes));
        quoted.push(ch);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n(
        '\\',
        if wrap { 2 * backslashes } else { backslashes },
    ));
    if wrap {
        quoted.push('"');
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_paths_stay_relative_on_both_systems() {
        for path in [
            "",
            ".",
            "/report.xml",
            "../report.xml",
            "reports/../report.xml",
            r"C:\report.xml",
            r"\report.xml",
            "report.xml:stream",
            "logs/NUL.txt",
            "logs/COM².log",
            "logs./report.xml",
        ] {
            assert!(RelativePath::parse(Path::new(path)).is_err(), "{path:?}");
        }
        let path = RelativePath::parse(Path::new("./reports/test run [1].trx")).unwrap();
        assert_eq!(path.0, "reports/test run [1].trx");
        assert_eq!(path.windows(), r"reports\test run [1].trx");
    }
}

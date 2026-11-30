use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, ensure};

use crate::instance::{
    InstallDigests, InstallMedia, InstallPassword, Instance, Staging, digest, installer, lockfile,
    open_private_directory, sha256_file,
};
use crate::vm;

const DISK: &str = "windows.qcow2";
const COPY_FILES: [&str; 3] = ["OVMF_VARS.fd", "uuid", "profile.json"];

pub fn prepare_job(
    job: &Instance,
    cache: &Path,
    iso: Option<&Path>,
    password: Option<InstallPassword<'_>>,
    deadline: Option<Instant>,
) -> Result<()> {
    let root = open_private_directory(cache).context("open the Windows base cache")?;
    let media = job.install_media(iso)?;
    let iso_digest = media.sha256()?;
    if let Some(expected) = &job.profile.iso_sha256 {
        ensure!(
            iso_digest.eq_ignore_ascii_case(expected),
            "Windows ISO SHA-256 does not match the flake profile"
        );
    }
    let provision_digest = job
        .profile
        .provision
        .as_deref()
        .map(sha256_file)
        .transpose()
        .context("hash the provisioning script")?;
    let hash = cache_key(job, &media, &iso_digest, provision_digest.as_deref())?;
    let entry_path = cache.canonicalize()?.join(hash);
    let entry_dir = open_private_directory(&entry_path)?;
    let base = PreparedBase(entry_path.join("base"));
    {
        let lock = lockfile(&entry_path.join("build.lock"))?;
        match deadline {
            Some(deadline) => vm::lock_until(&lock, deadline),
            None => lock.lock().map_err(Into::into),
        }
        .context("wait for the Windows base cache")?;
        remove_abandoned_builds(&entry_path)?;
        match fs::symlink_metadata(&base.0) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
                "Windows cache base must be a private directory"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let password = password.context(
                    "provide --password-file or WINVM_PASSWORD_FILE to build this Windows base",
                )?;
                let staging = Staging::for_base(&entry_path)?;
                let builder = job.open_related(&staging.path)?;
                eprintln!("winvm: installing the Windows base");
                let build: Result<()> = (|| {
                    builder.prepare_install(
                        &media,
                        password,
                        InstallDigests {
                            iso: Some(&iso_digest),
                            provision: provision_digest.as_deref(),
                        },
                    )?;
                    vm::install_base(&builder, deadline)?;
                    base.publish(&builder.path("machine"))
                })();
                if let Err(error) = build {
                    let log = entry_path.join("last-build.log");
                    if fs::rename(builder.path("vm.log"), &log).is_ok() {
                        return Err(error)
                            .context(format!("build the Windows base; see {}", log.display()));
                    }
                    return Err(error).context("build the Windows base");
                }
            }
            Err(error) => return Err(error).context("inspect the Windows base cache"),
        }
        entry_dir.sync_all()?;
        root.sync_all()?;
    }
    eprintln!("winvm: creating a job overlay from {}", base.0.display());
    base.clone_into(job)
}

fn remove_abandoned_builds(entry: &Path) -> Result<()> {
    for build in fs::read_dir(entry)? {
        let build = build?;
        let name = build.file_name();
        if name.as_encoded_bytes().starts_with(b"build-") && build.file_type()?.is_dir() {
            fs::remove_dir_all(build.path()).context("remove an abandoned Windows base build")?;
        }
    }
    Ok(())
}

fn cache_key(
    job: &Instance,
    media: &InstallMedia<'_>,
    iso_digest: &str,
    provision_digest: Option<&str>,
) -> Result<String> {
    let installer = installer()?;
    let key = serde_json::to_vec(&(
        "winvm-base-v1",
        iso_digest,
        media.image_name,
        media.alternate_image,
        job.profile_bytes(),
        provision_digest,
        installer.as_encoded_bytes(),
    ))?;
    let mut hash = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("hash the Windows base cache key")?;
    hash.stdin
        .take()
        .context("open SHA-256 input")?
        .write_all(&key)?;
    digest(hash.wait_with_output()?)
}

struct PreparedBase(PathBuf);

impl PreparedBase {
    fn publish(&self, machine: &Path) -> Result<()> {
        for name in [DISK].into_iter().chain(COPY_FILES) {
            seal_file(&machine.join(name))?;
        }
        let tpm = machine.join("tpm");
        match fs::remove_file(tpm.join(".lock")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("remove the base swtpm lock file"),
        }
        for state in tpm_files(&tpm)? {
            seal_file(&state)?;
        }
        File::open(&tpm)?.sync_all()?;
        File::open(machine)?.sync_all()?;
        fs::rename(machine, &self.0).context("publish the shut-down Windows base")
    }

    fn clone_into(&self, job: &Instance) -> Result<()> {
        ensure!(
            fs::read(self.0.join("profile.json")).context("read the cached VM profile")?
                == job.profile_bytes(),
            "cached Windows base belongs to a different VM profile"
        );
        let staging = job.stage_machine()?;
        for name in COPY_FILES {
            copy_state_file(&self.0.join(name), &staging.path.join(name))?;
        }
        let tpm = staging.path.join("tpm");
        fs::DirBuilder::new().mode(0o700).create(&tpm)?;
        for state in tpm_files(&self.0.join("tpm"))? {
            let name = state.file_name().context("TPM state has no file name")?;
            copy_state_file(&state, &tpm.join(name))?;
        }
        File::open(&tpm)?.sync_all()?;
        let overlay = staging.path.join(DISK);
        let status = Command::new(&job.profile.qemu_img)
            .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(self.0.join(DISK))
            .arg(&overlay)
            .status()
            .context("create the Windows job overlay")?;
        ensure!(status.success(), "qemu-img failed ({status})");
        fs::set_permissions(&overlay, Permissions::from_mode(0o600))?;
        File::open(&overlay)?.sync_all()?;
        File::create(staging.path.join("installed"))?.sync_all()?;
        File::open(&staging.path)?.sync_all()?;
        job.publish_machine(staging)
    }
}

fn tpm_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let files = fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            ensure!(entry.file_type()?.is_file(), "invalid TPM state file");
            Ok(entry.path())
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        !files.is_empty(),
        "the Windows base has no persistent TPM state"
    );
    Ok(files)
}

fn seal_file(path: &Path) -> Result<()> {
    fs::set_permissions(path, Permissions::from_mode(0o400))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn copy_state_file(source: &Path, destination: &Path) -> Result<()> {
    fs::copy(source, destination)
        .with_context(|| format!("copy Windows base state {}", source.display()))?;
    fs::set_permissions(destination, Permissions::from_mode(0o600))?;
    File::open(destination)?.sync_all()?;
    Ok(())
}

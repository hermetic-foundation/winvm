use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::Deserialize;

const LTSC_IMAGE: &str = "Windows 11 Enterprise LTSC";
const EVALUATION_IMAGE: &str = "Windows 11 Enterprise LTSC 2024 Evaluation";

struct InstallMedia<'a> {
    path: PathBuf,
    image_name: &'a str,
    alternate_image: Option<&'a str>,
}

pub enum InstallPassword<'a> {
    File(&'a Path),
    Generated,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub name: String,
    pub cpus: u32,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: u32,
    #[serde(rename = "diskGiB")]
    pub disk_gib: u32,
    pub iso_sha256: Option<String>,
    pub image_name: String,
    pub local_user: String,
    pub provision: Option<PathBuf>,
    pub qemu: PathBuf,
    pub qemu_img: PathBuf,
    pub swtpm: PathBuf,
    pub firmware: PathBuf,
    pub variables_ms: PathBuf,
    pub virtio_iso: PathBuf,
}

impl Profile {
    pub fn load() -> Result<(Self, Vec<u8>)> {
        let path = env::var_os("WINVM_PROFILE").context("launch the packaged winvm command")?;
        let bytes = fs::read(&path).with_context(|| format!("read profile {:?}", path))?;
        let profile: Self = serde_json::from_slice(&bytes).context("parse VM profile")?;
        ensure!(
            !profile.name.is_empty()
                && profile
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
            "invalid profile name"
        );
        Ok((profile, bytes))
    }
}

pub fn default_directory(name: &str) -> Result<PathBuf> {
    let root = env::var_os("XDG_STATE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("set WINVM_STATE_DIR when HOME is unavailable")?;
    Ok(root.join("winvm").join(name))
}

pub struct Instance {
    pub dir: PathBuf,
    pub profile: Profile,
    directory: File,
    profile_bytes: Vec<u8>,
}

impl Instance {
    pub fn open(dir: &Path, profile: Profile, profile_bytes: Vec<u8>) -> Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create state directory {}", dir.display()))?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .with_context(|| format!("open state directory {}", dir.display()))?;
        let metadata = directory.metadata()?;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "state directory {} must be owned by the current user and private (chmod 700)",
            dir.display()
        );
        let dir = dir.canonicalize()?;
        let instance = Self {
            dir,
            profile,
            directory,
            profile_bytes,
        };
        instance.check_profile()?;
        Ok(instance)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn machine_path(&self, name: &str) -> PathBuf {
        self.dir.join("machine").join(name)
    }

    pub fn connect(&self, name: &str) -> std::io::Result<UnixStream> {
        // QEMU binds relative to its cwd. Keep the client socket name below Linux's limit too.
        UnixStream::connect(format!(
            "/proc/self/fd/{}/{name}",
            self.directory.as_raw_fd()
        ))
    }

    pub fn lockfile(&self, name: &str) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .truncate(false)
            .open(self.path(name))
            .with_context(|| format!("open {name} in {}", self.dir.display()))
    }

    pub fn check_profile(&self) -> Result<()> {
        match fs::read(self.machine_path("profile.json")) {
            Ok(previous) => ensure!(
                previous == self.profile_bytes,
                "{} belongs to a different VM profile. Use the original package or another state directory",
                self.dir.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("read the saved VM profile"),
        }
        Ok(())
    }

    pub fn prepared(&self) -> Result<bool> {
        Ok(self.machine_path("profile.json").try_exists()?)
    }

    pub fn installed(&self) -> Result<bool> {
        Ok(self.path("installed").try_exists()?)
    }

    pub fn mark_installed(&self) -> Result<()> {
        let mark = self.path("installed");
        File::create(mark)?.sync_all()?;
        self.directory.sync_all()?;
        Ok(())
    }

    fn install_media(&self, iso: Option<&Path>) -> Result<InstallMedia<'_>> {
        let Some(iso) = iso else {
            ensure!(
                self.profile.iso_sha256.is_none()
                    && matches!(
                        self.profile.image_name.as_str(),
                        LTSC_IMAGE | EVALUATION_IMAGE
                    ),
                "provide --iso for this flake profile's installation media"
            );
            return Ok(InstallMedia {
                path: evaluation_iso()?,
                image_name: EVALUATION_IMAGE,
                alternate_image: None,
            });
        };
        let iso = iso.canonicalize().context("resolve the Windows ISO")?;
        ensure!(iso.is_file(), "Windows ISO must be a regular file");
        if let Some(expected) = &self.profile.iso_sha256 {
            let output = Command::new("sha256sum")
                .args(["--zero", "--"])
                .arg(&iso)
                .output()
                .context("hash the Windows ISO")?;
            ensure!(output.status.success(), "could not hash the Windows ISO");
            let digest = output.stdout.get(..64).context("incomplete ISO hash")?;
            ensure!(
                digest.eq_ignore_ascii_case(expected.as_bytes()),
                "Windows ISO SHA-256 does not match the flake profile"
            );
        }
        Ok(InstallMedia {
            path: iso,
            image_name: &self.profile.image_name,
            alternate_image: (self.profile.image_name == LTSC_IMAGE
                && self.profile.iso_sha256.is_none())
            .then_some(EVALUATION_IMAGE),
        })
    }

    pub fn prepare(&self, iso: Option<&Path>, password: InstallPassword<'_>) -> Result<()> {
        ensure!(!self.prepared()?, "instance was already prepared");
        let password = match password {
            InstallPassword::File(path) => read_password(path)?,
            InstallPassword::Generated => generate_password()?,
        };
        let media = self.install_media(iso)?;

        let staging = self.path("preparing");
        remove_if_present(&staging)?;
        let staging = Staging::new(staging)?;
        let secret = staging.path.join("password");
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&secret)?
            .write_all(&password)?;
        let media_builder = env::var_os("WINVM_PREPARE_MEDIA").context("missing installer tool")?;
        let status = Command::new(media_builder)
            .arg(media.path)
            .arg(&staging.path)
            .arg(&self.profile.local_user)
            .arg(&secret)
            .arg(media.image_name)
            .arg(self.profile.provision.as_deref().unwrap_or(Path::new("")))
            .arg(media.alternate_image.unwrap_or_default())
            .status()
            .context("prepare Windows installation media")?;
        fs::remove_file(secret)?;
        ensure!(
            status.success(),
            "Windows media preparation failed ({status})"
        );
        for name in ["setup.iso", "answer.iso"] {
            ensure!(
                staging.path.join(name).is_file(),
                "installer did not produce {name}"
            );
        }

        let status = Command::new(&self.profile.qemu_img)
            .args(["create", "-q", "-f", "qcow2"])
            .arg(staging.path.join("windows.qcow2"))
            .arg(format!("{}G", self.profile.disk_gib))
            .status()
            .context("create the virtual disk")?;
        ensure!(status.success(), "qemu-img failed ({status})");
        let vars = staging.path.join("OVMF_VARS.fd");
        fs::copy(&self.profile.variables_ms, &vars).context("copy UEFI variables template")?;
        fs::set_permissions(&vars, fs::Permissions::from_mode(0o600))?;
        fs::create_dir(staging.path.join("tpm"))?;
        fs::write(
            staging.path.join("uuid"),
            fs::read("/proc/sys/kernel/random/uuid").context("generate the VM UUID")?,
        )?;
        fs::write(staging.path.join("profile.json"), &self.profile_bytes)?;
        fs::rename(&staging.path, self.path("machine")).context("publish the prepared VM state")?;
        self.directory.sync_all()?;
        Ok(())
    }
}

fn evaluation_iso() -> Result<PathBuf> {
    let cache = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .context("set XDG_CACHE_HOME to an absolute directory or pass --iso")?;
    let iso = cache
        .join("winvm/media")
        .join("Windows11EnterpriseLTSC2024-Eval-x64-en-us.iso");
    let fetcher = env::var_os("WINVM_FETCH_EVALUATION_ISO")
        .context("missing packaged evaluation ISO fetcher. Supply a local ISO with --iso")?;
    let status = Command::new(fetcher)
        .arg(&iso)
        .status()
        .context("fetch Microsoft evaluation ISO")?;
    ensure!(
        status.success(),
        "evaluation ISO fetch failed. Supply a local ISO with --iso"
    );
    Ok(iso)
}

fn generate_password() -> Result<Vec<u8>> {
    let mut random = [0_u8; 24];
    File::open("/dev/urandom")?
        .read_exact(&mut random)
        .context("generate the temporary Windows password")?;
    Ok(format!("Aa1!{}", STANDARD_NO_PAD.encode(random)).into_bytes())
}

fn read_password(path: &Path) -> Result<Vec<u8>> {
    let target = path.canonicalize().context("resolve the password file")?;
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(target)
        .context("open the password file")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.mode() & 0o077 == 0,
        "the password file must be a regular file with no group or other access (chmod 600)"
    );
    let mut bytes = Vec::new();
    file.take(1025).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1024, "password file exceeds 1024 bytes");
    let password = std::str::from_utf8(&bytes).context("password file must be UTF-8")?;
    let password = password.strip_suffix('\n').unwrap_or(password);
    let password = password.strip_suffix('\r').unwrap_or(password);
    ensure!(
        !password.is_empty() && !password.chars().any(char::is_control),
        "password file must contain a single non-empty line without control characters"
    );
    Ok(bytes)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => bail!(
            "remove previous staging directory {}: {error}",
            path.display()
        ),
    }
}

struct Staging {
    path: PathBuf,
}

impl Staging {
    fn new(path: PathBuf) -> Result<Self> {
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

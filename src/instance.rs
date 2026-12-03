use std::env;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Read, StdinLock, Write};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::Deserialize;

const LTSC_IMAGE: &str = "Windows 11 Enterprise LTSC";
const EVALUATION_IMAGE: &str = "Windows 11 Enterprise LTSC 2024 Evaluation";
const PASSWORD_FILE_LIMIT: usize = 1024;
static PASSWORD_TERMINAL: AtomicPtr<libc::termios> = AtomicPtr::new(ptr::null_mut());

pub struct InstallMedia<'a> {
    local_iso: Option<PathBuf>,
    pub image_name: &'a str,
    pub alternate_image: Option<&'a str>,
}

impl InstallMedia<'_> {
    pub fn sha256(&self) -> Result<String> {
        match &self.local_iso {
            Some(path) => sha256_file(path).context("hash the Windows ISO"),
            None => digest(
                Command::new(evaluation_fetcher()?)
                    .arg("--print-sha256")
                    .output()
                    .context("read the pinned evaluation ISO SHA-256")?,
            ),
        }
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let output = Command::new("sha256sum")
        .args(["--zero", "--"])
        .arg(path)
        .output()
        .with_context(|| format!("run sha256sum for {}", path.display()))?;
    digest(output)
}

pub struct InstallDigests<'a> {
    pub iso: Option<&'a str>,
    pub provision: Option<&'a str>,
}

pub fn digest(output: Output) -> Result<String> {
    ensure!(
        output.status.success(),
        "SHA-256 command failed ({})",
        output.status
    );
    let hash = output.stdout.get(..64).context("incomplete SHA-256")?;
    ensure!(hash.iter().all(u8::is_ascii_hexdigit), "invalid SHA-256");
    Ok(std::str::from_utf8(hash)?.to_ascii_lowercase())
}

pub enum InstallPassword<'a> {
    File(&'a Path),
    Generated,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub name: String,
    pub cpus: u32,
    #[serde(rename = "memoryMiB")]
    pub memory_mib: u32,
    #[serde(rename = "diskGiB")]
    pub disk_gib: u32,
    #[serde(default)]
    pub offline: bool,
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
        let directory = open_private_directory(dir)?;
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

    pub fn open_related(&self, dir: &Path) -> Result<Self> {
        Self::open(dir, self.profile.clone(), self.profile_bytes.clone())
    }

    pub fn profile_bytes(&self) -> &[u8] {
        &self.profile_bytes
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
        lockfile(&self.path(name))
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
        Ok(self.path("installed").try_exists()? || self.machine_path("installed").try_exists()?)
    }

    pub fn mark_installed(&self) -> Result<()> {
        let mark = self.path("installed");
        File::create(mark)?.sync_all()?;
        self.directory.sync_all()?;
        Ok(())
    }

    pub fn install_media(&self, iso: Option<&Path>) -> Result<InstallMedia<'_>> {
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
                local_iso: None,
                image_name: EVALUATION_IMAGE,
                alternate_image: None,
            });
        };
        let iso = iso.canonicalize().context("resolve the Windows ISO")?;
        ensure!(iso.is_file(), "Windows ISO must be a regular file");
        Ok(InstallMedia {
            local_iso: Some(iso),
            image_name: &self.profile.image_name,
            alternate_image: (self.profile.image_name == LTSC_IMAGE
                && self.profile.iso_sha256.is_none())
            .then_some(EVALUATION_IMAGE),
        })
    }

    pub fn prepare(&self, iso: Option<&Path>, password: InstallPassword<'_>) -> Result<()> {
        let media = self.install_media(iso)?;
        self.prepare_install(
            &media,
            password,
            InstallDigests {
                iso: self.profile.iso_sha256.as_deref(),
                provision: None,
            },
        )
    }

    pub fn prepare_install(
        &self,
        media: &InstallMedia<'_>,
        password: InstallPassword<'_>,
        digests: InstallDigests<'_>,
    ) -> Result<()> {
        ensure!(!self.prepared()?, "instance was already prepared");
        let password = match password {
            InstallPassword::File(path) => read_password(path)?,
            InstallPassword::Generated => generate_password()?,
        };
        let iso = match &media.local_iso {
            Some(path) => path.clone(),
            None => evaluation_iso()?,
        };

        let staging = self.stage_machine()?;
        let secret = staging.path.join("password");
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&secret)?
            .write_all(&password)?;
        let mut command = Command::new(installer()?);
        for (name, digest) in [
            ("WINVM_EXPECTED_ISO_SHA256", digests.iso),
            ("WINVM_EXPECTED_PROVISION_SHA256", digests.provision),
        ] {
            if let Some(digest) = digest {
                command.env(name, digest);
            } else {
                command.env_remove(name);
            }
        }
        let status = command
            .arg(iso)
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
        fs::write(staging.path.join("uuid"), new_uuid()?)?;
        fs::write(staging.path.join("profile.json"), &self.profile_bytes)?;
        self.publish_machine(staging)
    }

    pub fn stage_machine(&self) -> Result<Staging> {
        let path = self.path("preparing");
        remove_if_present(&path)?;
        Staging::new(path)
    }

    pub fn publish_machine(&self, staging: Staging) -> Result<()> {
        fs::rename(&staging.path, self.path("machine")).context("publish the prepared VM state")?;
        self.directory.sync_all()?;
        Ok(())
    }
}

pub fn open_private_directory(dir: &Path) -> Result<File> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("create private directory {}", dir.display()))?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .with_context(|| format!("open private directory {}", dir.display()))?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
        "directory {} must be owned by the current user and private (chmod 700)",
        dir.display()
    );
    Ok(directory)
}

pub fn lockfile(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .truncate(false)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

pub fn installer() -> Result<OsString> {
    env::var_os("WINVM_PREPARE_MEDIA").context("missing installer tool")
}

fn evaluation_fetcher() -> Result<OsString> {
    env::var_os("WINVM_FETCH_EVALUATION_ISO")
        .context("missing packaged evaluation ISO fetcher. Supply a local ISO with --iso")
}

fn new_uuid() -> Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/uuid").context("generate the VM UUID")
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
    let status = Command::new(evaluation_fetcher()?)
        .arg(&iso)
        .status()
        .context("fetch Microsoft evaluation ISO")?;
    ensure!(
        status.success(),
        "evaluation ISO fetch failed. Supply a local ISO with --iso"
    );
    Ok(iso)
}

pub enum PasswordFileSource {
    Generated,
    Stdin,
}

pub fn create_password_file(path: &Path, source: PasswordFileSource) -> Result<()> {
    ensure!(path.file_name().is_some(), "supply a password file path");
    match fs::symlink_metadata(path) {
        Ok(_) => return reuse_password_file(path, source),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect password file destination"),
    }

    let password = match source {
        PasswordFileSource::Generated => generate_password()?,
        PasswordFileSource::Stdin => read_stdin_password()?,
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| format!("create password file directory {}", parent.display()))?;
    let staging = Staging::new(parent.join(format!(".winvm-password-{}", new_uuid()?.trim())))
        .context("create private password file staging directory")?;
    let staged_path = staging.path.join("password");
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged_path)
        .context("create temporary password file")?;
    file.write_all(&password).context("write password file")?;
    file.sync_all().context("sync password file")?;

    match fs::hard_link(staged_path, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => reuse_password_file(path, source),
        Err(error) => {
            Err(error).with_context(|| format!("create password file {}", path.display()))
        }
    }
}

fn reuse_password_file(path: &Path, source: PasswordFileSource) -> Result<()> {
    match source {
        PasswordFileSource::Generated => {
            read_password(path)
                .with_context(|| format!("reuse password file {}", path.display()))?;
            Ok(())
        }
        PasswordFileSource::Stdin => bail!("password file {} already exists", path.display()),
    }
}

fn read_stdin_password() -> Result<Vec<u8>> {
    let stdin = io::stdin().lock();
    if stdin.is_terminal() {
        return read_terminal_password(stdin);
    }
    read_password_bytes(stdin)
}

fn read_terminal_password(mut stdin: StdinLock<'_>) -> Result<Vec<u8>> {
    let mut settings = MaybeUninit::<libc::termios>::uninit();
    let fd = stdin.as_raw_fd();
    if unsafe { libc::tcgetattr(fd, settings.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("read terminal settings");
    }
    let original = unsafe { settings.assume_init() };
    let mut hidden = original;
    hidden.c_lflag = (hidden.c_lflag | libc::ICANON) & !(libc::ECHO | libc::ECHONL | libc::ISIG);
    let interrupt = original.c_cc[libc::VINTR];
    // End the read on the interrupt key so winvm can restore echo before exiting.
    hidden.c_cc[libc::VEOL] = interrupt;
    handle_terminal_signals()?;
    // The handler reads this stack value only while this single-threaded command owns the terminal.
    PASSWORD_TERMINAL.store(ptr::from_ref(&original).cast_mut(), Ordering::SeqCst);
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &hidden) } != 0 {
        PASSWORD_TERMINAL.store(ptr::null_mut(), Ordering::SeqCst);
        return Err(io::Error::last_os_error()).context("disable terminal echo");
    }

    let mut bytes = [0_u8; PASSWORD_FILE_LIMIT + 1];
    let mut stderr = io::stderr().lock();
    let read = stderr
        .write_all(b"Windows password: ")
        .and_then(|()| stderr.flush())
        .and_then(|()| stdin.read(&mut bytes));
    let restored = unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &original) };
    PASSWORD_TERMINAL.store(ptr::null_mut(), Ordering::SeqCst);
    if restored != 0 {
        return Err(io::Error::last_os_error()).context("restore terminal settings");
    }
    writeln!(stderr)?;
    let bytes = &bytes[..read.context("read Windows password from the terminal")?];
    ensure!(bytes.last() != Some(&interrupt), "password entry cancelled");
    read_password_bytes(bytes)
}

fn handle_terminal_signals() -> Result<()> {
    let handler = restore_terminal_on_signal as *const () as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        if unsafe { libc::signal(signal, handler) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error()).context("handle terminal interruption");
        }
    }
    Ok(())
}

extern "C" fn restore_terminal_on_signal(signal: libc::c_int) {
    let original = PASSWORD_TERMINAL.load(Ordering::SeqCst);
    unsafe {
        if !original.is_null() {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, original);
        }
        libc::_exit(128 + signal);
    }
}

fn generate_password() -> Result<Vec<u8>> {
    let mut random = [0_u8; 24];
    File::open("/dev/urandom")?
        .read_exact(&mut random)
        .context("generate the Windows password")?;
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
    read_password_bytes(file)
}

fn read_password_bytes(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((PASSWORD_FILE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= PASSWORD_FILE_LIMIT,
        "password file exceeds {PASSWORD_FILE_LIMIT} bytes"
    );
    let password = std::str::from_utf8(&bytes).context("password file must be UTF-8")?;
    let password = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .unwrap_or(password);
    ensure!(
        !password.is_empty() && !password.chars().any(char::is_control),
        "password file must contain a single non-empty line without control characters"
    );
    ensure!(
        !password.contains(['\u{fffe}', '\u{ffff}']),
        "password contains a character forbidden in the Windows setup XML"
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

pub struct Staging {
    pub path: PathBuf,
}

impl Staging {
    fn new(path: PathBuf) -> Result<Self> {
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    pub fn for_base(parent: &Path) -> Result<Self> {
        Self::new(parent.join(format!("build-{}", new_uuid()?.trim())))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

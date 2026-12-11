use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;

use crate::base;
use crate::instance::{InstallPassword, Instance};
use crate::protocol::{Connection, GuestOutput};
use crate::usb::{self, UsbDevice};
use crate::workspace::Workspace;

const RETRY: Duration = Duration::from_millis(250);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const BASE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(120);
const TPM_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const QMP: &str = "qmp.sock";
const AGENT: &str = "agent.sock";
const TPM: &str = "tpm.sock";
const CONSOLE: &str = "console.sock";

enum VmLifetime {
    Persistent,
    Job,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    schema_version: u32,
    pub state: &'static str,
    pub ready: bool,
    pub installed: bool,
    installation_media_attached: bool,
}

pub struct Execution {
    pub output: GuestOutput,
    pub artifact_errors: Vec<anyhow::Error>,
}

#[derive(Clone, Copy)]
pub struct BootOptions<'a> {
    pub base_cache: Option<&'a Path>,
    pub iso: Option<&'a Path>,
    pub usb: &'a [UsbDevice],
}

pub fn up(
    instance: &Instance,
    boot: BootOptions<'_>,
    password: Option<&Path>,
    gui: bool,
    wait: bool,
    timeout: Duration,
) -> Result<()> {
    let viewer = if gui {
        ensure!(
            std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty()),
            "--gui requires an X11 display. Run it from a graphical Linux session"
        );
        Some(std::env::var_os("WINVM_VNCVIEWER").context("launch the packaged winvm command")?)
    } else {
        None
    };
    let deadline = Instant::now() + timeout;
    {
        let commands = instance.lockfile("commands.lock")?;
        lock_until(&commands, deadline)?;
        instance.check_profile()?;
        if live(instance)? {
            ensure!(
                boot.usb.is_empty(),
                "USB passthrough requires a stopped VM. Run winvm stop, then retry"
            );
        } else {
            require_kvm()?;
            if !instance.prepared()? {
                if let Some(cache) = boot.base_cache {
                    base::prepare_job(
                        instance,
                        cache,
                        boot.iso,
                        password.map(InstallPassword::File),
                        Some(deadline),
                    )?;
                } else {
                    instance.prepare(
                        boot.iso,
                        InstallPassword::File(password.context(
                            "provide --password-file or WINVM_PASSWORD_FILE for the local account",
                        )?),
                    )?;
                }
            }
            start(instance, VmLifetime::Persistent, boot.usb)?;
        }
        if let Some(viewer) = viewer {
            open_console(instance, Command::new(viewer))?;
        }
    }
    if wait {
        wait_for_windows(instance, Some(Instant::now() + timeout))?;
    }
    Ok(())
}

fn open_console(instance: &Instance, mut viewer: Command) -> Result<()> {
    let mut monitor = qmp(instance).context("connect to QEMU for the Windows console")?;
    let servers = monitor.call("query-vnc-servers", json!({}))?;
    let server = servers
        .as_array()
        .context("invalid VNC server list from QEMU")?
        .first()
        .context("this VM started without console support. Run winvm stop, then winvm up --gui")?;
    if server["server"]
        .as_array()
        .context("invalid VNC address list from QEMU")?
        .is_empty()
    {
        monitor
            .call(
                "display-update",
                json!({"type": "vnc", "addresses": [{"type": "unix", "path": CONSOLE}]}),
            )
            .context("enable the Windows console")?;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(instance.path("viewer.log"))
        .context("open the console viewer log")?;
    viewer
        .current_dir(&instance.dir)
        .args(["-Shared", "-ReconnectOnError=0", "-AlertOnFatalError=0"])
        .arg(format!("./{CONSOLE}"))
        .env_remove("WINVM_PASSWORD_FILE")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    start_session(&mut viewer);
    let mut viewer = viewer
        .spawn()
        .context("launch the Windows console viewer")?;
    thread::spawn(move || {
        let _ = viewer.wait();
    });
    Ok(())
}

pub fn run_job(
    instance: &Instance,
    boot: BootOptions<'_>,
    argv: &[String],
    workspace: Option<&Workspace>,
) -> Result<Execution> {
    require_kvm()?;
    if let Some(cache) = boot.base_cache {
        base::prepare_job(
            instance,
            cache,
            boot.iso,
            Some(InstallPassword::Generated),
            None,
        )?;
    } else {
        instance.prepare(boot.iso, InstallPassword::Generated)?;
    }
    start(instance, VmLifetime::Job, boot.usb)?;
    wait_for_windows(instance, None)?;
    exec(instance, argv, workspace, None)
}

fn require_kvm() -> Result<()> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("open /dev/kvm for KVM acceleration")?;
    Ok(())
}

pub fn status(instance: &Instance) -> Result<Status> {
    let mut status = Status {
        schema_version: 1,
        state: "stopped",
        ready: false,
        installed: instance.installed()?,
        installation_media_attached: false,
    };
    if live(instance)? {
        status.state = "starting";
        if let Ok(mut monitor) = qmp(instance)
            && monitor.call("query-status", json!({}))?["running"] == true
        {
            status.state = "running";
            status.installation_media_attached = monitor
                .call("query-named-block-nodes", json!({}))?
                .as_array()
                .context("invalid block node list from QMP")?
                .iter()
                .any(|node| {
                    matches!(
                        node["node-name"].as_str(),
                        Some("setup-iso" | "answer-iso" | "virtio-iso")
                    )
                });
            status.ready = status.installed && agent_ping(instance).unwrap_or(false);
        }
    }
    Ok(status)
}

pub fn exec(
    instance: &Instance,
    argv: &[String],
    workspace: Option<&Workspace>,
    timeout: Option<Duration>,
) -> Result<Execution> {
    ensure!(
        instance.installed()?,
        "the guest has not finished installation. Run winvm up --wait"
    );
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let lock = instance.lockfile("agent.lock")?;
    let io_timeout = if let Some(deadline) = deadline {
        lock_until(&lock, deadline)?;
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .context("guest command deadline passed while waiting for the agent")?;
        IO_TIMEOUT.min(remaining)
    } else {
        lock.lock()?;
        IO_TIMEOUT
    };
    let mut connection =
        agent(instance, io_timeout).context("the Windows guest agent is unavailable")?;
    let active = instance.lockfile("agent-active.lock")?;
    active.lock()?;
    let (output, artifact_errors) = match workspace {
        Some(workspace) => workspace.exec(&mut connection, argv, deadline)?,
        None => (connection.guest_exec(argv, deadline)?, Vec::new()),
    };
    Ok(Execution {
        output,
        artifact_errors,
    })
}

pub fn stop(instance: &Instance, timeout: Duration, force: bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let commands = instance.lockfile("commands.lock")?;
    lock_until(&commands, deadline)?;
    let mut quit_monitor = None;
    if live(instance)? {
        let request = (|| -> Result<()> {
            let mut monitor = qmp(instance).context("connect to the running VM for shutdown")?;
            if force {
                monitor.qmp_quit()?;
                // QEMU can discard a queued quit if the monitor disconnects before exit.
                quit_monitor = Some(monitor);
            } else {
                monitor.call("system_powerdown", json!({}))?;
            }
            Ok(())
        })();
        if let Err(error) = request
            && live(instance)?
        {
            return Err(error);
        }
    }
    while live(instance)? {
        ensure!(
            Instant::now() < deadline,
            "Windows did not shut down before the timeout"
        );
        thread::sleep(RETRY);
    }
    drop(quit_monitor);
    Ok(())
}

fn supervisor_command(instance: &Instance) -> Result<Command> {
    let log = File::create(instance.path("vm.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--state-dir")
        .arg(&instance.dir)
        .arg("supervise")
        .env_remove("WINVM_PASSWORD_FILE")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    Ok(command)
}

fn start(instance: &Instance, lifetime: VmLifetime, usb: &[UsbDevice]) -> Result<()> {
    let mut command = supervisor_command(instance)?;
    usb::append_cli_args(&mut command, usb);
    match lifetime {
        VmLifetime::Persistent => {
            command.arg("--console");
            start_session(&mut command);
        }
        VmLifetime::Job => {
            command.stderr(Stdio::inherit());
            kill_on_parent_exit(&mut command);
        }
    }
    let mut child = command.spawn().context("launch VM supervisor")?;
    wait_for_start(instance, &mut child)
}

pub fn install_base(instance: &Instance, deadline: Option<Instant>) -> Result<()> {
    let mut child =
        spawn_owned(&mut supervisor_command(instance)?).context("launch base VM supervisor")?;
    wait_for_start(instance, &mut child.0)?;
    wait_for_windows(instance, deadline)?;

    let deadline = Instant::now() + BASE_SHUTDOWN_TIMEOUT;
    let mut monitor = qmp(instance).context("connect to the base VM monitor")?;
    let lock = instance.lockfile("agent.lock")?;
    lock_until(&lock, deadline)?;
    let mut guest = agent(instance, IO_TIMEOUT)?;
    guest.request_guest_shutdown()?;
    monitor.wait_for_guest_shutdown(deadline)?;
    let status =
        wait_for_exit(&mut child.0, deadline).context("wait for the base VM supervisor")?;
    ensure!(status.success(), "base VM supervisor exited ({status})");
    Ok(())
}

fn wait_for_start(instance: &Instance, child: &mut Child) -> Result<()> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(mut monitor) = qmp(instance)
            && monitor.call("query-status", json!({}))?["running"] == true
        {
            return Ok(());
        }
        if let Some(code) = child.try_wait()? {
            bail!(
                "VM startup failed ({code}); see {}",
                instance.path("vm.log").display()
            );
        }
        thread::sleep(RETRY);
    }
    bail!(
        "VM startup timed out; see {}",
        instance.path("vm.log").display()
    )
}

pub fn supervise(instance: &Instance, console: bool, usb: &[UsbDevice]) -> Result<()> {
    let ownership = instance.lockfile("running.lock")?;
    ownership
        .try_lock()
        .context("another VM supervisor owns this instance")?;
    ensure!(instance.prepared()?, "no prepared VM state");
    for socket in [QMP, AGENT, TPM, CONSOLE] {
        match fs::remove_file(instance.path(socket)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("remove stale {socket}")),
        }
    }

    let install = !instance.installed()?;
    let boot_marker = instance.path("installer-boot-issued");
    let installer_boot = install && !boot_marker.try_exists()?;
    if !install {
        retire_media(instance)?;
    }

    let mut tpm = spawn_owned(
        Command::new(&instance.profile.swtpm)
            .current_dir(&instance.dir)
            .args([
                "socket",
                "--tpm2",
                "--tpmstate",
                "dir=machine/tpm",
                "--ctrl",
                "type=unixio,path=tpm.sock,mode=0600",
            ]),
    )
    .context("start swtpm")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !instance.path(TPM).try_exists()? {
        ensure!(tpm.0.try_wait()?.is_none(), "swtpm stopped during startup");
        ensure!(Instant::now() < deadline, "swtpm socket did not appear");
        thread::sleep(RETRY);
    }

    let mut command = qemu_command(instance, install, installer_boot, console, usb)?;
    let mut qemu = spawn_owned(&mut command).context("start QEMU")?;
    let mut monitor = loop {
        if let Ok(monitor) = qmp(instance) {
            break monitor;
        }
        ensure!(qemu.0.try_wait()?.is_none(), "QEMU stopped during startup");
        ensure!(
            Instant::now() < deadline,
            "QEMU control socket did not become ready"
        );
        thread::sleep(RETRY);
    };
    ensure!(
        monitor.call("query-kvm", json!({}))?["enabled"] == true,
        "QEMU did not enable KVM"
    );
    if installer_boot {
        File::create(boot_marker)?.sync_all()?;
        File::open(&instance.dir)?.sync_all()?;
    }
    monitor.call("cont", json!({}))?;
    drop(monitor);

    let mut needs_install_check = install;
    let result = loop {
        if let Some(result) = qemu.0.try_wait()? {
            break result;
        }
        if tpm.0.try_wait()?.is_some() {
            break wait_for_exit(&mut qemu.0, Instant::now() + TPM_EXIT_TIMEOUT)
                .context("swtpm stopped while the VM was running")?;
        }
        if needs_install_check && let Ok(result) = provisioning_state(instance) {
            match result {
                Provisioning::Pending => {}
                Provisioning::Complete => {
                    remove_file(&instance.path("provision-error"))?;
                    instance.mark_installed()?;
                    needs_install_check = false;
                }
                Provisioning::Failed(message) => {
                    fs::write(instance.path("provision-error.new"), message)?;
                    fs::rename(
                        instance.path("provision-error.new"),
                        instance.path("provision-error"),
                    )?;
                    needs_install_check = false;
                }
            }
        }
        thread::sleep(Duration::from_secs(1));
    };
    if instance.installed()? {
        retire_media(instance)?;
    }
    ensure!(result.success(), "QEMU exited ({result})");
    let result = wait_for_exit(&mut tpm.0, Instant::now() + TPM_EXIT_TIMEOUT)
        .context("wait for swtpm after QEMU shutdown")?;
    ensure!(result.success(), "swtpm exited ({result})");
    Ok(())
}

fn retire_media(instance: &Instance) -> Result<()> {
    for media in ["answer.iso", "setup.iso"] {
        remove_file(&instance.machine_path(media))?;
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn qemu_command(
    instance: &Instance,
    install: bool,
    installer_boot: bool,
    console: bool,
    usb: &[UsbDevice],
) -> Result<Command> {
    let profile = &instance.profile;
    let uuid = fs::read_to_string(instance.machine_path("uuid")).context("read the VM UUID")?;
    let mut qemu = Command::new(&profile.qemu);
    qemu.current_dir(&instance.dir)
        .args([
            "-machine",
            "q35,smm=on",
            "-accel",
            "kvm",
            "-cpu",
            "host",
            "-smp",
        ])
        .arg(profile.cpus.to_string())
        .arg("-m")
        .arg(profile.memory_mib.to_string())
        .arg("-name")
        .arg(&profile.name)
        .args(["-uuid", uuid.trim()])
        .args([
            "-S",
            "-display",
            "none",
            "-monitor",
            "none",
            "-serial",
            "none",
            "-boot",
            "strict=on",
            "-global",
            "driver=cfi.pflash01,property=secure,value=on",
            "-qmp",
            "unix:qmp.sock,server=on,wait=off",
            "-chardev",
            "socket,id=tpm,path=tpm.sock",
            "-tpmdev",
            "emulator,id=tpm0,chardev=tpm",
            "-device",
            "tpm-crb,tpmdev=tpm0",
            "-chardev",
            "socket,id=agent,path=agent.sock,server=on,wait=off",
            "-device",
            "virtio-serial-pci",
            "-device",
            "virtserialport,chardev=agent,name=org.qemu.guest_agent.0",
            "-drive",
        ])
        .arg(format!(
            "if=pflash,unit=0,format=raw,readonly=on,file={}",
            profile.firmware.display()
        ))
        .args([
            "-drive",
            "if=pflash,unit=1,format=raw,file=machine/OVMF_VARS.fd",
            "-drive",
            "if=none,format=qcow2,id=disk,file=machine/windows.qcow2",
            "-device",
            "ide-hd,drive=disk,bus=ide.0,bootindex=0",
        ]);
    if profile.offline {
        qemu.args(["-nic", "none"]);
    } else {
        // Keep the serial controller at its original PCI slot on existing disks.
        qemu.args(["-netdev", "user,id=lan", "-device", "e1000e,netdev=lan"]);
    }
    if console {
        qemu.args(["-vnc", "none"]);
    }
    if install {
        let boot = if installer_boot { ",bootindex=1" } else { "" };
        add_cd(
            &mut qemu,
            "setup-iso",
            Path::new("machine/setup.iso"),
            1,
            boot,
        )?;
        add_cd(
            &mut qemu,
            "answer-iso",
            Path::new("machine/answer.iso"),
            2,
            "",
        )?;
        add_cd(&mut qemu, "virtio-iso", &profile.virtio_iso, 3, "")?;
    }
    usb::append_qemu_args(&mut qemu, usb);
    Ok(qemu)
}

fn add_cd(command: &mut Command, name: &str, path: &Path, port: u8, boot: &str) -> Result<()> {
    let path = path
        .to_str()
        .with_context(|| format!("CD media path is not UTF-8: {}", path.display()))?;
    let block = json!({
        "driver": "raw",
        "node-name": name,
        "read-only": true,
        "file": { "driver": "file", "filename": path }
    });
    command
        .arg("-blockdev")
        .arg(block.to_string())
        .arg("-device")
        .arg(format!("ide-cd,drive={name},bus=ide.{port}{boot}"));
    Ok(())
}

fn qmp(instance: &Instance) -> Result<Connection> {
    Connection::qmp(instance.connect(QMP)?, IO_TIMEOUT)
}

fn agent(instance: &Instance, timeout: Duration) -> Result<Connection> {
    Connection::guest_agent(instance.connect(AGENT)?, timeout)
}

fn agent_ping(instance: &Instance) -> Result<bool> {
    let lock = instance.lockfile("agent.lock")?;
    if !try_lock(&lock)? {
        return Ok(!try_lock(&instance.lockfile("agent-active.lock")?)?);
    }
    agent(instance, Duration::from_millis(500))?.call("guest-ping", json!({}))?;
    Ok(true)
}

enum Provisioning {
    Pending,
    Complete,
    Failed(String),
}

fn provisioning_state(instance: &Instance) -> Result<Provisioning> {
    let lock = instance.lockfile("agent.lock")?;
    if !try_lock(&lock)? {
        return Ok(Provisioning::Pending);
    }
    let mut guest = agent(instance, Duration::from_millis(750))?;
    let account = instance.profile.local_user.replace('\'', "''");
    let script = format!(
        r#"if (Test-Path 'C:\ProgramData\winvm\provision-error') {{
  [Console]::Error.WriteLine((Get-Content 'C:\ProgramData\winvm\provision-error' -Raw))
  exit 42
}}
if (!(Test-Path 'C:\ProgramData\winvm\provisioned')) {{ exit 11 }}
if ((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State').ImageState -ne 'IMAGE_STATE_COMPLETE') {{ exit 12 }}
$release = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
if ($release.EditionID -notin @('EnterpriseS', 'EnterpriseSEval') -or $release.CurrentBuildNumber -ne '26100') {{ exit 13 }}
$account = Get-LocalUser -Name '{account}'
if ($account.PrincipalSource -ne 'Local' -or !$account.Enabled) {{ exit 14 }}
exit 0"#,
    );
    let argv = [
        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    let output = guest.guest_exec(&argv, Some(Instant::now() + Duration::from_secs(10)))?;
    Ok(match output.exit_code() {
        Some(0) => Provisioning::Complete,
        Some(13) => Provisioning::Failed("the guest is not Enterprise LTSC 2024".into()),
        Some(14) => Provisioning::Failed(format!(
            "the guest does not have an enabled local account named {}",
            instance.profile.local_user
        )),
        Some(42) => Provisioning::Failed(String::from_utf8_lossy(&output.stderr).into_owned()),
        _ => Provisioning::Pending,
    })
}

fn wait_for_windows(instance: &Instance, deadline: Option<Instant>) -> Result<()> {
    loop {
        if let Ok(error) = fs::read_to_string(instance.path("provision-error")) {
            bail!("Windows provisioning failed: {}", error.trim());
        }
        ensure!(
            live(instance)?,
            "the VM stopped before Windows became ready; see {}",
            instance.path("vm.log").display()
        );
        if instance.installed()? && agent_ping(instance).unwrap_or(false) {
            return Ok(());
        }
        ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "Windows did not become ready before the timeout"
        );
        thread::sleep(RETRY);
    }
}

fn live(instance: &Instance) -> Result<bool> {
    Ok(!try_lock(&instance.lockfile("running.lock")?)?)
}

fn try_lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error).context("lock the VM state"),
    }
}

pub fn lock_until(file: &File, deadline: Instant) -> Result<()> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for another winvm operation"
        );
        if try_lock(file)? {
            return Ok(());
        }
        thread::sleep(RETRY);
    }
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        ensure!(
            Instant::now() < deadline,
            "process did not exit before the timeout"
        );
        thread::sleep(RETRY);
    }
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_owned(command: &mut Command) -> Result<OwnedChild> {
    kill_on_parent_exit(command);
    Ok(OwnedChild(command.spawn()?))
}

pub fn start_session(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn kill_on_parent_exit(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

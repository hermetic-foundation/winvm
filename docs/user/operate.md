# Manage a Windows VM

Use the packaged `winvm` command from the [first-run guide](README.md).
The default VM has two virtual CPUs, 4 GiB of RAM, and an 80 GiB virtual disk.

## Create a password file

Use `winvm create-password-file --stdin` to supply the initial password for a
fresh VM. Type the password at the hidden prompt and press Enter.

```sh
export WINVM_PASSWORD_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/winvm/password"
winvm create-password-file --stdin "$WINVM_PASSWORD_FILE"
```

You can also pipe or redirect one nonempty UTF-8 line. The command preserves
spaces and accepts up to 1024 bytes, including an optional line ending. It
creates the file with mode `0600` and missing parent directories with mode
`0700`. It fails if the password file path already exists.
Omit `--stdin` to generate a password or reuse a valid file at that path.

## Install from your own ISO

For a fresh VM, set `WINVM_PASSWORD_FILE` to the private file containing the
initial password. Supply a local x64 Windows 11 Enterprise LTSC 2024
commercial or evaluation ISO at install time.

```sh
winvm up --wait --iso /absolute/path/to/windows-ltsc.iso
```

`--iso` skips the managed ISO download and leaves your source ISO intact.
Commercial media is available through [Microsoft Volume Licensing](https://learn.microsoft.com/en-us/microsoft-365/commerce/licenses/download-vl-products).
For a project that requires a specific ISO digest or image name, set those
options in its [flake profile](flake.md).

## Open the Windows console

From a Linux desktop with X11 or Xwayland, run this command to open a window
for the VM.

```sh
winvm up --gui
```

The command starts the VM if needed. Add `--wait` to wait for Windows to
become ready in the terminal while the window shows Setup. Closing the window
leaves the VM running. Run `winvm up --gui` again to reopen it.

If the window fails to open, check `viewer.log` in the VM's state directory.
If the VM is still running from before console support was added, shut it
down with `winvm stop`, then run `winvm up --gui`.

## Pass a host USB device to Windows

Run `lsusb` on the Linux host and find the peripheral's `Bus` and `Device`
numbers. For `Bus 001 Device 005`, use the following command to start the VM.

```sh
winvm up --usb 001/005 --wait
```

The account running winvm needs read and write access to the corresponding
device node, `/dev/bus/usb/001/005` in this example. Repeat `--usb` for each
device. The host and other VMs may lose access to the device while Windows
uses it. Unmount any host filesystems on a USB drive before passing it through.

The selection applies to one launch. To change it, run `winvm stop` and start
the VM again with the desired flags. Run `lsusb` again after reconnecting a
device because Linux may assign a new number. If startup fails, check `vm.log`
in the VM state directory for the QEMU error.

## Check readiness and run a command

```sh
winvm status --json
winvm exec -- powershell.exe -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()'
```

The JSON field `state` is `stopped`, `starting`, or `running`. Use `ready`
to decide when to run commands. Windows Setup can still be working while
`state` is `running`. For a fresh instance, the command prints this object.

```json
{"schemaVersion":1,"state":"stopped","ready":false,"installed":false,"installationMediaAttached":false}
```

`exec` runs under the Windows guest agent service account. Pass the executable
and its arguments after `--`. In the example, single quotes keep the Linux
shell from expanding the PowerShell variable. Guest stdout and stderr arrive
separately after the command finishes. A host operation error prints a
`winvm:` diagnostic on stderr and returns status `125`. A guest program can
also exit with `125`. For Windows exit codes above 255, `exec` prints the
full code on stderr and returns the low byte, with zero mapped to 1.
When artifact collection fails, `exec` keeps a nonzero command status.
The [CI guide](ci.md) shows how to copy files and use `run` for distinct job
outcomes and the full Windows exit code.

## Check LAN or internet access

Windows uses the Linux host's connection. To test outbound HTTPS, run the
following command. Replace the URL with a known service on your LAN to test
that route.

```sh
winvm exec -- powershell.exe -NoProfile -Command '(Invoke-WebRequest -UseBasicParsing -TimeoutSec 30 https://example.com).StatusCode'
```

## Stop and resume

```sh
winvm stop
winvm up --wait
```

Shutdown preserves the Windows disk, UEFI variables, and TPM state. After a
successful install, the supervisor removes the generated setup and answer ISOs
during normal shutdown. If it exits early, those files can remain in the
private state directory, including the password on the answer disc. Starting
the installed VM again removes any remaining install ISOs before booting.

You can close your Linux shell while the VM runs. Use `stop` when you want
Windows to shut down.

From the winvm checkout, `nix run .#winvm -- status --json` invokes the same
packaged CLI for a single command.

## Choose where files live

| Setting | Purpose | Default |
| --- | --- | --- |
| `WINVM_STATE_DIR` or global `--state-dir` | Private directory for a persistent VM, including its disk and `vm.log` | `$XDG_STATE_HOME/winvm/<profile-name>`, normally `~/.local/state/winvm/winvm` for the default profile |
| `XDG_CACHE_HOME` | Parent of the verified evaluation ISO cache on the host | `~/.cache`, with media in `winvm/media/` beneath it |
| `WINVM_PASSWORD_FILE` or `up --password-file` | Initial local account password on first install | Supply a file when installing |

Keep the state directory private (mode `0700`). The generated answer ISO
contains the password during installation. Reuse the original flake profile
for an existing instance. Set a distinct state directory for each persistent
VM you want to run at the same time. [Downstream flake profiles](flake.md)

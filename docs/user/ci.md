# Run a Windows check in CI

Use an x86-64 Linux runner with Nix flakes enabled and read/write access to
`/dev/kvm`. This example installs Windows on a fresh disk, checks that Secure
Boot is on, then shuts down and removes that job's VM.

Save the following as `ci/windows-smoke.sh` in the project that exports your
[Windows flake package](flake.md).

```bash
#!/usr/bin/env bash
set -euo pipefail

exec winvm run --timeout 65m -- powershell.exe -NoProfile -NonInteractive -Command '
	if (-not (Confirm-SecureBootUEFI -ErrorAction Stop)) { exit 23 }
	Write-Output "Secure Boot is on"
'
```

Run this step from your flake's root. The shell puts the `winvm` executable
from your locked package on `PATH`.

```sh
nix shell .#windows-ci --command bash ci/windows-smoke.sh
```

The job prints `Secure Boot is on` on success. A disabled Secure Boot setting
makes PowerShell exit with `23`, which fails the CI step with shell status `1`.

## Job deadline and cleanup

`winvm run` creates a private job directory under `$TMPDIR` or `/tmp`. For a
fresh installation, it generates the local account password. To use local
media, pass `--iso /absolute/path/to/windows.iso` before `--`.

The default timeout is 45 minutes. `--timeout` sets one deadline for media
retrieval, installation, provisioning, command execution, and file transfers.
A deadline returns status `124`. A host error returns status `125`. Cancellation by
`SIGINT`, `SIGTERM`, `SIGHUP`, or `SIGQUIT` returns 128 plus the signal number.

When the job ends, `winvm` powers off the VM, waits for its processes to
exit, and removes its state. A separate cleanup process also handles
launcher death.

## Reuse the installer download

The host caches the verified evaluation ISO under `$XDG_CACHE_HOME/winvm/media`,
or `$HOME/.cache/winvm/media` by default. For recurring jobs, keep this
directory on the runner with mode `0700` and the runner user as owner. Plain
`winvm run` installs Windows on a fresh disk using the cached ISO.

## Reuse a prepared Windows installation

Add `--base-cache` to the CI script to reuse an installation and its provisioned
tools. Set the cache path before the job command.

```bash
base_cache="${XDG_CACHE_HOME:-$HOME/.cache}/winvm/bases"
exec winvm run --base-cache "$base_cache" --timeout 65m -- powershell.exe -NoProfile -Command '[Environment]::OSVersion.VersionString'
```

Keep the same cache path on the KVM runner across jobs. The cache and each
disposable job are private to the runner account.

On a cache miss, one job installs Windows, runs provisioning, and waits for a
clean shutdown before publishing the base. Other jobs with the same key wait
for it, then boot their own qcow2 overlays and private copies of the base's
UEFI variables and TPM state. The key includes the ISO SHA-256, image
selection, Nix profile, provisioning script, and packaged installer.

For a local ISO, pass the same `--iso` to jobs using the base. A cached
installation from the managed evaluation ISO can boot without the ISO file.
The initial Windows account, password, and machine identity come from the
base. For an interactive VM, use `winvm up --base-cache` with a fresh
`--state-dir`. Supply a password file if that command needs to build the base.

Keep the base at its original path until every overlay that uses it has been
removed. If a build is interrupted, the next request for that base discards
the incomplete build.

## Give a job a host USB device

Use `lsusb` on the runner to find the bus and device numbers. For
`Bus 001 Device 005`, pass `--usb 001/005` before the guest command separator.

```sh
winvm run --usb 001/005 -- powershell.exe -NoProfile -Command \
    'Get-PnpDevice -PresentOnly | Where-Object InstanceId -like "USB\VID_*"'
```

Repeat `--usb` for each device. Give the runner account read and write access
to each device node and schedule a single job per physical device at a time.
Each selection applies to that job's VM. If the job uses `--base-cache`, winvm
attaches the devices when it starts the job overlay, after the base is ready.
[Pass a host USB device to Windows](operate.md#pass-a-host-usb-device-to-windows)

## Run your project's check

Replace the `winvm run` command in the CI script with a command that runs
your project's check. Pass `--workspace` to copy the selected host directory
into a fresh Windows directory and run the command there. Transfers use
VirtIO serial and also work when the flake profile sets `offline = true;`.

```bash
exec winvm run --timeout 65m --workspace . \
	--artifact reports/junit.xml --artifact 'reports/test run.log' \
	-- powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File '.\ci\check.ps1'
```

Repeat `--artifact` for each file to copy back. Use literal paths relative to
the workspace and separate directories with `/`. The example copies
`reports/junit.xml` from Windows back to `reports/junit.xml` in the host
checkout. `winvm` creates missing parent directories and replaces an existing
report after the copy completes.

After the command exits, `winvm` attempts every requested copy, even when the
check fails. Copy errors appear in the JSON `error` field or on stderr in text
mode. A copy error after a successful check returns status `125`. If the check
already failed, its outcome and Windows exit code remain available in the
job result.

Select a workspace with ordinary files and directories that have
Windows-compatible names. Keep the job's temporary directory and any
prepared Windows cache outside the workspace. The same workspace and artifact
flags work with `winvm exec` on a persistent VM.

If the PowerShell script invokes a test executable, use `exit $LASTEXITCODE`
after the invocation to pass through its exit code.

## Save a job result

`run --json` writes a single object with `schemaVersion: 1` to stdout.
The `exitCode` field holds the full unsigned 32-bit Windows exit code when
available. The `exceptionCode` and `error` fields carry an exception code and
a diagnostic when available. Unavailable values are `null`.

| Shell status | JSON `outcome` | Meaning |
| --- | --- | --- |
| 0 | `success` | The command exited with code 0 and the VM cleanup succeeded. |
| 1 | `testFailure` | The command exited with a nonzero code or an unhandled exception. |
| 124 | `timeout` | The job exceeded its deadline. |
| 125 | `hostError` | Setup, communication, output capture, artifact collection after a successful check, or cleanup failed. |
| 128 + signal | `cancelled` | The job was interrupted by a cancellation signal. |

To save the JSON result and emit both CI logs, capture the shell status before
decoding the `stdoutBase64` and `stderrBase64` fields.

```bash
check=$(cat ci/check.ps1)
job_status=0
winvm run --json --timeout 65m -- powershell.exe -NoProfile -NonInteractive -Command "$check" \
	> job.json || job_status=$?
jq -jr '.stdoutBase64 // ""' job.json | base64 -d
jq -jr '.stderrBase64 // ""' job.json | base64 -d >&2
exit "$job_status"
```

If output is truncated, the result keeps the captured bytes and any reported
exit or exception code. It sets `outputTruncated` to `true` and reports
`hostError`. The guest returns logs after the process exits, so logs can be
unavailable on timeout or cancellation.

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
makes PowerShell exit with `23`, which fails the CI step with the same status.

## Job deadline and cleanup

`winvm run` installs Windows in a private directory under `$TMPDIR` or `/tmp`
and generates the local account password for each job. To use local media,
pass `--iso /absolute/path/to/windows.iso` before `--`.

The default timeout is 45 minutes. `--timeout` sets one deadline for media
retrieval, installation, provisioning, and command execution. A deadline or
host error returns status `125`. Cancellation by `SIGINT`, `SIGTERM`,
`SIGHUP`, or `SIGQUIT` returns 128 plus the signal number.

When the job ends, `winvm` powers off the VM, waits for its processes to
exit, and removes its state. A separate cleanup process also handles
launcher death.

## Reuse the installer download

The host caches the verified evaluation ISO under `$XDG_CACHE_HOME/winvm/media`,
or `$HOME/.cache/winvm/media` by default. For recurring jobs, keep this
directory on the runner with mode `0700` and the runner user as owner. Each
job installs Windows on a fresh disk using the cached ISO.

## Run your project's check

Replace the PowerShell command with a check that runs under the Windows guest
service account. The guest has no network adapter or shared checkout. For a
short script kept in your repository, pass its contents as one argument. In
the CI script above, replace the `exec winvm run` command with these lines.

```bash
check=$(cat ci/check.ps1)
exec winvm run --timeout 65m -- powershell.exe -NoProfile -NonInteractive -Command "$check"
```

This passes the script text only. Any files it reads must exist in Windows.
The host receives stdout and stderr after the command exits.

Windows exit codes can exceed the shell's 8-bit range. For example, a guest
exit code of `256` returns host status `0`. `winvm` reports the full code on
stderr. For a test executable where any nonzero exit means failure, check its
code inside your PowerShell script and return `1` for failure.

```powershell
$ErrorActionPreference = 'Stop'
& 'C:\tools\tests.exe'
if ($LASTEXITCODE -ne 0) {
	[Console]::Error.WriteLine("tests.exe exited with $LASTEXITCODE")
	exit 1
}
exit 0
```

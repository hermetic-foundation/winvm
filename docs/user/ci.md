# Run a Windows check in CI

Use an x86-64 Linux runner with Nix flakes enabled and read/write access to
`/dev/kvm`. This example installs Windows on a fresh disk, checks that Secure
Boot is on, then shuts down and removes that job's VM.

Save the following as `ci/windows-smoke.sh` in the project that exports your
[Windows flake package](flake.md).

```bash
#!/usr/bin/env bash
set -euo pipefail
umask 077

job=$(mktemp -d)
export WINVM_STATE_DIR="$job/state"
export WINVM_PASSWORD_FILE="$job/password"
printf 'Job VM state: %s\n' "$WINVM_STATE_DIR"

cleanup() {
	local result=$?
	trap - EXIT
	trap 'result=130' INT
	trap 'result=143' TERM
	if (( result == 0 )); then
		winvm stop --timeout 4m || result=$?
	fi
	if (( result != 0 )) && ! winvm stop --force --timeout 10s; then
		printf 'Could not stop the VM. Its private state is at %s\n' "$WINVM_STATE_DIR" >&2
		exit "$result"
	fi
	if ! rm -rf -- "$job" && (( result == 0 )); then
		result=1
	fi
	exit "$result"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

random=$(od -An -N16 -tx1 /dev/urandom | tr -d '[:space:]')
printf 'Aa1!%s\n' "$random" >"$WINVM_PASSWORD_FILE"
unset random

winvm up --wait --timeout 60m
winvm exec --timeout 5m -- powershell.exe -NoProfile -NonInteractive -Command '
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
The cleanup trap powers off this disposable guest on failure or cancellation.
Configure the runner to send `TERM` to the step's process group and allow time
for cleanup before a hard kill. After a hard kill on a persistent runner,
use the same package and job state directory with `winvm stop --force` before
removing the state.

## Reuse the installer download

The host caches the verified evaluation ISO under `$XDG_CACHE_HOME/winvm/media`,
or `$HOME/.cache/winvm/media` by default. For recurring jobs, keep this
directory on the runner with mode `0700` and the runner user as owner. Plain
`winvm up` installs Windows on each fresh job disk. Keep the job directory
private. The disk and the answer ISO created during setup can contain credentials.

## Reuse a prepared Windows installation

If your pinned package lists `--base-cache` in `winvm up --help`, you can
reuse an installation and its provisioned tools. Replace the `winvm up` line
in the CI script with these lines.

```bash
base_cache="${XDG_CACHE_HOME:-$HOME/.cache}/winvm/bases"
winvm up --base-cache "$base_cache" --wait --timeout 60m
```

Keep the same cache path on the KVM runner across jobs. Keep using a fresh
`WINVM_STATE_DIR` for each job. The cache and job state are private to the
runner account.

On a cache miss, one job installs Windows, runs provisioning, and waits for a
clean shutdown before publishing the base. Other jobs with the same key wait
for it, then boot their own qcow2 overlays and private copies of the base's
UEFI variables and TPM state. The key includes the ISO SHA-256, image
selection, Nix profile, provisioning script, and packaged installer.

For a local ISO, pass the same `--iso` to jobs using the base. A cached
installation from the managed evaluation ISO can boot without the ISO file.
The initial Windows account, password, and machine identity come from the
base. The password file is required only to build a base.

Keep the base at its original path until every overlay that uses it has been
removed. The cleanup trap removes each job's state after its VM stops.

## Run your project's check

Replace the PowerShell command with a check that runs inside Windows. The
guest agent runs it as a service account. The guest has no network adapter or
shared checkout. For a short script kept in your repository, pass its contents
from the host as one argument. In the CI script above, replace the `winvm exec`
command with these lines.

```bash
check=$(cat ci/check.ps1)
winvm exec -- powershell.exe -NoProfile -NonInteractive -Command "$check"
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

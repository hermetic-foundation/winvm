#!/usr/bin/env bash
set -euo pipefail

if (( $# < 1 || $# > 3 )); then
    printf 'Usage: %s /path/to/bin/winvm [/path/to/Windows11EnterpriseLTSC2024.iso [EnterpriseS|EnterpriseSEval]]\n' "$0" >&2
    exit 2
fi

winvm=$(realpath -e -- "$1")
if [[ ! -f $winvm || ! -x $winvm ]]; then
    printf 'Provide an executable winvm package.\n' >&2
    exit 2
fi
media_args=()
iso=
edition=EnterpriseSEval
if (( $# >= 2 )); then
    iso=$(realpath -e -- "$2")
    if [[ ! -f $iso || ! -r $iso ]]; then
        printf 'Provide a readable LTSC ISO.\n' >&2
        exit 2
    fi
    media_args=(--iso "$iso")
    edition=${3:-EnterpriseS}
fi
case $edition in
    EnterpriseS|EnterpriseSEval) ;;
    *) printf 'Expected edition must be EnterpriseS or EnterpriseSEval.\n' >&2; exit 2 ;;
esac
command -v jq >/dev/null || { printf 'This test requires jq.\n' >&2; exit 2; }

umask 077
work_dir=$(mktemp -d -t winvm-e2e.XXXXXXXXXX)
export WINVM_STATE_DIR="$work_dir/state"
export WINVM_PASSWORD_FILE="$work_dir/password"

cleanup() {
    local result=$?
    if (( result == 0 )); then
        rm -rf -- "$work_dir"
    else
        "$winvm" stop --timeout 15s >"$work_dir/cleanup.log" 2>&1 || true
        rm -f -- "$WINVM_PASSWORD_FILE"
        printf 'Failure logs and VM state are in %s\n' "$work_dir" >&2
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -- "$WINVM_STATE_DIR"
"$winvm" create-password-file "$WINVM_PASSWORD_FILE"

assert_running() {
    local attached=$1
    local status_file=$2
    "$winvm" status --json >"$status_file"
    jq -e --argjson attached "$attached" \
        '.state == "running" and .ready == true and .installationMediaAttached == $attached' \
        "$status_file" >/dev/null
}

assert_stopped() {
    local status_file=$1
    "$winvm" status --json >"$status_file"
    jq -e '.state == "stopped" and .ready == false' "$status_file" >/dev/null
}

verify_guest=$(cat <<'POWERSHELL'
$ErrorActionPreference = 'Stop'
$account = Get-LocalUser -Name 'winvm'
if ([string]$account.PrincipalSource -ne 'Local' -or -not $account.Enabled) {
    throw 'The winvm account must be a local, enabled user.'
}
$release = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
if ($release.EditionID -ne $expectedEdition -or $release.CurrentBuildNumber -ne '26100') {
    throw "Expected Windows edition $expectedEdition build 26100. Found $($release.EditionID) build $($release.CurrentBuildNumber)."
}
if ((Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State' 'ImageState') -ne 'IMAGE_STATE_COMPLETE') {
    throw 'Windows Setup did not complete.'
}
if (-not (Confirm-SecureBootUEFI)) {
    throw 'Secure Boot is disabled.'
}
if (-not (Get-NetIPConfiguration | Where-Object { $_.IPv4Address -and $_.IPv4DefaultGateway })) {
    throw 'Windows did not acquire an IPv4 address and default gateway.'
}
$tpm = Get-CimInstance -Namespace 'root\CIMV2\Security\MicrosoftTpm' -ClassName 'Win32_Tpm'
if (-not $tpm -or ($tpm.SpecVersion -split ',')[0].Trim() -ne '2.0') {
    throw 'The guest does not have a TPM 2.0 device.'
}
[Console]::Out.Write((Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Cryptography' 'MachineGuid'))
POWERSHELL
)
verify_guest="\$expectedEdition = '$edition'; $verify_guest"

assert_stopped "$work_dir/status-before-install.json"
printf 'Installing Windows from %s\n' "${iso:-the managed Microsoft evaluation ISO}"
"$winvm" up "${media_args[@]}" --wait --timeout 60m >"$work_dir/install.log" 2>&1
assert_running true "$work_dir/status-after-install.json"
"$winvm" exec -- powershell.exe -NoProfile -NonInteractive -Command "$verify_guest" \
    >"$work_dir/installed-machine-id" 2>"$work_dir/verify-install.log"
test -s "$work_dir/installed-machine-id"

printf 'Restarting with installation media detached\n'
"$winvm" stop --timeout 2m >"$work_dir/stop-after-install.log" 2>&1
assert_stopped "$work_dir/status-before-restart.json"
"$winvm" up --wait --timeout 5m >"$work_dir/restart.log" 2>&1
assert_running false "$work_dir/status-after-restart.json"
"$winvm" exec -- powershell.exe -NoProfile -NonInteractive -Command "$verify_guest" \
    >"$work_dir/restarted-machine-id" 2>"$work_dir/verify-restart.log"
cmp -- "$work_dir/installed-machine-id" "$work_dir/restarted-machine-id"

guest_exit=0
"$winvm" exec -- powershell.exe -NoProfile -NonInteractive -Command \
    "[Console]::Out.Write('winvm stdout'); [Console]::Error.Write('winvm stderr'); exit 23" \
    >"$work_dir/guest-stdout" 2>"$work_dir/guest-stderr" || guest_exit=$?
if (( guest_exit != 23 )); then
    printf 'Expected guest exit 23, got %d.\n' "$guest_exit" >&2
    exit 1
fi
printf '%s' 'winvm stdout' | cmp - "$work_dir/guest-stdout"
printf '%s' 'winvm stderr' | cmp - "$work_dir/guest-stderr"

printf 'Copying a workspace and retrieving test artifacts after a failed command\n'
workspace="$work_dir/test workspace"
mkdir -p "$workspace/scripts" "$workspace/inputs/empty" "$workspace/reports"
dd if=/dev/zero bs=70000 count=2 status=none >"$workspace/inputs/binary.dat"
printf '\001\r\n\377' >>"$workspace/inputs/binary.dat"
printf '%s' 'host copy' >"$workspace/unrequested.log"
printf '%s' 'previous report' >"$workspace/reports/junit.xml"
cat >"$workspace/scripts/run tests.ps1" <<'POWERSHELL'
param([string]$Label)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ($Label -cne 'one "quoted" argument\') { throw 'Unexpected script argument.' }
if (-not (Test-Path -LiteralPath 'inputs\empty' -PathType Container)) { throw 'Empty input directory is missing.' }
$cwd = [IO.Directory]::GetCurrentDirectory()
$report = [IO.Path]::Combine($cwd, 'reports\junit.xml')
[IO.File]::WriteAllText($report, '<testsuite tests="1" failures="1"/>')
[void][IO.Directory]::CreateDirectory([IO.Path]::Combine($cwd, 'reports\test logs'))
Copy-Item -LiteralPath 'inputs\binary.dat' -Destination 'reports\test logs\run [1].log'
[IO.File]::WriteAllText([IO.Path]::Combine($cwd, 'unrequested.log'), 'guest copy')
[IO.File]::WriteAllText([IO.Path]::Combine($cwd, 'guest-only.txt'), 'guest copy')
[Console]::Out.Write('workspace stdout')
[Console]::Error.Write('workspace stderr')
exit 23
POWERSHELL
guest_exit=0
label='one "quoted" argument'
"$winvm" exec --workspace "$workspace" --artifact reports/junit.xml --artifact 'reports/test logs/run [1].log' \
    -- powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File '.\scripts\run tests.ps1' \
    "$label\\" >"$work_dir/workspace-stdout" 2>"$work_dir/workspace-stderr" || guest_exit=$?
if (( guest_exit != 23 )); then
    cat "$work_dir/workspace-stderr" >&2
    printf 'Expected workspace command exit 23, got %d.\n' "$guest_exit" >&2
    exit 1
fi
printf '%s' 'workspace stdout' | cmp - "$work_dir/workspace-stdout"
printf '%s' 'workspace stderr' | cmp - "$work_dir/workspace-stderr"
printf '%s' '<testsuite tests="1" failures="1"/>' | cmp - "$workspace/reports/junit.xml"
cmp -- "$workspace/inputs/binary.dat" "$workspace/reports/test logs/run [1].log"
printf '%s' 'host copy' | cmp - "$workspace/unrequested.log"
test ! -e "$workspace/guest-only.txt"

remove_report=$(cat <<'POWERSHELL'
$ErrorActionPreference = 'Stop'
Remove-Item -LiteralPath 'reports/junit.xml'
[IO.File]::WriteAllBytes('empty.trx', [byte[]]@())
POWERSHELL
)
guest_exit=0
"$winvm" exec --workspace "$workspace" --artifact reports/junit.xml --artifact empty.trx \
    -- powershell.exe -NoProfile -NonInteractive -Command "$remove_report" \
    >"$work_dir/missing-stdout" 2>"$work_dir/missing-stderr" || guest_exit=$?
if (( guest_exit != 125 )); then
    cat "$work_dir/missing-stderr" >&2
    printf 'Expected a missing artifact to return 125, got %d.\n' "$guest_exit" >&2
    exit 1
fi
[[ $(<"$work_dir/missing-stderr") == *'copy artifact reports/junit.xml'* ]]
printf '%s' '<testsuite tests="1" failures="1"/>' | cmp - "$workspace/reports/junit.xml"
test -f "$workspace/empty.trx"
test ! -s "$workspace/empty.trx"

"$winvm" exec --workspace "$workspace" -- cmd.exe /d /c type unrequested.log >"$work_dir/cmd-stdout"
cmp -- "$workspace/unrequested.log" "$work_dir/cmd-stdout"

"$winvm" stop --timeout 2m >"$work_dir/stop-after-restart.log" 2>&1
assert_stopped "$work_dir/status-after-stop.json"
printf 'Passed Windows installation, restart, guest command, and artifact checks for %s.\n' "$edition"

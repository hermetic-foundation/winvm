#!/usr/bin/env bash
set -euo pipefail

if (( $# < 1 || $# > 3 )); then
    printf 'Usage: %s /path/to/bin/winvm [/path/to/Windows11EnterpriseLTSC2024.iso [EnterpriseS|EnterpriseSEval]]\n' "$0" >&2
    exit 2
fi
winvm=$(realpath -e -- "$1")
[[ -f $winvm && -x $winvm ]] || { printf 'Provide an executable winvm package.\n' >&2; exit 2; }
media_args=()
edition=EnterpriseSEval
if (( $# >= 2 )); then
    iso=$(realpath -e -- "$2")
    [[ -f $iso && -r $iso ]] || { printf 'Provide a readable LTSC ISO.\n' >&2; exit 2; }
    media_args=(--iso "$iso")
    edition=${3:-EnterpriseS}
fi
case $edition in
    EnterpriseS|EnterpriseSEval) ;;
    *) printf 'Expected edition must be EnterpriseS or EnterpriseSEval.\n' >&2; exit 2 ;;
esac
for tool in jq qemu-img; do
    command -v "$tool" >/dev/null || { printf 'This test requires %s.\n' "$tool" >&2; exit 2; }
done

umask 077
work_dir=$(mktemp -d -t winvm-base-e2e.XXXXXXXXXX)
cache=$work_dir/cache
unset WINVM_PASSWORD_FILE
install_pid=

job() (
    local name=$1
    shift
    umask 022
    exec "$winvm" --state-dir "$work_dir/$name" "$@"
)

cleanup() {
    local result=$? name
    if [[ -n $install_pid ]]; then
        kill "$install_pid" 2>/dev/null || true
        wait "$install_pid" 2>/dev/null || true
    fi
    if (( result == 0 )); then
        rm -rf -- "$work_dir"
    else
        for name in a b; do
            if [[ -d $work_dir/$name ]]; then
                job "$name" stop --timeout 15s >>"$work_dir/$name-cleanup.log" 2>&1 ||
                    job "$name" stop --force --timeout 15s >>"$work_dir/$name-cleanup.log" 2>&1 || true
            fi
        done
        printf 'Failure logs and VM state are in %s\n' "$work_dir" >&2
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

workspace="$work_dir/test workspace"
mkdir "$work_dir/run-tmp" "$workspace"
printf '\000prepared Windows fixture\377' >"$workspace/fixture.dat"
cat >"$workspace/check.ps1" <<'POWERSHELL'
$ErrorActionPreference = 'Stop'
$fixture = [IO.File]::ReadAllBytes('fixture.dat')
[void][IO.Directory]::CreateDirectory('reports')
[IO.File]::WriteAllBytes('reports\fixture.dat', $fixture)
[Console]::Out.Write('prepared Windows')
exit 256
POWERSHELL

printf 'Installing the base with a disposable run job\n'
(
    umask 022
    export TMPDIR="$work_dir/run-tmp"
    exec "$winvm" run --json --base-cache "$cache" "${media_args[@]}" --timeout 60m \
        --workspace "$workspace" --artifact reports/fixture.dat -- \
        powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File '.\check.ps1'
) >"$work_dir/run-stdout" 2>"$work_dir/run-stderr" &
install_pid=$!
start_deadline=$((SECONDS + 120))
until grep -q 'installing the Windows base' "$work_dir/run-stderr"; do
    if ! kill -0 "$install_pid" 2>/dev/null || (( SECONDS >= start_deadline )); then
        printf 'The first job did not begin installing the base.\n' >&2
        exit 1
    fi
    sleep 1
done

printf 'Starting job B while the run job prepares the base\n'
XDG_CACHE_HOME="$work_dir/unused-iso-cache" \
    job b up --base-cache "$cache" "${media_args[@]}" --wait --timeout 60m >"$work_dir/b-up.log" 2>&1
guest_exit=0
wait "$install_pid" || guest_exit=$?
install_pid=
(( guest_exit == 1 ))
jq -es 'length == 1 and (.[0] | .outcome == "testFailure" and .exitCode == 256 and .error == null
    and (.stdoutBase64 | @base64d) == "prepared Windows")' "$work_dir/run-stdout" >/dev/null
cmp -- "$workspace/fixture.dat" "$workspace/reports/fixture.dat"
[[ -z $(find "$work_dir/run-tmp" -mindepth 1 -maxdepth 1 -print -quit) ]]
[[ ! -e $work_dir/unused-iso-cache ]]

printf 'Starting job A while job B is running\n'
job a up --base-cache "$cache" "${media_args[@]}" --wait --timeout 5m >"$work_dir/a-up.log" 2>&1

shopt -s nullglob
bases=("$cache"/*/base)
(( ${#bases[@]} == 1 ))
base=${bases[0]}
[[ -O $cache && ! -L $cache ]]
mode=$(stat -c '%a' -- "$cache")
(( (8#$mode & 0077) == 0 ))
test -s "$base/windows.qcow2"
test -s "$base/OVMF_VARS.fd"
[[ ! -e $base/setup.iso && ! -e $base/answer.iso ]]

snapshot_base() (
    cd -- "$base"
    find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum --
)
snapshot_base >"$work_dir/base-before.sha256"

for name in a b; do
    job "$name" status --json >"$work_dir/$name-running.json"
    jq -e '.state == "running" and .ready and .installed and (.installationMediaAttached | not)' \
        "$work_dir/$name-running.json" >/dev/null
done

write_pids=()
for name in a b; do
    job "$name" exec -- powershell.exe -NoProfile -NonInteractive -Command \
        "\$ErrorActionPreference = 'Stop'; New-Item -ItemType File -Path 'C:\ProgramData\winvm-base-test-$name' -Value '$name' | Out-Null" \
        >"$work_dir/$name-write.log" 2>&1 &
    write_pids+=("$!")
done
write_failed=0
for pid in "${write_pids[@]}"; do
    wait "$pid" || write_failed=1
done
(( write_failed == 0 ))

verify_guest=$(cat <<'POWERSHELL'
$ErrorActionPreference = 'Stop'
if ((Get-Content -LiteralPath "C:\ProgramData\winvm-base-test-$own") -ne $own) {
    throw 'The job write is missing.'
}
if (Test-Path -LiteralPath "C:\ProgramData\winvm-base-test-$other") {
    throw 'The other job write is visible.'
}
$release = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
if ($release.EditionID -ne $expectedEdition -or $release.CurrentBuildNumber -ne '26100') {
    throw "Expected $expectedEdition build 26100. Found $($release.EditionID) build $($release.CurrentBuildNumber)."
}
if (-not (Confirm-SecureBootUEFI)) { throw 'Secure Boot is disabled.' }
$tpm = Get-CimInstance -Namespace 'root\CIMV2\Security\MicrosoftTpm' -ClassName 'Win32_Tpm'
if (-not $tpm -or ($tpm.SpecVersion -split ',')[0].Trim() -ne '2.0') { throw 'TPM 2.0 is missing.' }
$endorsementKey = Get-TpmEndorsementKeyInfo -HashAlgorithm Sha256
if (-not $endorsementKey.IsPresent -or -not $endorsementKey.PublicKeyHash) {
    throw 'The TPM endorsement key is missing.'
}
[Console]::Out.WriteLine((Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Cryptography' 'MachineGuid'))
[Console]::Out.WriteLine($endorsementKey.PublicKeyHash)
[Console]::Error.Write('winvm stderr')
exit 23
POWERSHELL
)
for name in a b; do
    other=a
    if [[ $name == a ]]; then other=b; fi
    guest_exit=0
    job "$name" exec -- powershell.exe -NoProfile -NonInteractive -Command \
        "\$expectedEdition = '$edition'; \$own = '$name'; \$other = '$other'; $verify_guest" \
        >"$work_dir/$name-identity" 2>"$work_dir/$name-verify.log" || guest_exit=$?
    if (( guest_exit != 23 )); then
        printf 'Expected guest exit 23 for job %s, got %d.\n' "$name" "$guest_exit" >&2
        exit 1
    fi
    printf '%s' 'winvm stderr' | cmp - "$work_dir/$name-verify.log"
    job "$name" stop --timeout 2m >"$work_dir/$name-stop.log" 2>&1
    job "$name" status --json | jq -e '.state == "stopped" and (.ready | not)' >/dev/null
    qemu-img info --output=json "$work_dir/$name/machine/windows.qcow2" |
        jq -e --arg backing "$base/windows.qcow2" \
            '.format == "qcow2" and ."full-backing-filename" == $backing and ."backing-filename-format" == "qcow2"' \
            >"$work_dir/$name-backing.json"
done
test -s "$work_dir/a-identity"
cmp -- "$work_dir/a-identity" "$work_dir/b-identity"

for file in OVMF_VARS.fd tpm/tpm2-00.permall; do
    a=$work_dir/a/machine/$file
    b=$work_dir/b/machine/$file
    [[ -s $base/$file && -s $a && -s $b && -w $a && -w $b ]]
    [[ ! $a -ef $b && ! $a -ef $base/$file && ! $b -ef $base/$file ]]
done
for file in windows.qcow2 OVMF_VARS.fd tpm/tpm2-00.permall; do
    mode=$(stat -c '%a' -- "$base/$file")
    (( (8#$mode & 0222) == 0 ))
done
snapshot_base >"$work_dir/base-after.sha256"
cmp -- "$work_dir/base-before.sha256" "$work_dir/base-after.sha256"
printf 'Passed parallel Windows jobs with one unchanged backing image and private writable state.\n'

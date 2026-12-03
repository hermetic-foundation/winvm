# Troubleshoot winvm

Run these commands in the same Nix shell and with the same `WINVM_STATE_DIR`
as the affected VM.

## The host cannot open `/dev/kvm`

```sh
ls -l /dev/kvm
test -r /dev/kvm && test -w /dev/kvm && echo 'KVM is accessible'
```

Use an x86-64 Linux runner that exposes KVM. If the device exists, give the
account running `winvm` read and write access through the host's KVM group or
device permissions. For a containerized runner, the host must also pass the
device through to the job.

## `up --wait` timed out

Inspect the VM before retrying. For the default profile, these commands show
its current status and the supervisor's most recent log. If your flake sets
a different profile name, substitute it for the final `winvm` in the path.

```sh
winvm status --json
state_dir=${WINVM_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/winvm/winvm}
tail -n 50 -- "$state_dir/vm.log"
```

A readiness timeout leaves the regular VM running. If its state is `running`,
use `winvm up --wait --timeout 15m` to give Setup more time. On a Linux desktop,
use `winvm up --gui` to see where Setup is in the
[Windows console](operate.md#open-the-windows-console). To shut the VM down,
use `winvm stop --timeout 4m`. If Windows cannot shut down and you
accept losing unsaved changes, `winvm stop --force` powers it off.

## The profile changed or setup was interrupted

For a profile mismatch, use the same flake lock, settings, and package that
created the disk. To install a changed profile alongside the original, set
`WINVM_STATE_DIR` to a new private directory.

After an interrupted installer boot, the next start tries the existing disk.
If setup cannot resume, stop that VM and choose a fresh directory for a clean
installation. Keep the previous directory private if you need its diagnostics.

## Windows reports a provisioning failure

On a provisioning failure reported by the guest agent, the host records the
message in `provision-error` in the instance's state directory. Check that
file and `vm.log`. Inside Windows, the bootstrap log is
`C:\ProgramData\winvm\bootstrap.log`. A custom provisioning script also has
`provision.log` and `provision-stderr.log` in that directory. If the profile
sets `offline = true;`, setup scripts must use files available inside the VM.

## A guest command timed out

`exec --timeout` bounds the host's wait. A guest process that exceeded the
deadline can still be running. Check its state before retrying a command with
side effects. Use `winvm run` for a job that must power off its VM on timeout.
[Run a Windows command in CI](ci.md)

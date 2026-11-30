# Develop and test winvm

Run these commands from the repository root on x86-64 Linux with Nix flakes enabled.

## Check a change without booting Windows

Enter the development shell and run the Rust checks for your checkout.

```sh
nix develop
cargo fmt --check
cargo fmt --manifest-path media/Cargo.toml --check
cargo test --locked
```

Run the flake checks to exercise the packaged CLI and installer.

```sh
nix flake check -L
```

The CLI check reads `status --json` for a fresh, stopped instance and exercises
password-file creation. The Rust tests also check password entry on a
pseudoterminal. The installer check builds a synthetic ISO and verifies
the EFI patch, unattended answers, password handling, and PowerShell
provisioning. Both checks run without a Windows ISO or access to `/dev/kvm`.
[Flake checks](../../flake.nix) · [Media test](../../tests/media-smoke.sh)

The flake also builds the guest-tools disc from pinned Fedora packages. It
carries the signed VirtIO serial driver and the Windows QEMU Guest Agent.
Windows Setup installs both so the host can send commands over the virtual
serial port. [Guest-tools disc](../../nix/guest-tools.nix)

## Test job isolation and cleanup

Run the lifecycle tests on Linux with read and write access to `/dev/kvm`.
The tests use simulated VM processes and need no Windows ISO.

```sh
nix develop -c cargo test --locked --features job-lifecycle-tests --test job-lifecycle
```

## Test a Windows installation on KVM

Use a host with read and write access to `/dev/kvm`, with `jq` on `PATH` and
enough temporary disk space for the install media and Windows system disk.
Build the default package. Its `winvm` executable supplies the VM profile,
firmware paths, and installer tools the Rust binary needs at runtime.

```sh
nix build .#winvm
bash tests/windows-e2e.sh ./result/bin/winvm
```

The test generates its own password and fetches the managed evaluation ISO on
first use. To test a local x64 LTSC 2024 evaluation ISO, pass its path and
the expected edition `EnterpriseSEval`.

```sh
bash tests/windows-e2e.sh ./result/bin/winvm /path/to/evaluation.iso EnterpriseSEval
```

For commercial media, use `EnterpriseS`.

```sh
bash tests/windows-e2e.sh ./result/bin/winvm /path/to/commercial.iso EnterpriseS
```

The test checks the Windows edition and build, local account, Secure Boot, and
TPM 2.0. It restarts the same VM with the install discs detached, then checks
guest stdout, stderr, and exit code `23`. It also runs a PowerShell script
from a copied workspace and verifies that a failed check returns its JUnit
report and binary log. A passing run exits `0` and removes its temporary VM.
On failure, the script prints the private work directory.
Use its `install.log` and `state/vm.log` to investigate. A failed installation
can leave the password on its answer disc. [End-to-end test](../../tests/windows-e2e.sh)

The failure handler gives Windows 15 seconds to shut down. If you plan to
remove the saved files, check the VM first. Set `work_dir` to the directory
printed by the test and use the package that ran it.

```sh
./result/bin/winvm --state-dir "$work_dir/state" status --json
./result/bin/winvm --state-dir "$work_dir/state" stop --timeout 4m
```

To check prepared base reuse, also put `qemu-img` on `PATH`.

```sh
bash tests/prepared-base-e2e.sh ./result/bin/winvm
```

This test boots concurrent jobs from the same installed Windows base. It
checks that both boot with matching UEFI and TPM state and that job writes
stay in their own overlays.

## Find the code for a change

| Change | Start here |
| --- | --- |
| CLI commands, flags, and defaults | [CLI entry point](../../src/main.rs) |
| Per-instance disk, media, and profile | [Instance management](../../src/instance.rs) |
| Prepared bases and job overlays | [Base cache](../../src/base.rs) |
| QEMU startup, readiness, shutdown, and guest commands | [VM lifecycle](../../src/vm.rs) and [QEMU protocol clients](../../src/protocol.rs) |
| Install media and unattended answers | [Media builder](../../installer/prepare-media), [Rust media helper](../../media/src/main.rs), and [answer template](../../installer/Autounattend.xml.in) |
| Guest provisioning | [Windows bootstrap](../../installer/bootstrap.ps1) |
| Downstream flake options, runtime dependencies, and VirtIO media | [Package builder](../../nix/mk-vm.nix) and [guest-tools ISO](../../nix/guest-tools.nix) |

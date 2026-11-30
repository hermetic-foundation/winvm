# winvm

`winvm` is a Nix-packaged CLI for installing and running Windows 11 Enterprise
LTSC 2024 on x86-64 Linux with QEMU/KVM. Windows Setup creates a local account
unattended. The guest runs headless with networking disabled. You can run
PowerShell or other guest commands from the host.

## Start a VM

Run these commands from the repository root. You need Nix with flakes enabled
and read and write access to `/dev/kvm`.

1. Create a private password file for the local Windows account `winvm`.
   This example generates a password if the file does not already exist. To
   choose your own password, save it on one line in a UTF-8 file with mode
   `0600` and set `PASSWORD_FILE` to its path.

   ```sh
   export PASSWORD_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/winvm/password"
   (
     umask 077
     mkdir -p -- "${PASSWORD_FILE%/*}"
     if [ ! -e "$PASSWORD_FILE" ]; then
       set -C
       printf 'Aa1!%s\n' "$(od -An -N16 -tx1 /dev/urandom | tr -d '[:space:]')" > "$PASSWORD_FILE"
     fi
   )
   ```

2. Install and start Windows.

   ```sh
   nix run .#winvm -- up --wait --password-file "$PASSWORD_FILE"
   ```

On first install, `up` fetches Microsoft's en-US x64 evaluation ISO, about
4.8 GiB, and verifies it against a pinned SHA-256 digest. The host reuses the
ISO from `$XDG_CACHE_HOME/winvm/media`, which defaults to
`$HOME/.cache/winvm/media`. [Microsoft's 90-day LTSC evaluation](https://www.microsoft.com/en-us/evalcenter/download-windows-11-enterprise)

`up --wait` returns after Windows Setup and provisioning finish, the local
account is ready, and the guest agent responds. The VM stays running.

## Run commands and restart the VM

```sh
nix run .#winvm -- status --json
nix run .#winvm -- exec -- powershell.exe -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'
```

`status --json` reports `"ready": true` when you can run guest commands.
When you finish, shut down the VM.

```sh
nix run .#winvm -- stop
```

If Windows needs more than two minutes to shut down, use `stop --timeout 4m`.
To boot the same VM again, run the following command.

```sh
nix run .#winvm -- up --wait
```

The VM reuses the disk, UEFI variables, and TPM state. The first install uses
the ISO and password file. You can also set the password file path with
`WINVM_PASSWORD_FILE`.

## Use your own ISO

On the first `up`, pass `--iso` to use a local x64 commercial or evaluation
Windows 11 Enterprise LTSC 2024 ISO.

```sh
nix run .#winvm -- up --wait --password-file "$PASSWORD_FILE" --iso /absolute/path/to/windows-ltsc.iso
```

Microsoft provides commercial media through its licensing portal.
[Volume Licensing downloads](https://learn.microsoft.com/en-us/microsoft-365/commerce/licenses/download-vl-products)

## VM state and scripting

The default VM uses two virtual CPUs, 4 GiB of memory, and an 80 GiB virtual
disk. The state directory defaults to `$XDG_STATE_HOME/winvm/<profile-name>`
or `$HOME/.local/state/winvm/<profile-name>`. The default profile is `winvm`.
Set `WINVM_STATE_DIR` to a distinct private directory for each concurrent
job. Keep the original flake lock and VM profile for an existing state
directory. Changes to the profile or to its QEMU and firmware packages
require a new state directory.

The state directory is private and holds the generated unattended media during
installation. This media contains the local password. After a successful
installation, shutdown removes the setup and answer images. The next start
uses the system disk with all installation discs detached. The flake builds a
separate guest-tools disc from pinned Fedora packages for the signed VirtIO
serial driver and QEMU Guest Agent. Keep a failed instance private if you
preserve its diagnostics. See `vm.log` in the state directory for errors from
QEMU and its supervisor.

A readiness timeout leaves the VM running.
On launch after an interruption, an existing instance boots from its disk. For
a clean retry of an incomplete installer boot, use a fresh state directory.

`status --json` reports a schema version, a machine state of `stopped`,
`starting`, or `running`, and the `ready`, `installed`, and
`installationMediaAttached` flags. `exec` runs as the Windows guest agent
service account, forwards stdout and stderr separately, and returns the Windows
exit code in the host's 8-bit exit status. For Windows codes above 255 it
reports the original code on stderr and returns the low byte. Host operation
errors use exit status 125 and report a diagnostic on stderr. `stop` requests
graceful shutdown. Use `stop --force` to power off immediately.

## Use from another flake

Add `winvm` as a flake input and export a configured package. An optional
PowerShell provisioning file can configure tools from media available inside
the guest.

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    winvm.url = "github:hermetic-foundation/winvm";
    winvm.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, winvm, ... }: {
    packages.x86_64-linux.windows-ci = winvm.lib.mkVM {
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      name = "windows-ci";
      cpus = 4;
      memoryMiB = 8192;
      diskGiB = 100;
      # isoSha256 = "<64 hexadecimal digits>";
      # provision = ./provision.ps1;
    };
  };
}
```

Run `nix run .#windows-ci -- up --password-file "$PASSWORD_FILE" --wait` from
that project. To use a local checkout as the input, set `inputs.winvm.url` to
`"path:/absolute/path/to/winvm"`.

With `--iso` and the default profile, `winvm` looks for
`Windows 11 Enterprise LTSC` and then the LTSC 2024 Evaluation image. Set
`imageName` to select a different WIM image by exact name. Set `isoSha256` to
require a local ISO and verify it against that digest. A pinned profile checks
the exact `imageName`. `localUser` selects the guest account name.
The optional `provision` script runs as SYSTEM during Windows Setup and is
part of the package. Keep secrets out of the script and the flake.

## Verify

```sh
nix flake check
package=$(nix build .#winvm --no-link --print-out-paths)
bash tests/windows-e2e.sh "$package/bin/winvm"
```

Run the Windows test on a KVM host with `jq`. It uses the managed evaluation
ISO by default. To test `--iso`, pass the ISO path as the second argument.
For a local evaluation ISO, pass `EnterpriseSEval` as the third argument.
The test installs on a fresh disk and checks the Windows edition, local
account, Secure Boot, and TPM 2.0. It then restarts with the install media
detached and verifies guest output and exit-code propagation.

## License

GNU Affero General Public License v3.0. [LICENSE](LICENSE)

# Use winvm from another flake

Export a package for your project's Windows VM. This `flake.nix` defines a
package named `windows-ci`. It installs an executable named `winvm` with your
project's VM settings. The winvm input uses your SSH access to the repository.

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    winvm.url = "git+ssh://git@github.com/hermetic-foundation/winvm?ref=main";
    winvm.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, winvm, ... }: {
    packages.x86_64-linux.windows-ci = winvm.lib.mkVM {
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      name = "windows-ci";
    };
  };
}
```

From your project, open a shell with the configured CLI. Create the private
password file and export `WINVM_PASSWORD_FILE` as shown in the
[first-run guide](README.md).

```sh
nix shell .#windows-ci
```

```sh
winvm up --wait
winvm status --json
winvm stop
```

You can also invoke a single command as `nix run .#windows-ci -- status --json`.
Commit your project's `flake.lock` so teammates and CI build the same profile.
Use `winvm run` to give each CI job its own VM. [Run a CI job](ci.md)

To test a local winvm checkout, replace the `winvm.url` value with
`"path:/absolute/path/to/winvm"`.

## `lib.mkVM` options

| Option | Default | Meaning |
| --- | --- | --- |
| `pkgs` | Required | Nixpkgs package set for `x86_64-linux`. |
| `name` | `"winvm"` | Profile name and default state directory name. Start with an ASCII letter or digit. Remaining characters can also include `_` and `-`. |
| `cpus` | `2` | Virtual CPU count. Integer of at least 2. |
| `memoryMiB` | `4096` | Guest memory in MiB. Integer of at least 4096. |
| `diskGiB` | `80` | Virtual disk capacity in GiB. Integer of at least 64. |
| `offline` | `false` | Set to `true` to run Windows without a network adapter. |
| `localUser` | `"winvm"` | Local Windows account name. Same characters as `name`, up to 20 characters. Choose a name Windows has not reserved. |
| `imageName` | `"Windows 11 Enterprise LTSC"` | Name of the x64 installation image inside the ISO. |
| `isoSha256` | `null` | Optional SHA-256 digest of a local ISO as 64 hexadecimal digits. |
| `provision` | `null` | Optional path to a PowerShell script, such as `./provision.ps1`. Windows Setup runs it as SYSTEM before the guest becomes ready. |

Nix copies the flake source and provisioning script into the Nix store. Keep
passwords and Windows ISOs outside the flake source. Supply them to `winvm` at
runtime. By default Windows obtains an IPv4 address and DNS settings from
QEMU and can initiate LAN and internet connections through the host using NAT.
Other LAN devices cannot initiate connections to the guest. To use networking
on an already running VM, stop it and start it with the updated package.

The instance records its profile, including the provisioning script and the
paths to QEMU and firmware. If those settings or paths change, choose a fresh
`WINVM_STATE_DIR` for the new profile. Use the original package to resume the
old instance.

## Choose installation media

With the defaults, the first `up` downloads and verifies the Microsoft
evaluation ISO. To use a local LTSC 2024 ISO on the first install, run
`winvm up --wait --iso /absolute/path/to/windows.iso`. With the default
profile, the installer looks for the commercial image first and accepts
`Windows 11 Enterprise LTSC 2024 Evaluation` as a fallback.

To pin your own media, set `isoSha256` to its digest and `imageName` to the
exact name on that ISO. Supply the file with `--iso`. A digest disables the
fallback. A custom image name also requires `--iso`, unless it is the name of
the managed evaluation image.

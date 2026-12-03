# winvm

Run PowerShell on Windows 11 Enterprise LTSC 2024 from an x86-64 Linux host.
`winvm` installs Windows unattended on QEMU/KVM with a local administrator
account. The VM starts headless and can connect to the LAN and internet
through the Linux host by default. You can run commands from your Linux shell
without signing in to Windows or creating a Microsoft account.

## Run a job in a fresh VM

```sh
nix run .#winvm -- run -- powershell.exe -NoProfile -Command '[Environment]::OSVersion.VersionString'
```

Each job gets a generated Windows password, one deadline, and automatic VM
cleanup. [Run Windows tests and collect artifacts in CI](docs/user/ci.md)

## Run Windows

[Install Windows and run your first PowerShell command](docs/user/README.md).
The guide starts with the packaged CLI, creates a private password file once,
and shows the output to expect. The first install downloads a 4.8 GiB
evaluation ISO by default.

Once the VM is installed, this is a complete session in the package shell.

```sh
winvm up --wait
winvm exec -- powershell.exe -NoProfile -NonInteractive -Command "Write-Output 'Hello from Windows'"
winvm stop
```

## Use winvm in your project

Add `winvm` as a flake input and export a package with your VM settings.

```nix
packages.x86_64-linux.windows-ci = winvm.lib.mkVM {
  pkgs = nixpkgs.legacyPackages.x86_64-linux;
  name = "windows-ci";
};
```

`nix shell .#windows-ci` gives your project the configured `winvm` command.
[Complete flake example and options](docs/user/flake.md)

- [Manage a VM, use a local ISO, and open the Windows console](docs/user/operate.md)
- [Troubleshoot startup, timeouts, and provisioning](docs/user/troubleshooting.md)

## Contribute

[Set up the development shell, run the checks, and test a Windows installation](docs/dev/README.md).

## License

[GNU Affero General Public License v3.0](LICENSE)

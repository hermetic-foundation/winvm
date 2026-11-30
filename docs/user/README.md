# Run your first Windows command

Use an x86-64 Linux host with Nix flakes enabled and read/write access to `/dev/kvm`.
Use your repository SSH access to load the packaged CLI.

```sh
nix shell 'git+ssh://git@github.com/hermetic-foundation/winvm?ref=main#winvm'
```

From an existing checkout, use `nix shell .#winvm` instead. Run the remaining
commands inside that shell.

1. Create the initial password for the Windows account named `winvm`. This
   snippet stores it in a private file and preserves it on later runs.
   If you already have a password file, export `WINVM_PASSWORD_FILE` with
   its path and skip the snippet.

   ```sh
   export WINVM_PASSWORD_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/winvm/password"
   (
     umask 077
     mkdir -p -- "${WINVM_PASSWORD_FILE%/*}" || exit 1
     if [ ! -e "$WINVM_PASSWORD_FILE" ]; then
       set -C
       IFS= read -r suffix < /proc/sys/kernel/random/uuid || exit 1
       printf 'Aa1!%s\n' "$suffix" > "$WINVM_PASSWORD_FILE"
     fi
   )
   ```

2. Start Windows. On the first install, the host downloads Microsoft's
   4.8 GiB en-US evaluation ISO and verifies its SHA-256 digest. The prompt
   returns when setup has finished and the guest can accept commands.
   [Microsoft's 90-day evaluation](https://www.microsoft.com/en-us/evalcenter/download-windows-11-enterprise)

   ```sh
   winvm up --wait
   ```

3. Run PowerShell inside Windows.

   ```sh
   winvm exec -- powershell.exe -NoProfile -NonInteractive -Command "Write-Output 'Hello from Windows'"
   ```

   Windows prints one line.

   ```text
   Hello from Windows
   ```

4. Shut down the VM.

   ```sh
   winvm stop
   ```

Next time, open the same package shell and run `winvm up --wait`. The VM
boots its existing disk and uses the local account created on the first run.
The SSH command above follows `main`. For an instance you plan to keep, pin
the package in your project's [flake lock](flake.md) before installing.

- [Manage a VM and its installation media](operate.md)
- [Run a Windows command in CI](ci.md)
- [Configure a downstream flake](flake.md)
- [Troubleshoot a VM](troubleshooting.md)

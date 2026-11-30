{
  description = "Unattended Windows VMs on QEMU/KVM";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      mkVM = import ./nix/mk-vm.nix;
      winvm = mkVM { inherit pkgs; };
    in
    {
      lib = { inherit mkVM; };
      packages.${system} = {
        inherit winvm;
        default = winvm;
      };
      checks.${system} = {
        winvm =
          pkgs.runCommandCC "winvm-check"
            {
              inherit (winvm.cli) src cargoDeps;
              nativeBuildInputs = with pkgs; [
                winvm
                jq
                cargo
                rustc
                rustPlatform.cargoSetupHook
              ];
            }
            ''
              winvm --state-dir "$TMPDIR/state" status --json |
                jq -e '.schemaVersion == 1 and .state == "stopped" and (.ready | not)'

              password="$TMPDIR/config/winvm/password"
              (umask 0200; winvm create-password-file "$password")
              test -s "$password"
              test "$(stat -c %a "$password")" = 600
              test "$(stat -c %a "$TMPDIR/config/winvm")" = 700
              cp "$password" "$TMPDIR/generated"
              winvm create-password-file "$password"
              cmp "$TMPDIR/generated" "$password"

              supplied="$TMPDIR/config/winvm/supplied"
              printf '  Synthetic password  \r\n' > "$TMPDIR/expected"
              winvm create-password-file --stdin "$supplied" < "$TMPDIR/expected"
              test "$(stat -c %a "$supplied")" = 600
              cmp "$TMPDIR/expected" "$supplied"
              if printf 'replacement\n' | winvm create-password-file --stdin "$supplied"; then
                exit 1
              fi
              cmp "$TMPDIR/expected" "$supplied"
              if printf 'two\nlines\n' | winvm create-password-file --stdin "$TMPDIR/invalid"; then
                exit 1
              fi
              test ! -e "$TMPDIR/invalid"

              unpackPhase
              cd "$sourceRoot"
              patchPhase
              WINVM_TEST_BINARY=${winvm}/bin/winvm cargo test --locked --offline --test password-file-tty
              touch "$out"
            '';
        installMedia =
          pkgs.runCommand "winvm-install-media-check"
            {
              nativeBuildInputs = with pkgs; [
                _7zz
                bash
                powershell
                wimlib
                xorriso
              ];
            }
            ''
              bash ${./tests}/media-smoke.sh ${winvm.installer}/prepare-media
              touch "$out"
            '';
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          cargo
          rustc
          rustfmt
          clippy
          nixfmt
          shellcheck
        ];
      };
      formatter.${system} = pkgs.nixfmt;
    };
}

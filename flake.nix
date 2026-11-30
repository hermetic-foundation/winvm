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
          pkgs.runCommand "winvm-check"
            {
              nativeBuildInputs = [
                winvm
                pkgs.jq
              ];
            }
            ''
              winvm --state-dir "$TMPDIR/state" status --json |
                jq -e '.schemaVersion == 1 and .state == "stopped" and (.ready | not)'
              touch "$out"
            '';
        installMedia =
          pkgs.runCommand "winvm-install-media-check"
            {
              nativeBuildInputs = with pkgs; [
                _7zz
                bash
                perl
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

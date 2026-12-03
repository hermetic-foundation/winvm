{
  pkgs,
  name ? "winvm",
  cpus ? 2,
  memoryMiB ? 4096,
  diskGiB ? 80,
  offline ? false,
  isoSha256 ? null,
  imageName ? "Windows 11 Enterprise LTSC",
  localUser ? "winvm",
  provision ? null,
}:
assert pkgs.stdenv.hostPlatform.system == "x86_64-linux";
assert builtins.match "[a-zA-Z0-9][a-zA-Z0-9_-]*" name != null;
assert builtins.isInt cpus && cpus >= 2;
assert builtins.isInt memoryMiB && memoryMiB >= 4096;
assert builtins.isInt diskGiB && diskGiB >= 64;
assert builtins.isBool offline;
assert isoSha256 == null || builtins.match "[0-9a-fA-F]{64}" isoSha256 != null;
assert builtins.match "[a-zA-Z0-9][a-zA-Z0-9_-]{0,19}" localUser != null;
let
  inherit (pkgs) lib;
  guestToolsIso = pkgs.callPackage ./guest-tools.nix { };
  profile = pkgs.writeText "winvm-${name}.json" (
    builtins.toJSON (
      {
        inherit
          name
          cpus
          memoryMiB
          diskGiB
          isoSha256
          imageName
          localUser
          ;
        provision = if provision == null then null else "${provision}";
        qemu = "${pkgs.qemu_kvm}/bin/qemu-system-x86_64";
        qemuImg = "${pkgs.qemu_kvm}/bin/qemu-img";
        swtpm = "${pkgs.swtpm}/bin/swtpm";
        inherit (pkgs.OVMFFull) firmware variablesMs;
        virtioIso = "${guestToolsIso}";
      }
      # Existing disks compare the saved profile byte for byte.
      // lib.optionalAttrs offline { inherit offline; }
    )
  );
  cli = pkgs.rustPlatform.buildRustPackage {
    pname = "winvm-cli";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../src
        ../tests/job-lifecycle.rs
        ../tests/password-file-tty.rs
        ../tests/support
      ];
    };
    cargoLock.lockFile = ../Cargo.lock;
  };
  media = pkgs.rustPlatform.buildRustPackage {
    pname = "winvm-media";
    version = "0.1.0";
    src = lib.fileset.toSource {
      root = ../media;
      fileset = lib.fileset.unions [
        ../media/Cargo.toml
        ../media/Cargo.lock
        ../media/src
      ];
    };
    cargoLock.lockFile = ../media/Cargo.lock;
  };
  installer =
    pkgs.runCommand "winvm-installer"
      {
        nativeBuildInputs = [
          pkgs.bash
          pkgs.makeWrapper
        ];
      }
      ''
        mkdir -p "$out"
        cp -r ${../installer}/. "$out/"
        cp ${media}/bin/winvm-media "$out/"
        patchShebangs "$out"
        wrapProgram "$out/prepare-media" --prefix PATH : ${
          lib.makeBinPath [
            pkgs._7zz
            pkgs.coreutils
            pkgs.diffutils
            pkgs.wimlib
            pkgs.xorriso
          ]
        }
        wrapProgram "$out/fetch-evaluation-iso" \
          --set-default CURL_CA_BUNDLE ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt \
          --prefix PATH : ${
            lib.makeBinPath [
              pkgs.coreutils
              pkgs.curl
              pkgs.util-linux
            ]
          }
      '';
in
pkgs.runCommand name
  {
    nativeBuildInputs = [ pkgs.makeWrapper ];
    meta.mainProgram = "winvm";
    passthru = {
      inherit
        profile
        installer
        guestToolsIso
        cli
        ;
    };
  }
  ''
    mkdir -p "$out/bin"
    makeWrapper ${cli}/bin/winvm "$out/bin/winvm" \
      --set WINVM_PROFILE ${profile} \
      --set WINVM_PREPARE_MEDIA ${installer}/prepare-media \
      --set WINVM_FETCH_EVALUATION_ISO ${installer}/fetch-evaluation-iso \
      --set WINVM_VNCVIEWER ${pkgs.tigervnc}/bin/vncviewer \
      --prefix PATH : ${lib.makeBinPath [ pkgs.coreutils ]}
  ''

{
  runCommand,
  fetchurl,
  _7zz,
  xorriso,
}:
let
  virtioDrivers = fetchurl {
    url = "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-gt-x64.msi";
    hash = "sha256-T0OIRop6xShr0fGSTvAucoGmCmADkKfPz9VYCe/AiJ8=";
  };
  guestAgent = fetchurl {
    url = "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-qemu-ga/qemu-ga-win-110.2.3-2.el10/qemu-ga-x86_64.msi";
    hash = "sha256-Gdz4q8MPcMLrbocoJgH9BHbk4LGZNvY9nIC+MNsHlu0=";
  };
in
runCommand "winvm-guest-tools.iso"
  {
    nativeBuildInputs = [
      _7zz
      xorriso
    ];
  }
  ''
    driverDir=media/vioserial/w11/amd64
    mkdir -p "$driverDir" media/guest-agent
    7zz e -y -bd -oextracted ${virtioDrivers} 'FILE_vioser_w11_amd64.*'
    for extension in inf cat sys; do
      cp "extracted/FILE_vioser_w11_amd64.$extension" "$driverDir/vioser.$extension"
    done
    cp ${guestAgent} media/guest-agent/qemu-ga-x86_64.msi
    xorriso -as mkisofs -quiet -J -r -V WINVM_TOOLS -o "$out" media
  ''

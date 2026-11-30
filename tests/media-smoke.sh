#!/usr/bin/env bash
set -euo pipefail
umask 077
export LC_ALL=C.UTF-8
builder=${1:?pass the packaged prepare-media path}
assets=$(dirname -- "$builder")
tests=$(dirname -- "${BASH_SOURCE[0]}")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/tree/efi/microsoft/boot" "$work/tree/boot" "$work/tree/sources" "$work/root" "$work/output" "$work/unpacked"
printf 'synthetic image fixture\n' >"$work/root/fixture.txt"
printf '%s\n' 'Synthetic & < > " quote apostrophe '\'' café 密码' >"$work/password"
printf '%s\n' 'Write-Output "synthetic provisioning"' >"$work/provision.ps1"
image_name='Windows 11 Enterprise LTSC 2024 & fixture'
wimlib-imagex capture "$work/root" "$work/tree/sources/install.wim" "$image_name" --compress=none --no-acls --image-property WINDOWS/ARCH=9 >"$work/wim.log" 2>&1
perl -e '
    my $dir = $ARGV[0];
    for my $variant ("", "_noprompt") {
        my $data = "\0" x 1474560;
        substr($data, 0, 11) = "\xeb\x3c\x90MSDOS5.0";
        substr($data, 11, 2) = pack("v", 512);
        substr($data, 19, 2) = pack("v", 2880);
        substr($data, 510, 2) = "\x55\xaa";
        substr($data, 512, length($variant) + 10) = "fixtureEFI" . $variant;
        open my $f, ">:raw", "$dir/efi/microsoft/boot/efisys$variant.bin" or die;
        print {$f} $data;
    }
    open my $bios, ">:raw", "$dir/boot/etfsboot.com" or die;
    print {$bios} "\0" x 4096;
' "$work/tree"
xorriso -as mkisofs -quiet -iso-level 3 -J -R -V SYNTHETIC \
    -b boot/etfsboot.com -no-emul-boot -boot-load-size 8 -eltorito-alt-boot \
    -e efi/microsoft/boot/efisys.bin -no-emul-boot -boot-load-size 1 \
    -o "$work/source.iso" "$work/tree" >"$work/iso.log" 2>&1
source_hash=$(sha256sum "$work/source.iso")
provision_hash=$(sha256sum "$work/provision.ps1")
WINVM_EXPECTED_ISO_SHA256=${source_hash%% *} \
    WINVM_EXPECTED_PROVISION_SHA256=${provision_hash%% *} \
    "$builder" "$work/source.iso" "$work/output" 'win&vm' "$work/password" "$image_name" "$work/provision.ps1" >"$work/stdout" 2>"$work/stderr"
[[ $(sha256sum "$work/source.iso") = "$source_hash" ]]
[[ ! -s $work/stdout ]]
[[ $(stat -c '%a' "$work/output/answer.iso") = 600 ]]
[[ $(stat -c '%a' "$work/output/setup.iso") = 600 ]]
[[ ! -e $work/output/.prepare-media.lock ]]
7zz x -y -o"$work/unpacked" -- "$work/output/answer.iso" >"$work/extract.log"
cmp "$assets/bootstrap.ps1" "$work/unpacked/bootstrap.ps1"
cmp "$assets/run-provision.ps1" "$work/unpacked/run-provision.ps1"
cmp "$work/provision.ps1" "$work/unpacked/provision.ps1"
xorriso -indev "$work/output/answer.iso" -pvd_info >"$work/pvd" 2>&1
perl -0777 -e 'die "answer volume label failed\n" unless <> =~ /Volume [Ii]d\s*:\s*\x27WINVM\x27/;' "$work/pvd"
perl -e '
    use strict; use warnings;
    sub slurp { open my $f, "<:raw", $_[0] or die; local $/; return <$f>; }
    my ($original, $patched, $replacement) = map { slurp($_) } @ARGV;
    my $boot = substr($original, 17 * 2048, 2048);
    my $catalog = unpack("V", substr($boot, 71, 4)) * 2048;
    my $efi = unpack("V", substr($original, $catalog + 96 + 8, 4)) * 2048;
    die "EFI-only patch failed\n" unless $efi > 0 && substr($patched, $efi, length($replacement)) eq $replacement;
    substr($original, $efi, length($replacement)) = $replacement;
    die "bytes outside EFI boot image changed\n" unless $original eq $patched;
' "$work/source.iso" "$work/output/setup.iso" "$work/tree/efi/microsoft/boot/efisys_noprompt.bin"

expect_failure() {
    local label=$1
    shift
    if "$@" >"$work/failure.out" 2>"$work/failure.err"; then
        printf 'test-media: expected rejection: %s\n' "$label" >&2
        exit 1
    fi
}
expect_failure 'existing outputs' "$builder" "$work/source.iso" "$work/output" winvm "$work/password" "$image_name"
mkdir "$work/rejected"
expect_failure 'wrong ISO digest' env WINVM_EXPECTED_ISO_SHA256="$(printf '%064d' 0)" \
    "$builder" "$work/source.iso" "$work/rejected" winvm "$work/password" "$image_name"
grep -q 'Windows ISO SHA-256 does not match' "$work/failure.err"
[[ ! -e $work/rejected/setup.iso && ! -e $work/rejected/answer.iso ]]
expect_failure 'wrong provisioning script digest' env WINVM_EXPECTED_PROVISION_SHA256="$(printf '%064d' 0)" \
    "$builder" "$work/source.iso" "$work/rejected" winvm "$work/password" "$image_name" "$work/provision.ps1"
grep -q 'provisioning script SHA-256 does not match' "$work/failure.err"
[[ ! -e $work/rejected/setup.iso && ! -e $work/rejected/answer.iso ]]
expect_failure 'unknown image' "$builder" "$work/source.iso" "$work/rejected" winvm "$work/password" 'wrong edition'
[[ ! -e $work/rejected/setup.iso && ! -e $work/rejected/answer.iso && ! -e $work/rejected/.prepare-media.lock ]]
printf 'line one\nline two\n' >"$work/multiline"
expect_failure 'multiline password' "$builder" "$work/source.iso" "$work/rejected" winvm "$work/multiline" "$image_name"
chmod 644 "$work/password"
expect_failure 'public password' "$builder" "$work/source.iso" "$work/rejected" winvm "$work/password" "$image_name"
chmod 600 "$work/password"
chmod 755 "$work/rejected"
expect_failure 'public output' "$builder" "$work/source.iso" "$work/rejected" winvm "$work/password" "$image_name"
chmod 700 "$work/rejected"
expect_failure 'invalid account' "$builder" "$work/source.iso" "$work/rejected" 'bad/name' "$work/password" "$image_name"
expect_failure 'reserved account' "$builder" "$work/source.iso" "$work/rejected" None "$work/password" "$image_name"

cp "$work/source.iso" "$work/bad-catalog.iso"
perl -e 'open my $f, "+<:raw", $ARGV[0] or die; seek($f, 17 * 2048 + 71, 0) or die; read($f, my $lba, 4) == 4 or die; seek($f, unpack("V", $lba) * 2048 + 28, 0) or die; print {$f} "\0\0";' "$work/bad-catalog.iso"
bad_hash=$(sha256sum "$work/bad-catalog.iso")
expect_failure 'catalog checksum' perl "$assets/patch-efi.pl" "$work/bad-catalog.iso" "$work/tree/efi/microsoft/boot/efisys.bin" "$work/tree/efi/microsoft/boot/efisys_noprompt.bin"
[[ $(sha256sum "$work/bad-catalog.iso") = "$bad_hash" ]]
expect_failure 'catalog rejection through CLI' "$builder" "$work/bad-catalog.iso" "$work/rejected" winvm "$work/password" "$image_name"
[[ ! -e $work/rejected/setup.iso && ! -e $work/rejected/answer.iso ]]

mkdir "$work/minimal"
"$builder" "$work/source.iso" "$work/minimal" 'win&vm' "$work/password" 'absent preferred image' '' "$image_name" >"$work/stdout" 2>"$work/stderr"
7zz x -so -- "$work/minimal/answer.iso" Autounattend.xml >"$work/minimal-answer.xml"
cmp "$work/unpacked/Autounattend.xml" "$work/minimal-answer.xml"
7zz l -slt -ba -- "$work/minimal/answer.iso" >"$work/minimal-list"
if perl -0777 -e 'exit(<> =~ /^Path = (?:provision|run-provision)\.ps1$/m ? 0 : 1)' "$work/minimal-list"; then
    printf 'test-media: unexpected optional provision assets\n' >&2
    exit 1
fi

export POWERSHELL_TELEMETRY_OPTOUT=1
export XDG_CACHE_HOME="$work/cache"
pwsh -NoLogo -NoProfile -NonInteractive -File "$tests/media-answer.ps1" -XmlPath "$work/unpacked/Autounattend.xml" -PasswordPath "$work/password" -Account 'win&vm' -ImageName "$image_name"
cp "$assets/run-provision.ps1" "$work/run-provision.ps1"
pwsh -NoLogo -NoProfile -NonInteractive -File "$work/run-provision.ps1" >"$work/provision.log"
for failure in 'throw "synthetic failure"' 'Write-Error "synthetic failure"' 'exit 23' 'bash -c "exit 7"'; do
    printf '%s\n' "$failure" >"$work/provision.ps1"
    expect_failure 'provision error propagation' pwsh -NoLogo -NoProfile -NonInteractive -File "$work/run-provision.ps1"
done
printf 'test-media: synthetic media checks passed\n'

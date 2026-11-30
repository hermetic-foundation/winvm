use strict;
use warnings;
use Fcntl qw(SEEK_SET);

my ($iso_path, $original_path, $replacement_path) = @ARGV;
die "prepare-media: internal EFI patch argument error\n" unless @ARGV == 3;
sub read_file {
    my ($path) = @_;
    open my $input, '<:raw', $path or die "prepare-media: cannot read EFI image\n";
    my $size = -s $input;
    die "prepare-media: EFI image size is invalid\n" unless $size >= 512 && $size <= 32 * 1024 * 1024 && $size % 512 == 0;
    local $/;
    my $data = <$input>;
    die "prepare-media: truncated EFI image\n" unless length($data) == $size;
    die "prepare-media: EFI image lacks a FAT boot signature\n" unless substr($data, 510, 2) eq "\x55\xaa";
    my $sector_size = unpack('v', substr($data, 11, 2));
    my $sectors = unpack('v', substr($data, 19, 2)) || unpack('V', substr($data, 32, 4));
    die "prepare-media: EFI FAT image has inconsistent bounds\n" unless $sector_size == 512 && $sectors * $sector_size == $size;
    return $data;
}
my $original = read_file($original_path);
my $replacement = read_file($replacement_path);
die "prepare-media: efisys.bin and efisys_noprompt.bin must have identical sizes\n" unless length($original) == length($replacement);
open my $iso, '+<:raw', $iso_path or die "prepare-media: cannot open staged ISO for EFI patch\n";
my $iso_size = -s $iso;
sub read_at {
    my ($offset, $length) = @_;
    die "prepare-media: El Torito read outside ISO bounds\n" unless $offset >= 0 && $length >= 0 && $offset + $length <= $iso_size;
    seek($iso, $offset, SEEK_SET) or die "prepare-media: ISO seek failed\n";
    my $data = '';
    while (length($data) < $length) {
        my $count = read($iso, my $part, $length - length($data));
        die "prepare-media: truncated ISO structure\n" unless defined($count) && $count > 0;
        $data .= $part;
    }
    return $data;
}

# UDF-only Windows media still carry the El Torito CD001 boot record.
my @catalogs;
my $descriptor_end = 16 * 2048;
for my $sector (16 .. 255) {
    last if ($sector + 1) * 2048 > $iso_size;
    my $descriptor = read_at($sector * 2048, 2048);
    my $identifier = substr($descriptor, 1, 5);
    $descriptor_end = ($sector + 1) * 2048 if $identifier =~ /\A(?:CD001|BEA01|NSR02|NSR03|TEA01|BOOT2)\z/;
    next unless $identifier eq 'CD001';
    die "prepare-media: unsupported ISO volume descriptor version\n" unless ord(substr($descriptor, 6, 1)) == 1;
    my $type = ord(substr($descriptor, 0, 1));
    last if $type == 255;
    next unless $type == 0;
    my $system = substr($descriptor, 7, 32);
    $system =~ s/[\x00 ]+\z//;
    next unless $system eq 'EL TORITO SPECIFICATION';
    push @catalogs, unpack('V', substr($descriptor, 71, 4));
}
die "prepare-media: ISO must have exactly one El Torito boot catalog\n" unless @catalogs == 1;
my $catalog_offset = $catalogs[0] * 2048;
die "prepare-media: El Torito catalog overlaps volume descriptors\n" unless $catalog_offset >= $descriptor_end;
my $validation = read_at($catalog_offset, 32);
my $checksum = 0;
$checksum += $_ for unpack('v16', $validation);
die "prepare-media: invalid El Torito validation entry or checksum\n"
    unless ord(substr($validation, 0, 1)) == 1 && substr($validation, 2, 2) eq "\0\0" &&
           substr($validation, 30, 2) eq "\x55\xaa" && ($checksum & 0xffff) == 0;
my @boot_entries;
my @efi_entries;
sub boot_entry {
    my ($position, $platform) = @_;
    my $entry = read_at($catalog_offset + $position, 32);
    my $indicator = ord(substr($entry, 0, 1));
    die "prepare-media: unsupported El Torito boot entry\n" unless $indicator == 0 || $indicator == 0x88;
    return if $indicator == 0;
    my $media_type = ord(substr($entry, 1, 1));
    my $load_count = unpack('v', substr($entry, 6, 2));
    my $offset = unpack('V', substr($entry, 8, 4)) * 2048;
    die "prepare-media: El Torito boot image is out of bounds\n"
        unless $offset >= $descriptor_end && $offset < $iso_size && $offset + $load_count * 512 <= $iso_size;
    push @boot_entries, { offset => $offset, length => $load_count * 512, platform => $platform };
    if ($platform == 0xef) {
        die "prepare-media: EFI boot entry must use no emulation and a bounded load size\n"
            unless $media_type == 0 && $load_count > 0 && $load_count * 512 <= length($original);
        die "prepare-media: EFI boot entry has unsupported selection criteria\n"
            unless substr($entry, 12, 20) eq "\0" x 20;
        push @efi_entries, $offset;
    }
}
boot_entry(32, ord(substr($validation, 1, 1)));
my $cursor = 64;
my $more_sections = 0;
while (1) {
    die "prepare-media: El Torito catalog is too large\n" if $cursor >= 65536;
    my $header = read_at($catalog_offset + $cursor, 32);
    if ($header eq "\0" x 32) {
        die "prepare-media: missing final El Torito section\n" if $more_sections;
        last;
    }
    my $indicator = ord(substr($header, 0, 1));
    die "prepare-media: invalid El Torito section header\n" unless $indicator == 0x90 || $indicator == 0x91;
    my $platform = ord(substr($header, 1, 1));
    my $count = unpack('v', substr($header, 2, 2));
    die "prepare-media: invalid El Torito section length\n" unless $count > 0 && $cursor + ($count + 1) * 32 <= 65536;
    $cursor += 32;
    for (1 .. $count) {
        boot_entry($cursor, $platform);
        $cursor += 32;
    }
    last if $indicator == 0x91;
    $more_sections = 1;
}
die "prepare-media: expected exactly one bootable x64 EFI catalog entry\n" unless @efi_entries == 1;
my $efi_offset = $efi_entries[0];
my $efi_length = length($original);
die "prepare-media: EFI image extends beyond ISO\n" unless $efi_offset + $efi_length <= $iso_size;
my $catalog_end = $catalog_offset + int(($cursor + 2047) / 2048) * 2048;
die "prepare-media: EFI image overlaps boot catalog\n" if $efi_offset < $catalog_end && $efi_offset + $efi_length > $catalog_offset;
for my $entry (@boot_entries) {
    next if $entry->{platform} == 0xef;
    die "prepare-media: EFI image overlaps another boot image\n"
        if $entry->{offset} < $efi_offset + $efi_length && $entry->{offset} + $entry->{length} > $efi_offset;
}
my $active = read_at($efi_offset, $efi_length);
die "prepare-media: catalog EFI extent does not match extracted efisys.bin\n" unless $active eq $original || $active eq $replacement;
seek($iso, $efi_offset, SEEK_SET) or die "prepare-media: EFI patch seek failed\n";
print {$iso} $replacement or die "prepare-media: EFI patch write failed\n";
die "prepare-media: EFI patch changed ISO length\n" unless -s $iso == $iso_size;
die "prepare-media: EFI patch verification failed\n" unless read_at($efi_offset, $efi_length) eq $replacement;
close $iso or die "prepare-media: could not finish EFI patch\n";
print STDERR "prepare-media: verified and replaced El Torito EFI image\n";

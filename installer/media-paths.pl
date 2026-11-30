use strict;
use warnings;

open my $listing, '<:raw', $ARGV[0] or die "prepare-media: cannot read ISO listing\n";
local $/;
my $text = <$listing>;
$text =~ s/\r\n/\n/g;
my %paths;
for my $record (split /\n\n+/, $text) {
    my ($path) = $record =~ /^Path = (.+)$/m;
    next unless defined $path;
    my $normalized = lc $path;
    $normalized =~ tr{\\}{/};
    next unless $normalized =~ m{\A(?:efi/microsoft/boot/efisys(?:_noprompt)?\.bin|sources/install\.(?:wim|esd))\z};
    die "prepare-media: duplicate required asset in ISO\n" if exists $paths{$normalized};
    die "prepare-media: required ISO asset is not a regular nonempty file\n"
        unless $record =~ /^Size = [1-9][0-9]*$/m && $record !~ /^Folder = \+$/m;
    $paths{$normalized} = $path;
}
my @wanted = ('efi/microsoft/boot/efisys.bin', 'efi/microsoft/boot/efisys_noprompt.bin');
my @wim = grep { exists $paths{$_} } ('sources/install.wim', 'sources/install.esd');
die "prepare-media: need exactly one sources/install.wim or install.esd (split WIMs are unsupported)\n" unless @wim == 1;
push @wanted, @wim;
for my $key (@wanted) {
    die "prepare-media: source ISO is missing $key\n" unless exists $paths{$key};
    print $paths{$key}, "\0";
}

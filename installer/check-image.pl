use strict;
use warnings;
use Encode qw(decode encode FB_CROAK);

open my $input, '<:raw', $ARGV[0] or die "prepare-media: cannot read WIM metadata\n";
local $/;
my $raw = <$input>;
my ($xml, $expected, $alternate);
eval {
    $xml = decode($raw =~ /^\xff\xfe/ ? 'UTF-16' : 'UTF-8', $raw, FB_CROAK);
    $expected = decode('UTF-8', $ARGV[1], FB_CROAK);
    $alternate = decode('UTF-8', $ARGV[2] // '', FB_CROAK);
    1;
} or die "prepare-media: invalid Unicode in image metadata or expected name\n";
die "prepare-media: unsupported WIM XML declarations\n" if $xml =~ /<!/;
sub unescape {
    my ($value) = @_;
    my %entities = (amp => '&', lt => '<', gt => '>', quot => '"', apos => "'");
    $value =~ s{&(#x[0-9a-fA-F]+|#[0-9]+|amp|lt|gt|quot|apos);}{
        substr($1, 0, 2) eq '#x' ? chr(hex(substr($1, 2))) :
        substr($1, 0, 1) eq '#' ? chr(substr($1, 1)) : $entities{$1}
    }ge;
    return $value;
}
my @matches;
my @alternate_matches;
while ($xml =~ m{<IMAGE\s+INDEX="[0-9]+">(.*?)</IMAGE>}sg) {
    my $image = $1;
    my ($name) = $image =~ m{<NAME>([^<]*)</NAME>};
    next unless defined $name;
    $name = unescape($name);
    if ($name eq $expected) {
        push @matches, $image;
    } elsif ($alternate ne '' && $name eq $alternate) {
        push @alternate_matches, $image;
    }
}
if (!@matches && @alternate_matches) {
    @matches = @alternate_matches;
    $expected = $alternate;
}
die "prepare-media: expected image name must match exactly one installation image\n" unless @matches == 1;
die "prepare-media: selected installation image is not x64 (WINDOWS/ARCH must be 9)\n"
    unless $matches[0] =~ m{<WINDOWS>.*?<ARCH>9</ARCH>.*?</WINDOWS>}s;
binmode STDOUT, ':raw';
print encode('UTF-8', $expected);

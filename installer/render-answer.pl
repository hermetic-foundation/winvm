use strict;
use warnings;
use Encode qw(decode encode FB_CROAK);

my ($template_path, $account_raw, $password_path, $image_raw) = @ARGV;
my ($account, $password, $image);
open my $secret, '<:raw', $password_path or die "prepare-media: cannot read password file\n";
my $secret_bytes;
{
    local $/;
    $secret_bytes = <$secret>;
}
close $secret;
eval {
    $password = decode('UTF-8', $secret_bytes, FB_CROAK);
    $account = decode('UTF-8', $account_raw, FB_CROAK);
    $image = decode('UTF-8', $image_raw, FB_CROAK);
    1;
} or die "prepare-media: account, password, and image name must be valid UTF-8\n";
$password =~ s/\r?\n\z//;
die "prepare-media: password file must contain one nonempty UTF-8 line\n" if $password eq '' || $password =~ /[\r\n]/;
for my $value ($account, $password, $image) {
    die "prepare-media: input contains a character forbidden in XML 1.0\n" if $value =~ /[^\x{9}\x{a}\x{d}\x{20}-\x{d7ff}\x{e000}-\x{fffd}\x{10000}-\x{10ffff}]/;
}
die "prepare-media: invalid local account name (1-20 characters, Windows account-name rules)\n"
    if $account eq '' || length(encode('UTF-16LE', $account)) > 40 ||
       $account =~ /[\x00-\x1f"\/\\\[\]:;|=,+*?<>\@]/ || $account =~ /[ .]\z/ ||
       $account =~ /\A(?:Administrator|Guest|DefaultAccount|WDAGUtilityAccount|SYSTEM|NONE)\z/i;
die "prepare-media: expected image name must be nonempty and single-line\n" if $image eq '' || $image =~ /[\r\n]/;
sub escape_xml {
    my ($value) = @_;
    $value =~ s/&/&amp;/g;
    $value =~ s/</&lt;/g;
    $value =~ s/>/&gt;/g;
    $value =~ s/"/&quot;/g;
    $value =~ s/'/&apos;/g;
    return $value;
}
my %values = (ACCOUNT => escape_xml($account), PASSWORD => escape_xml($password), IMAGE => escape_xml($image));
open my $template, '<:raw', $template_path or die "prepare-media: cannot read answer template\n";
local $/;
my $xml = <$template>;
$xml =~ s/\@\@(ACCOUNT|PASSWORD|IMAGE)\@\@/encode('UTF-8', $values{$1})/ge;
binmode STDOUT, ':raw';
print $xml or die "prepare-media: cannot write answer file\n";

#!/usr/bin/perl
# USB file and folder transfers. Ubuntu supplies the scoped address and session.
use strict;
use warnings;
use Cwd qw(abs_path);
use Digest::SHA;
use Encode qw(encode_utf8 decode FB_CROAK LEAVE_SRC);
use Fcntl qw(:DEFAULT :mode O_NOFOLLOW);
use File::Basename qw(basename);
use File::Path qw(remove_tree);
use File::Temp qw(tempdir);
use IO::Handle;
use JSON::PP qw(decode_json);
use Socket qw(AF_INET6 SOCK_STREAM SOL_SOCKET SO_REUSEADDR AI_NUMERICHOST getaddrinfo);
use Time::HiRes qw(stat lstat);

# Match the transfer limits and units in usb-text.py.
use constant {
    GIB => 1024 ** 3,
    CHUNK => 256 * 1024,
    SYNC_INTERVAL => 64 * 1024 ** 2,
    RESERVE => 64 * 1024 ** 2,
    MAX_NAME_BYTES => 255,
    MAX_SUFFIX_BYTES => 64,
    MAX_ITEMS => 1_000_000,
};

my ($addr, $port, $id, $mode, $limit, $wait) = @ARGV;
die "Use the command printed on Ubuntu.\n" unless @ARGV == 6 &&
    $addr =~ /\A(?:fe[89ab][0-9a-f]:[0-9a-f:]+|::1)%[a-z0-9_.-]+\z/i &&
    $port =~ /\A[0-9]+\z/ && $port > 0 && $port <= 65535 &&
    $limit =~ /\A[0-9]+\z/ && $wait =~ /\A[1-9][0-9]*\z/ &&
    $id =~ /\A[0-9a-f]{32}\z/ && $mode =~ /\A(send|receive|roundtrip)\z/;
my $downloads = "$ENV{HOME}/Downloads";
my ($peer, $stage);
umask 0077;
STDOUT->autoflush(1);
$SIG{PIPE} = "IGNORE";
$SIG{ALRM} = sub { die "USB timeout\n" };
$SIG{INT} = $SIG{HUP} = $SIG{TERM} = sub { die "Transfer cancelled.\n" };
END {
    alarm 0;
    remove_tree($stage) if defined $stage && -d $stage;
}

sub choose_paths {
    my $script = <<'JXA';
ObjC.import('AppKit');
$.NSApplication.sharedApplication.activateIgnoringOtherApps(true);
var panel = $.NSOpenPanel.openPanel;
panel.canChooseFiles = true;
panel.canChooseDirectories = true;
panel.allowsMultipleSelection = true;
panel.resolvesAliases = false;
panel.message = 'Choose files and folders to send to Ubuntu, including their hidden contents.';
panel.prompt = 'Send';
var selected = [];
if (panel.runModal == $.NSModalResponseOK) {
    var urls = panel.URLs;
    for (var i = 0; i < urls.count; ++i)
        selected.push(ObjC.unwrap(urls.objectAtIndex(i).path));
}
JSON.stringify(selected);
JXA
    open(my $picker, "-|", "osascript", "-l", "JavaScript", "-e", $script) or die $!;
    local $/;
    my $selection = <$picker>;
    close $picker or die "Could not open the file picker.\n";
    my $paths = decode_json($selection);
    die "No files or folders selected.\n" unless @$paths;
    return map { encode_utf8($_) } @$paths;
}

sub identity {
    my @s = @_;
    die "Source no longer available.\n" unless @s;
    return join(":", @s[0, 1, 2, 7, 9, 10]);
}

# Match usb-text.py. Keep space separators, including nonbreaking spaces,
# but replace control, format, line and paragraph characters in local names.
my $unsafe_char = qr/[\\:\p{C}\p{Zl}\p{Zp}]/;

sub check_name {
    my ($name) = @_;
    die "Invalid item name.\n" if $name eq "" || $name eq "." || $name eq ".." ||
        $name =~ m{/} || length($name) > MAX_NAME_BYTES;
    my $unicode = decode("UTF-8", $name, FB_CROAK | LEAVE_SRC);
    die "Invalid character in filename.\n" if $unicode =~ $unsafe_char;
}

# macOS can represent a name that needs more than 255 UTF-8 bytes on
# Ubuntu. Keep complete characters and reserve room for collision numbers.
sub copy_name {
    my ($raw, $label) = @_;
    my $name = decode("UTF-8", $raw, FB_CROAK | LEAVE_SRC);
    $name =~ s/$unsafe_char/_/g;
    return encode_utf8($name) if !$label && length(encode_utf8($name)) <= MAX_NAME_BYTES;
    my ($stem, $suffix) = $name =~ /^([^.]+)(.*)$/s;
    ($stem, $suffix) = ($name, "") unless defined $stem;
    if (length(encode_utf8($suffix)) > MAX_SUFFIX_BYTES) {
        ($stem, $suffix) = $name =~ /^(.*)(\.[^.]*)$/s;
        ($stem, $suffix) = ($name, "") if length(encode_utf8($suffix)) > MAX_SUFFIX_BYTES;
    }
    chop $stem while length(encode_utf8($stem.$label.$suffix)) > MAX_NAME_BYTES;
    return encode_utf8($stem.$label.$suffix);
}

sub scan {
    my @todo = reverse map { [$_, 0] } @_;
    my (@entries, %roots);
    my $total = 0;
    while (@todo) {
        my ($path, $parent) = @{pop @todo};
        $path =~ s{/+\z}{};
        die "Select a file or folder below the filesystem root.\n" unless length $path;
        my @s = lstat($path);
        die "Cannot inspect $path: $!\n" unless @s;
        my $kind = S_ISDIR($s[2]) ? "D" : S_ISREG($s[2]) ? "F" : "";
        die "Symbolic link or special file is unsupported: $path\n" unless $kind;
        if (!$parent) {
            # Resolve ancestor aliases once. Never follow a selected link.
            $path = abs_path($path) // die "Cannot resolve the selection: $!\n";
            die "Cannot transfer private pairing data.\n"
                if $path =~ m{/usb-direct-transfer/(?:data/)?pairing(?:/|\z)}i;
        } elsif ($kind eq "D" && $path =~ m{/usb-direct-transfer/(?:data/)?pairing\z}i) {
            warn "Skipped private pairing data.\n";
            next;
        }
        my $size = $kind eq "F" ? $s[7] : 0;
        die "File exceeds the ".($limit / GIB)." GiB limit: $path\n" if $size > $limit;
        my $base = basename($path);
        $base = "received$base" if !$parent && $base =~ /^\./;
        my $name = copy_name($base, "");
        if (!$parent) {
            my $n = 0;
            while ($roots{$name}) { $name = copy_name($base, "-".(++$n)); }
            $roots{$name} = 1;
        }
        check_name($name);
        die "Choose at most 1,000,000 items.\n" if @entries >= MAX_ITEMS;
        push @entries, [$path, $parent, $name, $kind, $size, identity(@s)];
        $total += $size;
        if ($kind eq "D") {
            opendir(my $dir, $path) or die "Cannot read $path: $!\n";
            my @names = sort grep { $_ ne "." && $_ ne ".." } readdir($dir);
            closedir($dir);
            push @todo, map { ["$path/$_", scalar @entries] } reverse @names;
        }
    }
    return (\@entries, $total);
}

# Read or write exact byte counts, never delimiter-scan file contents.
sub take {
    my ($in, $length) = @_;
    my $data = "";
    while (length($data) < $length) {
        alarm 45;
        my $n = sysread($in, $data, $length - length($data), length($data));
        die "Incomplete file or connection closed.\n" unless $n;
    }
    alarm 0;
    return $data;
}

sub put {
    my ($out, $data) = @_;
    for (my $pos = 0; $pos < length($data);) {
        alarm 45;
        my $n = syswrite($out, $data, length($data) - $pos, $pos) or die "Write failed: $!\n";
        $pos += $n;
    }
    alarm 0;
}

sub expect {
    my $line = "$_[0] $id\n";
    die "Unexpected or stale transfer.\n" unless take($peer, length($line)) eq $line;
}

sub copy_bytes {
    my ($in, $out, $left, $saving) = @_;
    my $sha = Digest::SHA->new(256);
    my $pending = 0;
    while ($left) {
        my $data = take($in, $left > CHUNK ? CHUNK : $left);
        put($out, $data);
        $sha->add($data);
        $left -= length($data);
        $pending += length($data);
        if ($saving && $pending >= SYNC_INTERVAL) {
            $out->sync or die "Disk sync failed: $!\n";
            $pending = 0;
        }
    }
    return $sha->digest;
}

sub send_tree {
    my ($entries, $total, $prefix, $expected) = @_;
    my $header = pack("a4NQ>", "UDT2", scalar @$entries, $total);
    my $tree = Digest::SHA->new(256)->add($header);
    print "Sending ".scalar(@$entries)." items ($total bytes) to Ubuntu.\n";
    put($peer, $header);
    expect("GET");
    for my $item (@$entries) {
        my ($rel, $parent, $name, $kind, $size, $before) = @$item;
        my $path = $prefix.$rel;
        my @s = lstat($path);
        die "Source changed: $path\n" if !@s || (defined $before && identity(@s) ne $before);
        my $record = pack("aNCQ>", $kind, $parent, length($name), $size).$name;
        put($peer, $record);
        $tree->add($record);
        next if $kind eq "D";
        sysopen(my $in, $path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or die "Cannot read $path: $!\n";
        my @opened = stat($in);
        die "Source changed: $path\n" unless S_ISREG($opened[2]) && $opened[7] == $size &&
            identity(@opened) eq identity(@s);
        my $hash = copy_bytes($in, $peer, $size, 0);
        die "Source changed: $path\n" unless identity(stat($in)) eq identity(@s) &&
            identity(lstat($path)) eq identity(@s);
        close $in;
        put($peer, $hash);
        $tree->add($hash);
    }
    my $digest = $tree->digest;
    die "Return copy changed.\n" if defined $expected && $digest ne $expected;
    put($peer, $digest."END $id\n");
    expect("SAVED");
    print "Ubuntu verified and saved the selection.\n";
}

sub receive_tree {
    my $header = take($peer, 16);
    my ($magic, $count, $total) = unpack("a4NQ>", $header);
    die "Invalid selection.\n" unless $magic eq "UDT2" && $count && $count <= MAX_ITEMS;
    open(my $df, "-|", "df", "-Pk", $downloads) or die $!;
    my @lines = <$df>;
    close $df or die "Unable to check Downloads space.\n";
    my $free = (split " ", $lines[-1])[3];
    die "Not enough free space in Downloads.\n" unless defined $free && $free =~ /^\d+$/ &&
        $free * 1024 >= $total + RESERVE;
    $stage = tempdir(".usb-incoming-XXXXXXXX", DIR => $downloads, CLEANUP => 0);
    my $tree = Digest::SHA->new(256)->add($header);
    my @dirs = ("");
    my @entries;
    my $done = 0;
    print "Receiving $count items ($total bytes).\n";
    put($peer, "GET $id\n");
    for my $i (1..$count) {
        my $record = take($peer, 14);
        my ($kind, $parent, $len, $size) = unpack("aNCQ>", $record);
        die "Invalid file or folder record.\n" unless $parent < $i && defined $dirs[$parent] &&
            $len && ($kind eq "F" || ($kind eq "D" && !$size)) &&
            $size <= $limit && $size <= $total - $done;
        my $name = take($peer, $len);
        check_name($name);
        $tree->add($record, $name);
        my $rel = $dirs[$parent].$name;
        my $path = "$stage/$rel";
        if ($kind eq "D") {
            mkdir($path, 0700) or die "Cannot create $rel: $!\n";
            $dirs[$i] = "$rel/";
        } else {
            sysopen(my $out, $path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW, 0600)
                or die "Cannot create $rel: $!\n";
            my $hash = copy_bytes($peer, $out, $size, 1);
            die "Checksum mismatch for $rel.\n" unless take($peer, 32) eq $hash;
            $out->sync or die "Disk sync failed: $!\n";
            close $out or die "Disk write failed: $!\n";
            $tree->add($hash);
            $done += $size;
        }
        push @entries, [$rel, $parent, $name, $kind, $size] if $mode eq "roundtrip" || $count == 1;
    }
    my $digest = $tree->digest;
    die "Selection checksum mismatch.\n" unless $done == $total && take($peer, 32) eq $digest;
    expect("END");
    my $dest = tempdir("USB-XXXXXXXX", DIR => $downloads, CLEANUP => 0);
    unless (rename($stage, $dest)) { rmdir $dest; die "Could not publish the selection.\n"; }
    undef $stage;
    print "Verified on Mac. Saved $dest\n";
    put($peer, "SAVED $id\n");
    send_tree(\@entries, $total, "$dest/", $digest) if $mode eq "roundtrip";
    system("open", "-R", $count == 1 ? "$dest/".$entries[0][0] : $dest);
}

my ($entries, $total);
if ($mode eq "receive") {
    my @paths = choose_paths();
    ($entries, $total) = scan(@paths);
}
my ($err, $ai) = getaddrinfo($addr, $port, {
    family => AF_INET6, socktype => SOCK_STREAM, flags => AI_NUMERICHOST
});
die "Invalid USB address.\n" if $err;
socket(my $server, AF_INET6, SOCK_STREAM, 0) or die $!;
setsockopt($server, SOL_SOCKET, SO_REUSEADDR, 1) or die $!;
bind($server, $ai->{addr}) && listen($server, 1) or die "Cannot listen on the USB link: $!\n";
print $mode eq "receive" ? "Waiting for Ubuntu.\n" : "Receiving over USB. Press Enter on Ubuntu.\n";
alarm $wait;
accept($peer, $server) or die $!;
alarm 0;
close $server;
binmode $peer;
put($peer, "READY ".Digest::SHA::sha256_hex($id)."\n");
expect(uc($mode));
if ($mode eq "receive") { send_tree($entries, $total, "", undef); }
else { receive_tree(); }
close $peer;

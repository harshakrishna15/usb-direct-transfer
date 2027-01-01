#!/usr/bin/perl
# USB file and folder transfers. Ubuntu supplies the scoped address and session.
use strict;
use warnings;
use Cwd qw(abs_path);
use Digest::SHA;
use Encode qw(encode_utf8 decode FB_CROAK LEAVE_SRC);
use Fcntl qw(:DEFAULT :mode O_NOFOLLOW);
use File::Basename qw(basename dirname);
use File::Path qw(remove_tree);
use File::Temp qw(tempdir);
use IO::Handle;
use JSON::PP qw(decode_json);
use Socket qw(AF_INET6 SOCK_STREAM SOL_SOCKET SO_REUSEADDR IPPROTO_TCP TCP_NODELAY
              AI_NUMERICHOST getaddrinfo);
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
    STAGING_MARKER => "usb-direct-transfer staging v1\n",
};

my ($addr, $port, $id, $mode, $limit, $wait) = @ARGV;
die "Use the command printed on Ubuntu.\n" unless @ARGV == 6 &&
    $addr =~ /\A(?:fe[89ab][0-9a-f]:[0-9a-f:]+|::1)%[a-z0-9_.-]+\z/i &&
    $port =~ /\A[0-9]+\z/ && $port > 0 && $port <= 65535 &&
    $limit =~ /\A[0-9]+\z/ && $wait =~ /\A[1-9][0-9]*\z/ &&
    $id =~ /\A[0-9a-f]{32}\z/ && $mode =~ /\A(send|receive|roundtrip)\z/;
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
    # Keep the fractional precision of Time::HiRes when comparing timestamps.
    return pack("Q5d2", @s[0, 1, 2, 3, 7, 9, 10]);
}

# Match usb-text.py. Keep space separators, including nonbreaking spaces,
# but replace control, format, line and paragraph characters in local names.
my $unsafe_char = qr/[\\:\p{C}\p{Zl}\p{Zp}]/;
my $needs_unicode_check = qr/[^\x20-\x7e]|[\\:]/;

sub check_name {
    my ($name) = @_;
    die "Invalid item name.\n" if $name eq "" || $name eq "." || $name eq ".." ||
        $name =~ m{/} || length($name) > MAX_NAME_BYTES;
    return unless $name =~ $needs_unicode_check;
    my $unicode = decode("UTF-8", $name, FB_CROAK | LEAVE_SRC);
    die "Invalid character in filename.\n" if $unicode =~ $unsafe_char;
}

# macOS can represent a name that needs more than 255 UTF-8 bytes on
# Ubuntu. Keep complete characters and reserve room for collision numbers.
sub copy_name {
    my ($raw, $label) = @_;
    return $raw if !$label && length($raw) <= MAX_NAME_BYTES && $raw !~ $needs_unicode_check;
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

sub desktop_data {
    my ($path) = @_;
    return "private pairing data" if $path =~ m{/usb-direct-transfer/(?:data/)?pairing\z}i;
    return unless $path =~ m{/\.usb-direct-transfer\z}i;
    my $marker = "$path/format";
    my @s = lstat($marker);
    return unless @s && S_ISREG($s[2]) && $s[7] == length(STAGING_MARKER);
    sysopen(my $in, $marker, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        or die "Cannot check staging marker: $!\n";
    my $n = sysread($in, my $data, length(STAGING_MARKER) + 1);
    die "Cannot read staging marker: $!\n" unless defined $n;
    return $data eq STAGING_MARKER ? "desktop staging data" : undef;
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
            for (my $dir = $path; $dir ne "/"; $dir = dirname($dir)) {
                my $private = desktop_data($dir);
                die "Cannot transfer $private.\n" if $private;
            }
        } elsif ($kind eq "D") {
            if (my $private = desktop_data($path)) {
                warn "Skipped $private.\n";
                next;
            }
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

# Coalesce file records during a send, then promptly flush control messages
# that require a reply from the other computer.
sub tcp_nodelay {
    setsockopt($peer, IPPROTO_TCP, TCP_NODELAY, $_[0]) or die "Cannot configure TCP: $!\n";
}

sub copy_bytes {
    my ($in, $out, $left, $saving) = @_;
    my $sha = Digest::SHA->new(256);
    my $pending = 0;
    my $stamp;
    while ($left) {
        my $data = take($in, $left > CHUNK ? CHUNK : $left);
        die "Partial file changed during transfer.\n"
            if defined($stamp) && identity(stat($out)) ne $stamp;
        put($out, $data);
        $stamp = identity(stat($out)) if $saving;
        $sha->add($data);
        $left -= length($data);
        $pending += length($data);
        if ($saving && $pending >= SYNC_INTERVAL) {
            $out->sync or die "Disk sync failed: $!\n";
            $pending = 0;
        }
    }
    return ($sha->digest, $stamp);
}

sub send_tree {
    my ($entries, $total, $prefix, $expected) = @_;
    my $header = pack("a4NQ>", "UDT2", scalar @$entries, $total);
    my $tree = Digest::SHA->new(256)->add($header);
    print "Sending ".scalar(@$entries)." items ($total bytes) to Ubuntu.\n";
    put($peer, $header);
    expect("GET");
    tcp_nodelay(0);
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
        my ($hash) = copy_bytes($in, $peer, $size, 0);
        die "Source changed: $path\n" unless identity(stat($in)) eq identity(@s) &&
            identity(lstat($path)) eq identity(@s);
        close $in;
        put($peer, $hash);
        $tree->add($hash);
    }
    my $digest = $tree->digest;
    die "Return copy changed.\n" if defined $expected && $digest ne $expected;
    tcp_nodelay(1);
    put($peer, $digest."END $id\n");
    expect("SAVED");
    print "Ubuntu verified and saved the selection.\n";
}

sub directory_id {
    my @s = lstat($_[0]);
    die "Received folder changed during transfer.\n" unless @s && S_ISDIR($s[2]);
    return join(":", @s[0, 1]);
}

sub check_folder {
    my ($path, $original, $remaining) = @_;
    die "Received folder changed during transfer.\n" unless directory_id($path) eq $original;
    opendir(my $dir, $path) or die "Cannot check received folder: $!\n";
    while (defined(my $name = readdir($dir))) {
        next if $name eq "." || $name eq "..";
        die "Received folder contents changed during transfer.\n" unless $remaining;
        --$remaining;
    }
    closedir($dir);
    return $remaining;
}

sub verify_staging {
    my ($root, $entries) = @_;
    my $remaining = check_folder($stage, $root, scalar @$entries);
    for my $entry (@$entries) {
        my ($rel, undef, undef, $kind, undef, $before) = @$entry;
        my $path = "$stage/$rel";
        if ($kind eq "D") {
            $remaining = check_folder($path, $before, $remaining);
            # Directory times settle once all children are in place. Pin
            # these too before a possible round trip.
            $entry->[5] = identity(lstat($path));
        } else {
            my @s = lstat($path);
            die "Received file changed after verification.\n"
                unless @s && S_ISREG($s[2]) && $s[3] == 1 && identity(@s) eq $before;
        }
    }
    die "Received folder contents changed during transfer.\n" if $remaining;
}

sub receive_tree {
    # Keep staging, publication and cleanup on the same volume if Downloads is a link.
    my $downloads = abs_path("$ENV{HOME}/Downloads") // die "Cannot resolve Downloads: $!\n";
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
    my @dirs = (["", directory_id($stage)]);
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
        my ($folder, $original) = @{$dirs[$parent]};
        die "Received folder changed during transfer.\n"
            unless directory_id(length($folder) ? "$stage/$folder" : $stage) eq $original;
        my $rel = length($folder) ? "$folder/$name" : $name;
        my $path = "$stage/$rel";
        my $stamp;
        if ($kind eq "D") {
            mkdir($path, 0700) or die "Cannot create $rel: $!\n";
            $stamp = directory_id($path);
            $dirs[$i] = [$rel, $stamp];
        } else {
            sysopen(my $out, $path, O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW, 0600)
                or die "Cannot create $rel: $!\n";
            my $hash;
            ($hash, $stamp) = copy_bytes($peer, $out, $size, 1);
            die "Checksum mismatch for $rel.\n" unless take($peer, 32) eq $hash;
            $out->sync or die "Disk sync failed: $!\n";
            my @saved = stat($out);
            $stamp //= identity(@saved); # An empty file has no write to sample.
            die "Received file changed during verification.\n"
                unless @saved && $saved[7] == $size && identity(@saved) eq $stamp;
            close $out or die "Disk write failed: $!\n";
            $tree->add($hash);
            $done += $size;
        }
        push @entries, [$rel, $parent, $name, $kind, $size, $stamp];
    }
    my $digest = $tree->digest;
    die "Selection checksum mismatch.\n" unless $done == $total && take($peer, 32) eq $digest;
    expect("END");
    verify_staging($dirs[0][1], \@entries);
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
tcp_nodelay(1);
put($peer, "READY ".Digest::SHA::sha256_hex($id)."\n");
expect(uc($mode));
if ($mode eq "receive") { send_tree($entries, $total, "", undef); }
else { receive_tree(); }
close $peer;

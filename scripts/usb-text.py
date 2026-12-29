#!/usr/bin/env python3
"""Stream one regular file of any type over a temporary Apple USB link.

Run this on Ubuntu. Paste the printed commands into macOS Terminal.
Use only with a trusted Mac. The transfer is unencrypted.
"""

import argparse
from contextlib import contextmanager, suppress
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import select
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from typing import NamedTuple

MIB = 1024 * 1024
GIB = 1024 * MIB
DEFAULT_MAX_GIB = 64
LIMIT = DEFAULT_MAX_GIB * GIB
CHUNK = 256 * 1024
SYNC_INTERVAL = 64 * MIB
RESERVE = 64 * MIB
PROGRESS_INTERVAL = 2
MAX_NAME_BYTES = 255
PORT = 48393
WAIT = 300
START = "Connect the Mac and run ./scripts/usb-link.sh in a separate Ubuntu terminal."


def usb_identity(name):
    """Reject stale, persistent or unrelated adapters, even if names match."""
    if not re.fullmatch(r"udtusb[0-9]+", name):
        raise ValueError("Choose the udtusb adapter printed by usb-ncm.")
    net = Path("/sys/class/net") / name
    if not net.exists():
        raise ValueError(START)
    tag = (net / "ifalias").read_text().strip()
    match = re.fullmatch(r"usb-direct-transfer:([0-9]+-[0-9.]+):([0-9]+):([02])", tag)
    if not match or int((net / "tun_flags").read_text(), 16) & 0x1803 != 0x1002:
        raise ValueError("This is not a temporary usb-ncm adapter.")
    port, number, pair = match.groups()
    device = Path("/sys/bus/usb/devices") / port
    if ((device / "idVendor").read_text().strip() != "05ac"
            or (device / "idProduct").read_text().strip() not in {"1902", "1903", "1905"}
            or (device / "devnum").read_text().strip() != number):
        raise ValueError("Mac disconnected or changed. " + START)
    for offset, kind in enumerate(("02", "0a")):
        interface = device / f"{port}:1.{int(pair) + offset}"
        if ((interface / "driver").readlink().name != "usbfs"
                or (interface / "bInterfaceClass").read_text().strip() != kind
                or (interface / "bAlternateSetting").read_text().strip() != str(offset)):
            raise ValueError("The USB networking pair is no longer active.")
    return tag, socket.if_nametoindex(name)


def discover(name):
    def ip(what):
        return json.loads(subprocess.check_output(["ip", "-6", "-j", what, "show", "dev", name]))

    local = [a["local"] for link in ip("address") for a in link["addr_info"]
             if a["scope"] == "link" and not a.get("tentative") and not a.get("dadfailed")]
    if len(local) != 1:
        raise ValueError("Wait for a single link-local address on the USB adapter and try again.")
    # Trigger neighbor discovery only on this point-to-point cable.
    subprocess.run(["ping", "-6", "-n", "-c", "2", "-w", "3", "ff02::1%" + name],
                   stdout=subprocess.DEVNULL, check=False)
    peers = {ipaddress.IPv6Address(a["dst"]) for a in ip("neigh")
             if a.get("lladdr") and a["dst"] != local[0]
             and not {"FAILED", "INCOMPLETE"}.intersection(a.get("state", []))}
    peers = [a for a in peers if a.is_link_local and not a.scope_id]
    if len(peers) != 1:
        raise ValueError("Expected one Mac on the cable. Keep the Mac awake and try again.")
    return local[0], str(peers[0])


class Cable:
    def __init__(self, name):
        self.name = name
        self.identity = usb_identity(name)
        self.local, self.mac = discover(name)
        self.check()

    def check(self):
        try:
            if usb_identity(self.name) == self.identity:
                return
        except (OSError, ValueError):
            pass
        raise ConnectionError("USB cable disconnected or adapter changed. "
                              "Reconnect, restart the helper and use a fresh Mac command.")

    def wait_for_enter(self):
        print("\nWhen the Mac says Receiving, press Enter here on Ubuntu to send.", flush=True)
        deadline = time.monotonic() + WAIT
        while time.monotonic() < deadline:
            self.check()
            if select.select([sys.stdin], [], [], 0.25)[0]:
                input()
                return
        raise TimeoutError("No confirmation. Start again with a fresh Mac command.")

    def connect(self, wait):
        _, index = self.identity
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            self.check()
            sock = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, self.name.encode() + b"\0")
                sock.bind((self.local, 0, 0, index))
                sock.settimeout(2)
                sock.connect((self.mac, PORT, 0, index))
                self.check()
                # Bound individual reads and chunk writes, not the whole file.
                sock.settimeout(30)
                return sock
            except (TimeoutError, ConnectionRefusedError, ConnectionResetError):
                sock.close()
                time.sleep(0.25)
            except BaseException:
                sock.close()
                raise
        raise TimeoutError("No Mac listener. Stop any old Mac command with Ctrl+C and try again.")

    @contextmanager
    def connection(self, wait):
        # A missing USB device does not necessarily wake a blocked TCP read or
        # write. Close that exact socket if the adapter is gone, even if a new
        # helper has already created another udtusb0 with the same addresses.
        with self.connect(wait) as sock:
            finished = threading.Event()
            failed = []

            def watch():
                while not finished.wait(0.25):
                    try:
                        self.check()
                    except OSError as error:
                        failed.append(error)
                        with suppress(OSError):
                            sock.shutdown(socket.SHUT_RDWR)
                        return

            watcher = threading.Thread(target=watch, name="usb-link-watch")
            watcher.start()
            try:
                with sock.makefile("rb") as stream:
                    yield sock, stream
            finally:
                finished.set()
                watcher.join()
                if failed:
                    raise failed[0]


def mac_block(peer, session, source=None, *, return_copy=True, limit=LIMIT):
    """Make one self-contained command for the Mac's zsh or bash.

    The identifier separates attempts on a reused port. It is sent in clear
    text and is not a substitute for authenticated pairing.
    """
    if not re.fullmatch(r"[0-9a-f]{32}", session) or not re.fullmatch(r"[0-9a-f:]+", peer):
        raise ValueError("Invalid USB transfer parameters.")
    # A single process owns both the listener and the connected socket.
    # Closing the listener immediately after accept avoids a stale queue.
    # Use the scoped IPv6 address as-is, without DNS or a wildcard fallback.
    intro = r'''(
set -o pipefail
umask 077
addr=$(ifconfig | awk '$1=="inet6" && index($2,"%s%%")==1 {print $2; exit}')
[ -n "$addr" ] || { echo "USB address unavailable. Reconnect and retry."; exit 1; }
id=%s
listen_usb() {
  /usr/bin/perl -e '
    use strict;
    use IO::Select;
    use Socket qw(AF_INET6 SOCK_STREAM SOL_SOCKET SO_REUSEADDR AI_NUMERICHOST getaddrinfo);
    my ($addr, $port, $wait) = @ARGV;
    my ($err, $ai) = getaddrinfo($addr, $port, {
      family => AF_INET6, socktype => SOCK_STREAM, flags => AI_NUMERICHOST
    });
    die "Invalid USB address\n" if $err;
    socket(my $server, AF_INET6, SOCK_STREAM, 0) or die $!;
    setsockopt($server, SOL_SOCKET, SO_REUSEADDR, 1) or die $!;
    bind($server, $ai->{addr}) && listen($server, 1) or die $!;
    $SIG{ALRM} = sub { die "USB timeout\n" };
    alarm $wait;
    accept(my $peer, $server) or die $!;
    close $server;
    binmode STDIN;
    binmode STDOUT;
    binmode $peer;
    my $inputs = IO::Select->new(\*STDIN, $peer);
    COPY: while (1) {
      alarm 45;
      for my $src ($inputs->can_read) {
        my $sending = fileno($src) == 0;
        my $n = sysread($src, my $buf, 65536);
        defined $n or die $!;
        if (!$n) {
          last COPY unless $sending;
          $inputs->remove($src);
          shutdown($peer, 1);
          next;
        }
        my $dst = $sending ? $peer : \*STDOUT;
        for (my $pos = 0; $pos < $n;) {
          my $sent = syswrite($dst, $buf, $n - $pos, $pos) or die $!;
          $pos += $sent;
        }
      }
    }
  ' "$addr" %d "$1"
}
''' % (peer, session, PORT)
    # Strip progress dots before bounding the receipt. Neither the shell nor
    # the relay holds the file in memory. One extra byte detects growth.
    upload = r'''if [ ! -f "$f" ] || [ -L "$f" ] || [ "$(wc -c < "$f")" -ne "$n" ]; then
  echo "Selected file changed. Retry with a fresh command."
  exit 1
fi
echo "Sending to Ubuntu over USB"
if reply=$({ printf 'DATA %s\n%s\n%s\n' "$id" "$n" "$digest" && head -c "$((n + 1))" < "$f" && printf 'END %s\n' "$id"; } | listen_usb 30 | LC_ALL=C tr -d '.' | head -c 80) &&
   [ "$reply" = "SAVED $id" ]; then
  echo "Ubuntu verified and saved the file."
else
  echo "Save unconfirmed. Check Ubuntu before retrying."
  exit 1
fi
'''
    if source is None:
        # Append a slash in AppleScript so shell command substitution cannot
        # strip trailing newlines from a selected path. Send only the basename,
        # hex-encoded so no filename can inject a protocol line.
        return intro + r'''f=$(osascript -e 'return (POSIX path of (choose file with prompt "Choose a non-sensitive file to send to Ubuntu")) & "/"') || exit 1
f=${f%%/}
if [ ! -f "$f" ] || [ -L "$f" ]; then
  echo "Choose one regular file. Zip folders before sending."
  exit 1
fi
name_hex=$(/usr/bin/perl -e 'print unpack("H*", shift)' -- "${f##*/}") || exit 1
n=$(wc -c < "$f" | tr -d '[:space:]') || exit 1
[ "$n" -le %d ] || { echo "File exceeds the %d GiB limit. Increase --max-gib on Ubuntu."; exit 1; }
reply=$(printf 'OFFER %%s\n%%s\n%%s\n' "$id" "$n" "$name_hex" | listen_usb 30 | head -c 80)
[ "$reply" = "GET $id" ] || { echo "No matching request. Check Ubuntu and try again."; exit 1; }
echo "Checking file before sending..."
digest=$(head -c "$((n + 1))" < "$f" | shasum -b -a 256 | cut -d' ' -f1) || exit 1
''' % (limit, limit // GIB) + upload + ")"
    if not re.fullmatch(r"[0-9a-f]{64}", source.digest) or not 0 <= source.size <= limit:
        raise ValueError("Invalid file size or checksum.")
    filename = copy_name(source.path.name)
    receive = r'''n=%d
digest=%s
d=$(mktemp -d "$HOME/Downloads/USB-XXXXXX") || exit 1
f="$d"/%s
part=$(mktemp "$d/.incoming-XXXXXX") || { rmdir "$d"; exit 1; }
trap 'rm -f "$part"; rmdir "$d" 2>/dev/null || true' EXIT
trap 'exit 1' HUP INT TERM
free_kib=$(df -Pk "$d" | awk 'END {print $4}') || exit 1
[ "$free_kib" -ge %d ] || { echo "Not enough free space in Downloads."; exit 1; }
printf 'Receiving %%s bytes into %%s\n' "$n" "$f"
if printf 'READY %%s\n' "$id" | listen_usb %d | (IFS= read -r tag && [ "$tag" = "FILE $id" ] && head -c "$((n + 1))") > "$part" &&
   [ "$(wc -c < "$part")" -eq "$n" ] &&
   echo "Verifying received file..." &&
   [ "$(shasum -b -a 256 < "$part" | cut -d' ' -f1)" = "$digest" ] &&
   [ ! -e "$f" ] && [ ! -L "$f" ] && ln "$part" "$f"; then
  echo "Verified on Mac."
else
  echo "Transfer stopped. No unverified file was published."
  exit 1
fi
''' % (source.size, source.digest, shlex.quote(filename), (source.size + RESERVE + 1023) // 1024, WAIT)
    reply = upload if return_copy else r'''printf 'SAVED %s\n' "$id" | listen_usb 30 >/dev/null
'''
    return intro + receive + reply + 'open -R "$f"\n)'


def expect(stream, verb, session):
    if stream.readline(80) != f"{verb} {session}\n".encode():
        raise ValueError("Interrupted transfer or unexpected Mac command. Start a fresh transfer.")


def request(sock, verb, session):
    sock.sendall(f"{verb} {session}\n".encode())


@contextmanager
def followup(cable, size=0):
    # Retry only an empty second connection during listener handoff.
    # After a single byte arrives the response must verify, or we stop.
    # The Mac hashes the file between connections. Allow even a slow disk
    # (1 MiB/s), while continuing to check for cable removal during connect.
    deadline = time.monotonic() + 30 + size / MIB
    while (remaining := deadline - time.monotonic()) > 0:
        with cable.connection(remaining) as (sock, stream):
            try:
                ready = stream.peek(1)
            except (ConnectionResetError, ConnectionAbortedError):
                ready = False
            if ready:
                yield sock, stream
                return
        time.sleep(0.25)
    raise TimeoutError("Mac did not confirm the transfer.")


class Source(NamedTuple):
    path: Path
    size: int
    digest: str
    identity: tuple


def stream_file(reader, size, phase, write=None):
    """Hash and copy raw bytes by length, leaving the protocol trailer unread."""
    digest = hashlib.sha256()
    done = 0
    show = size >= MIB and sys.stderr.isatty()
    next_update = 0
    try:
        while done < size:
            chunk = reader.read(min(CHUNK, size - done))
            if not chunk:
                raise ValueError("File ended before the expected byte count.")
            digest.update(chunk)
            if write is not None:
                count = write(chunk)
                if count is not None and count != len(chunk):
                    raise OSError("Incomplete local write.")
            done += len(chunk)
            if show and (time.monotonic() >= next_update or done == size):
                print(f"\r{phase} {done / MIB:,.1f} / {size / MIB:,.1f} MiB ({done / size:.1%})",
                      file=sys.stderr, end="", flush=True)
                next_update = time.monotonic() + 1
    finally:
        if show:
            print(file=sys.stderr)
    return digest.hexdigest()


def source_identity(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def prepare_source(path, limit=LIMIT, *, expected=None, write=None):
    """Scan before printing the Mac command, then stream the same file on send."""
    if path.is_symlink() or not path.is_file():
        raise ValueError("Choose one regular file on Ubuntu. Zip folders before sending.")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as inp:
        before = os.fstat(fd)
        if not stat.S_ISREG(before.st_mode):
            raise ValueError("Choose one regular file on Ubuntu.")
        check_size(before.st_size, limit)
        identity = source_identity(before)
        if expected and identity != expected.identity:
            raise ValueError("The source changed before sending. Start a fresh transfer.")
        digest = stream_file(inp, before.st_size, "Sending" if write else "Checking", write)
        if (inp.read(1) or identity != source_identity(os.fstat(fd))
                or (expected and digest != expected.digest)):
            raise ValueError("The file changed during reading. Save it and retry.")
    return Source(path, before.st_size, digest, identity)


def check_size(size, limit):
    if size > limit:
        raise ValueError(f"File exceeds the {limit // GIB} GiB limit. "
                         "Use --max-gib before the command to increase it.")


def read_size(stream):
    line = stream.readline(32)
    if not re.fullmatch(rb"[ \t]*[0-9]+\n", line):
        raise ValueError("Invalid file size from Mac.")
    return int(line)


def copy_name(name, label=""):
    """Make a single, visible filename, keeping extensions when adding a label."""
    if name in {"", ".", ".."} or "/" in name or "\0" in name:
        raise ValueError("Expected one filename without a directory.")
    name = "".join(c if c.isprintable() and c not in "\\:" else "_" for c in name)
    if name.startswith("."):
        name = "received" + name
    if not label and len(name.encode()) <= MAX_NAME_BYTES:
        return name
    # Keep compound extensions such as .tar.gz together. Never split a
    # multi-byte character or let a long name hide the collision number.
    suffix = "".join(Path(name).suffixes)
    if len(suffix.encode()) > 64:
        suffix = Path(name).suffix
    if len(suffix.encode()) > 64:
        suffix = ""
    budget = MAX_NAME_BYTES - len((label + suffix).encode())
    stem = name.removesuffix(suffix).encode()[:budget].decode("utf-8", errors="ignore")
    return stem + label + suffix


def read_name(stream):
    # macOS names can expand in UTF-8. Bound the metadata separately from
    # the file and never accept a path selected by the other computer.
    line = stream.readline(2049)
    if not re.fullmatch(rb"(?:[0-9a-f]{2}){1,1024}\n", line):
        raise ValueError("Invalid filename from Mac.")
    try:
        name = bytes.fromhex(line.decode("ascii")).decode("utf-8")
    except UnicodeDecodeError as error:
        raise ValueError("Invalid filename from Mac.") from error
    if "\\" in name:
        raise ValueError("Expected one filename without a directory.")
    return copy_name(name)


def check_space(folder, size):
    if shutil.disk_usage(folder).free < size + RESERVE:
        raise OSError(f"Not enough free space in {folder}. Allow the file size plus "
                      f"{RESERVE // MIB} MiB.")


def save_new(folder, filename, stream, session, size, expected, check_link, *, sock=None):
    """Stage the body on disk. Only complete, verified files get a final name."""
    if read_size(stream) != size:
        raise ValueError("Mac file size changed. Nothing saved on Ubuntu.")
    digest = stream.readline(80)
    if not re.fullmatch(rb"[a-f0-9]{64}\n", digest):
        raise ValueError("Invalid checksum from Mac.")
    check_space(folder, size)
    with tempfile.NamedTemporaryFile(dir=folder, prefix=".usb-file-", suffix=".part") as part:
        # A single final fsync can take longer than the Mac's receipt timeout
        # if several GiB are still in the page cache. Drain it incrementally.
        pending = 0
        next_report = time.monotonic() + PROGRESS_INTERVAL

        def write_chunk(chunk):
            nonlocal pending, next_report
            written = part.write(chunk)
            pending += written
            # The Mac can finish queueing the file before Ubuntu drains the
            # TCP buffers. Keep the receipt channel alive only on progress.
            if sock is not None and time.monotonic() >= next_report:
                sock.sendall(b".")
                next_report = time.monotonic() + PROGRESS_INTERVAL
            if pending >= SYNC_INTERVAL:
                part.flush()
                os.fdatasync(part.fileno())
                pending = 0
            return written

        actual = stream_file(stream, size, "Receiving", write_chunk)
        expect(stream, "END", session)
        if actual.encode() != digest[:64]:
            raise ValueError("Mismatched checksum. Nothing saved on Ubuntu.")
        if expected and actual != expected.digest:
            raise ValueError("Returned bytes differ. Nothing saved on Ubuntu.")
        part.flush()
        os.fsync(part.fileno())
        check_link()
        # Link on the same filesystem without replacing anything, including
        # an existing file or a dangling symlink.
        for n in range(1000):
            path = folder / copy_name(filename, f"-{n}" if n else "")
            try:
                os.link(part.name, path)
            except FileExistsError:
                continue
            break
        else:
            raise ValueError("No available destination filename.")
    directory = os.open(folder, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(directory)
    except OSError as error:
        raise OSError(f"Verified copy created at {path}, but directory sync failed.") from error
    finally:
        os.close(directory)
    return path, actual


def transfer(cable, session, mode, original, folder, limit=LIMIT):
    if mode == "receive":
        print("\nWaiting up to 5 minutes for the Mac file. Ctrl+C cancels.", flush=True)
        with cable.connection(WAIT) as (sock, stream):
            expect(stream, "OFFER", session)
            size = read_size(stream)
            check_size(size, limit)
            filename = read_name(stream)
            check_space(folder, size)
            request(sock, "GET", session)
        print(f"Waiting for the Mac to calculate the checksum for {filename} ({size:,} bytes).",
              flush=True)
    else:
        size = original.size
        check_size(size, limit)
        cable.wait_for_enter()
        if mode == "roundtrip":
            filename = copy_name(original.path.name, "-returned")
            check_space(folder, size)
        with cable.connection(10) as (sock, stream):
            expect(stream, "READY", session)
            request(sock, "FILE", session)
            prepare_source(original.path, limit, expected=original, write=sock.sendall)
            sock.shutdown(socket.SHUT_WR)
        print("Waiting for the Mac to verify and save the file.", flush=True)

    # A clean TCP close alone does not mean the Mac saved a complete file.
    with followup(cable, size) as (sock, stream):
        if mode == "send":
            expect(stream, "SAVED", session)
            print(f"Mac verified and saved {size:,} bytes.")
            return
        expect(stream, "DATA", session)
        path, digest = save_new(folder, filename, stream, session, size, original, cable.check,
                                sock=sock)
        print(f"Verified {size:,} bytes. Saved {path.absolute()}", flush=True)
        print(f"SHA-256 {digest}")
        request(sock, "SAVED", session)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interface", default="udtusb0")
    parser.add_argument("--max-gib", type=int, default=DEFAULT_MAX_GIB, metavar="N",
                        help="maximum size of one file in GiB (default %(default)s)")
    parser.add_argument("--preview", action="store_true", help="print the Mac command and exit")
    modes = parser.add_subparsers(dest="mode", required=True)
    receive = modes.add_parser("receive", help="choose a file on the Mac to send to Ubuntu")
    receive.add_argument("--to", type=Path, default=Path.home() / "Downloads")
    send = modes.add_parser("send", help="send an Ubuntu file to the Mac")
    send.add_argument("file", type=Path)
    loop = modes.add_parser("roundtrip", help="send an Ubuntu file to the Mac and get it back")
    loop.add_argument("file", type=Path)
    args = parser.parse_args()
    # Leave room for a one-byte overrun check in signed shell arithmetic.
    if not 1 <= args.max_gib < 2**33:
        parser.error("--max-gib must be a whole number from 1 to 8589934591")
    limit = args.max_gib * GIB
    original = None if args.mode == "receive" else prepare_source(args.file, limit)
    folder = args.to if original is None else original.path.parent
    if args.mode != "send" and (not folder.is_dir() or not os.access(folder, os.W_OK)):
        raise ValueError("Choose an existing, writable destination folder.")
    if args.mode == "roundtrip":
        check_space(folder, original.size)
    cable = Cable(args.interface)
    session = secrets.token_hex(16)
    print("Plain TCP over USB. Use only non-sensitive files with a trusted Mac.")
    print("Paste this block into Mac Terminal:\n")
    print(mac_block(cable.mac, session, original, return_copy=args.mode == "roundtrip",
                    limit=limit), flush=True)
    if args.preview:
        return
    transfer(cable, session, args.mode, original, folder, limit)


if __name__ == "__main__":
    try:
        main()
    except (EOFError, KeyboardInterrupt):
        sys.exit("Cancelled.")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"USB file transfer stopped. {error}\n"
                 "Check the destination before retrying. Use a fresh Mac command.")

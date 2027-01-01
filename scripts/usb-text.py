#!/usr/bin/env python3
"""Stream files and folders over a temporary Apple USB link without an archive.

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
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unicodedata
from typing import NamedTuple

MIB = 1024 * 1024
GIB = 1024 * MIB
DEFAULT_MAX_GIB = 64
LIMIT = DEFAULT_MAX_GIB * GIB
CHUNK = 256 * 1024
SYNC_INTERVAL = 64 * MIB
RESERVE = 64 * MIB
MAX_NAME_BYTES = 255
MAX_SUFFIX_BYTES = 64
PORT = 48393
WAIT = 300
START = ("Use an undamaged USB-C to USB-C data cable directly between the computers. "
         "Run ./scripts/usb-link.sh in a separate Ubuntu terminal.")


def check_usb_port(device):
    """Also reject faults on an adapter left running by an older helper."""
    if "." in device.name:
        raise ConnectionError("Use a direct USB connection without a hub or dock.")
    if (device / "authorized").read_text().strip() != "1":
        raise ConnectionError("Linux has not authorized this USB device.")
    port = device / "port"
    for path in (port, port / "peer"):
        try:
            count = (path / "over_current_count").read_text().strip()
        except FileNotFoundError:
            continue  # Optional kernel telemetry.
        if count != "0":
            raise ConnectionError("USB overcurrent history is nonzero or invalid. "
                                  "Unplug if safe and inspect the cable and ports.")
    with suppress(FileNotFoundError):
        role = (port / "connector" / "data_role").read_text().strip()
        if role != "host" and "[host]" not in role.split():
            raise ConnectionError("Ubuntu must be the USB data host. Check the cable and ports.")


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
    check_usb_port(device)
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
        except ConnectionError:
            raise
        except (OSError, ValueError):
            pass
        raise ConnectionError("USB cable disconnected or adapter changed. "
                              "Check the helper for any power warnings before reconnecting.")

    def wait_for_enter(self):
        print("\nWhen the Mac says Receiving, press Enter here on Ubuntu to send.", flush=True)
        deadline = time.monotonic() + WAIT
        while time.monotonic() < deadline:
            self.check()
            if select.select([sys.stdin], [], [], 0.25)[0]:
                input()
                return
        raise TimeoutError("No confirmation. Start again with a fresh Mac command.")

    def bind_interface(self, sock):
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, self.name.encode() + b"\0")

    def connect(self, wait):
        _, index = self.identity
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            self.check()
            sock = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
            try:
                self.bind_interface(sock)
                sock.bind((self.local, 0, 0, index))
                sock.settimeout(2)
                sock.connect((self.mac, PORT, 0, index))
                self.check()
                # Handshake messages need a prompt reply even if TCP is still
                # waiting for an acknowledgement of the preceding message.
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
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


def mac_block(peer, session, mode, limit=LIMIT, *, installed=False):
    """Print an inspectable, self-contained command or invoke an existing Mac copy."""
    if (not re.fullmatch(r"[0-9a-f]{32}", session) or not re.fullmatch(r"[0-9a-f:]+", peer)
            or mode not in {"send", "receive", "roundtrip"}):
        raise ValueError("Invalid USB transfer parameters.")
    helper = Path(__file__).with_name("usb-mac.pl").read_text(encoding="utf-8")
    args = f'"$addr" {PORT} {session} {mode} {limit} {WAIT}'
    start = r'''(
umask 077
addr=$(ifconfig | awk '$1=="inet6" && index($2,"%s%%")==1 {print $2; exit}')
[ -n "$addr" ] || { echo "USB address unavailable. Reconnect and retry."; exit 1; }
''' % peer
    if installed:
        digest = hashlib.sha256(helper.encode()).hexdigest()
        return start + f'''tool="$HOME/Downloads/usb-mac.pl"
[ -f "$tool" ] && [ ! -L "$tool" ] || {{ echo "Place a regular copy of usb-mac.pl in Downloads."; exit 1; }}
[ "$(shasum -b -a 256 < "$tool" | cut -d' ' -f1)" = {digest} ] || {{ echo "Check the version of $tool"; exit 1; }}
/usr/bin/perl "$tool" {args}
)'''
    return start + f"/usr/bin/perl - {args} <<'USB_MAC_SCRIPT'\n{helper}\nUSB_MAC_SCRIPT\n)"


def expect(stream, verb, session):
    # The listener identifies the attempt without giving an unexpected
    # first connection the token needed to request a selected folder.
    tag = hashlib.sha256(session.encode()).hexdigest() if verb == "READY" else session
    if stream.readline(80) != f"{verb} {tag}\n".encode():
        raise ValueError("Interrupted transfer or unexpected Mac command. Start a fresh transfer.")


def request(sock, verb, session):
    sock.sendall(f"{verb} {session}\n".encode())


def check_size(size, limit):
    if size > limit:
        raise ValueError(f"File exceeds the {limit // GIB} GiB limit. "
                         "Use --max-gib before the command to increase it.")


def check_space(folder, size):
    if shutil.disk_usage(folder).free < size + RESERVE:
        raise OSError(f"Not enough free space in {folder}. Allow the file size plus "
                      f"{RESERVE // MIB} MiB.")


def copy_name(name, label="", *, nested=False):
    """Preserve dotfiles within a folder. Keep standalone downloads visible."""
    if name in {"", ".", ".."} or "/" in name or "\0" in name:
        raise ValueError("Expected one filename without a directory.")
    # Match usb-mac.pl. isprintable() alone rejects Unicode spaces such as
    # the narrow no-break space between a time and its AM/PM suffix.
    if not name.isprintable() or "\\" in name or ":" in name:
        name = "".join(
            c if c not in "\\:" and (c.isprintable() or unicodedata.category(c) == "Zs") else "_"
            for c in name
        )
    if name.startswith(".") and not nested:
        name = "received" + name
    if not label and len(name.encode()) <= MAX_NAME_BYTES:
        return name
    suffix = "".join(Path(name).suffixes)
    if len(suffix.encode()) > MAX_SUFFIX_BYTES:
        suffix = Path(name).suffix
    if len(suffix.encode()) > MAX_SUFFIX_BYTES:
        suffix = ""
    budget = MAX_NAME_BYTES - len((label + suffix).encode())
    stem = name.removesuffix(suffix).encode()[:budget].decode("utf-8", errors="ignore")
    return stem + label + suffix


# The same framing is used by usb-mac.pl. Each parent is an earlier directory
# index, never a path. Index 0 is the private staging folder. The tree hash
# covers the header, ordered records, names and each file's binary SHA-256.
HEADER = struct.Struct("!4sIQ")    # magic, entry count, total file bytes
RECORD = struct.Struct("!cIBQ")    # D/F, parent index, name bytes, file bytes
MAX_ITEMS = 1_000_000
MAX_TOTAL = 2**63 - 1
STAGING_MARKER = b"usb-direct-transfer staging v1\n"


class Entry(NamedTuple):
    path: Path
    parent: int
    name: str
    kind: bytes
    size: int
    identity: tuple


class Selection(NamedTuple):
    entries: list
    size: int


def source_identity(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def desktop_data(path):
    """Match the desktop app's private directories, including in backups."""
    name = path.name.lower()
    if name == "pairing":
        parent = path.parent
        if parent.name.lower() == "data":
            parent = parent.parent
        if parent.name.lower() == "usb-direct-transfer":
            return "private pairing data"
    elif name == ".usb-direct-transfer":
        marker = path / "format"
        try:
            info = marker.lstat()
        except (FileNotFoundError, NotADirectoryError):
            return None
        if stat.S_ISREG(info.st_mode) and info.st_size == len(STAGING_MARKER):
            fd = os.open(marker, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as source:
                if source.read(len(STAGING_MARKER) + 1) == STAGING_MARKER:
                    return "desktop staging data"
    return None


def prepare_sources(paths, limit=LIMIT):
    """Index an ordered forest without following links or reading file bodies."""
    entries = []
    total = 0
    roots = set()
    # Iteration avoids Python recursion limits on deeply nested folders.
    work = [(Path(os.path.abspath(p)), 0) for p in reversed(paths)]
    while work:
        path, parent = work.pop()
        info = path.lstat()
        if not parent and not stat.S_ISLNK(info.st_mode):
            # Resolve ancestor aliases once, before walking the selected tree.
            path = path.resolve(strict=True)
            for candidate in (path, *path.parents):
                if private := desktop_data(candidate):
                    raise ValueError(f"Cannot transfer {private}.")
        elif parent and stat.S_ISDIR(info.st_mode):
            if private := desktop_data(path):
                print(f"Skipped {private}.", file=sys.stderr)
                continue
        if len(entries) >= MAX_ITEMS:
            raise ValueError(f"Select at most {MAX_ITEMS:,} files and folders per transfer.")
        if stat.S_ISDIR(info.st_mode):
            kind, size = b"D", 0
        elif stat.S_ISREG(info.st_mode):
            kind, size = b"F", info.st_size
            check_size(size, limit)
        else:
            raise ValueError(f"Symbolic link or special file is unsupported: {path!s}")
        name = copy_name(path.name, nested=bool(parent))
        if not parent:
            base = name
            number = 1
            while name in roots:
                name = copy_name(base, f"-{number}")
                number += 1
            roots.add(name)
        entries.append(Entry(path, parent, name, kind, size, source_identity(info)))
        total += size
        if total > MAX_TOTAL:
            raise ValueError("The combined size is too large.")
        if kind == b"D":
            children = sorted(path.iterdir(), reverse=True)
            work.extend((child, len(entries)) for child in children)
    if not entries:
        raise ValueError("Choose at least one file or folder.")
    return Selection(entries, total)


def check_source(entry, info):
    if source_identity(info) != entry.identity:
        raise ValueError(f"Source changed during transfer: {entry.path}. Start a fresh transfer.")


class Progress:
    def __init__(self, phase, total, count):
        self.phase, self.total, self.count = phase, total, count
        self.done = self.next_update = 0
        self.show = (total >= MIB or count > 1) and sys.stderr.isatty()

    def update(self, amount, index):
        self.done += amount
        if self.show and time.monotonic() >= self.next_update:
            self.display(index)
            self.next_update = time.monotonic() + 1

    def display(self, index):
        fraction = self.done / self.total if self.total else index / self.count
        print(f"\r{self.phase} {index:,}/{self.count:,} items  "
              f"{self.done / MIB:,.1f} / {self.total / MIB:,.1f} MiB ({fraction:.1%})",
              file=sys.stderr, end="", flush=True)

    def finish(self):
        if self.show:
            self.display(self.count)
            print(file=sys.stderr)


def stream_file(reader, size, write, progress, index):
    """Hash and copy exactly size bytes. The next byte belongs to the protocol."""
    digest = hashlib.sha256()
    remaining = size
    while remaining:
        chunk = reader.read(min(CHUNK, remaining))
        if not chunk:
            raise ValueError("File ended before the expected byte count.")
        digest.update(chunk)
        written = write(chunk)
        if written is not None and written != len(chunk):
            raise OSError("Incomplete local write.")
        remaining -= len(chunk)
        progress.update(len(chunk), index)
    return digest.digest()


def exact(stream, length):
    data = stream.read(length)
    if len(data) != length:
        raise ValueError("Incomplete transfer. No unverified copy was published.")
    return data


def send_tree(sock, stream, session, selection):
    count = len(selection.entries)
    header = HEADER.pack(b"UDT2", count, selection.size)
    sock.sendall(header)
    expect(stream, "GET", session)
    # Let TCP combine small records during the unidirectional data phase.
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 0)
    tree = hashlib.sha256(header)
    progress = Progress("Sending", selection.size, count)
    for index, entry in enumerate(selection.entries, 1):
        check_source(entry, entry.path.lstat())
        name = entry.name.encode("utf-8")
        record = RECORD.pack(entry.kind, entry.parent, len(name), entry.size) + name
        sock.sendall(record)
        tree.update(record)
        if entry.kind == b"F":
            fd = os.open(entry.path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as inp:
                check_source(entry, os.fstat(fd))
                digest = stream_file(inp, entry.size, sock.sendall, progress, index)
                check_source(entry, os.fstat(fd))
            check_source(entry, entry.path.lstat())
            sock.sendall(digest)
            tree.update(digest)
        progress.update(0, index)
    progress.finish()
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    sock.sendall(tree.digest())
    request(sock, "END", session)
    expect(stream, "SAVED", session)
    return tree.digest()


def sync_folder(folder):
    directory = os.open(folder, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def publish(stage, single, returned):
    """Publish one file exclusively, or replace a new, empty reservation."""
    if single is not None:
        name = copy_name(single.name, "-returned" if returned else "")
        for n in range(1000):
            path = stage.parent / copy_name(name, f"-{n}" if n else "")
            try:
                os.link(single, path)
                return path
            except FileExistsError:
                continue
        raise ValueError("No available destination filename.")
    prefix = "USB-returned-" if returned else "USB-"
    target = Path(tempfile.mkdtemp(dir=stage.parent, prefix=prefix))
    try:
        os.replace(stage, target)
    except BaseException:
        with suppress(OSError):
            target.rmdir()
        raise
    return target


def receive_file(stream, path, size, progress, index):
    pending = 0
    with path.open("xb", buffering=0) as out:
        os.fchmod(out.fileno(), 0o600)
        stamp = None

        def write_chunk(chunk):
            nonlocal pending, stamp
            if stamp is not None and source_identity(os.fstat(out.fileno())) != stamp:
                raise ValueError("Partial file changed during transfer.")
            written = out.write(chunk)
            stamp = source_identity(os.fstat(out.fileno()))
            pending += written
            if pending >= SYNC_INTERVAL:
                os.fdatasync(out.fileno())
                pending = 0
            return written

        digest = stream_file(stream, size, write_chunk, progress, index)
        if digest != exact(stream, 32):
            raise ValueError(f"Mismatched checksum for {path.name}. Nothing saved on Ubuntu.")
        os.fsync(out.fileno())
        saved = os.fstat(out.fileno())
        final = source_identity(saved)
        if saved.st_size != size or (stamp is not None and final != stamp):
            raise ValueError("Received file changed during verification.")
    return digest, final


class ReceivedFolder:
    """Track only the local metadata needed to verify this folder at publication."""
    __slots__ = ("path", "identity", "files")

    def __init__(self, path):
        self.path = path
        self.identity = self._identity()
        self.files = {}

    def _identity(self):
        info = self.path.lstat()
        if not stat.S_ISDIR(info.st_mode):
            raise ValueError("Received folder changed during transfer.")
        return info.st_dev, info.st_ino

    def check(self):
        if self._identity() != self.identity:
            raise ValueError("Received folder changed during transfer.")

    def verify(self, remaining):
        self.check()
        with os.scandir(self.path) as children:
            for item in children:
                remaining -= 1
                if remaining < 0:
                    raise ValueError("Received folder contents changed during transfer.")
                if item.is_dir(follow_symlinks=False):
                    continue  # Each directory has its own identity check.
                original = self.files.pop(item.name, None)
                info = item.stat(follow_symlinks=False)
                if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                        or source_identity(info) != original):
                    raise ValueError("Received file changed after verification.")
        if self.files:
            raise ValueError("Received folder contents changed during transfer.")
        return remaining


def receive_tree(sock, stream, session, folder, limit, check_link, expected=None):
    # A user-selected alias must point to the same destination through cleanup and sync.
    folder = folder.resolve(strict=True)
    header = exact(stream, HEADER.size)
    magic, count, total = HEADER.unpack(header)
    if magic != b"UDT2" or not 1 <= count <= MAX_ITEMS or total > MAX_TOTAL:
        raise ValueError("Invalid selection from Mac.")
    if total > count * limit:
        check_size(total, limit)
    check_space(folder, total)
    print(f"Receiving {count:,} items ({total:,} bytes).", flush=True)
    tree = hashlib.sha256(header)
    progress = Progress("Receiving", total, count)
    with tempfile.TemporaryDirectory(dir=folder, prefix=".usb-incoming-") as temp:
        stage = Path(temp)
        dirs = {0: ReceivedFolder(stage)}
        single = None
        request(sock, "GET", session)
        for index in range(1, count + 1):
            record = exact(stream, RECORD.size)
            kind, parent, length, size = RECORD.unpack(record)
            if (kind not in (b"D", b"F") or parent not in dirs or length == 0
                    or (kind == b"D" and size) or size > total - progress.done):
                raise ValueError("Invalid file or folder record from Mac.")
            check_size(size, limit)
            raw = exact(stream, length)
            name = raw.decode("utf-8")
            if name != copy_name(name, nested=True):
                raise ValueError("Invalid filename from Mac.")
            tree.update(record + raw)
            directory = dirs[parent]
            directory.check()
            path = directory.path / name
            if kind == b"D":
                path.mkdir(mode=0o700)
                dirs[index] = ReceivedFolder(path)
            else:
                digest, stamp = receive_file(stream, path, size, progress, index)
                directory.files[name] = stamp
                tree.update(digest)
                if count == 1:
                    single = path
            progress.update(0, index)
        if progress.done != total or exact(stream, 32) != tree.digest():
            raise ValueError("Incorrect total size or selection checksum. Nothing saved on Ubuntu.")
        expect(stream, "END", session)
        if expected is not None and expected != tree.digest():
            raise ValueError("Returned selection differs. Nothing saved on Ubuntu.")
        progress.finish()
        for directory in reversed(dirs.values()):
            sync_folder(directory.path)
        check_link()
        remaining = count
        for directory in dirs.values():
            remaining = directory.verify(remaining)
        if remaining:
            raise ValueError("Received folder contents changed during transfer.")
        saved = publish(stage, single, expected is not None)
    try:
        sync_folder(folder)
    except OSError as error:
        raise OSError(f"Verified copy created at {saved}, but directory sync failed.") from error
    print(f"Verified {total:,} bytes. Saved {saved.absolute()}", flush=True)
    request(sock, "SAVED", session)
    return saved


def transfer(cable, session, mode, original, folder, limit=LIMIT):
    if mode == "receive":
        print("\nWaiting up to 5 minutes for the Mac selection. Ctrl+C cancels.", flush=True)
    else:
        cable.wait_for_enter()
        if mode == "roundtrip":
            check_space(folder, original.size)
    with cable.connection(WAIT if mode == "receive" else 10) as (sock, stream):
        expect(stream, "READY", session)
        request(sock, mode.upper(), session)
        expected = None
        if mode != "receive":
            expected = send_tree(sock, stream, session, original)
            print(f"Mac verified and saved {original.size:,} bytes.", flush=True)
        if mode != "send":
            return receive_tree(sock, stream, session, folder, limit, cable.check, expected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interface", default="udtusb0")
    parser.add_argument("--max-gib", type=int, default=DEFAULT_MAX_GIB, metavar="N",
                        help="maximum size of each file in GiB (default %(default)s)")
    parser.add_argument("--preview", action="store_true", help="print the Mac command and exit")
    parser.add_argument("--mac-helper", action="store_true",
                        help="print a short command for an existing ~/Downloads/usb-mac.pl on the Mac")
    modes = parser.add_subparsers(dest="mode", required=True)
    receive = modes.add_parser("receive", help="choose files and folders on the Mac to send to Ubuntu")
    receive.add_argument("--to", type=Path, default=Path.home() / "Downloads")
    for name, purpose in (("send", "send files and folders to the Mac"),
                          ("roundtrip", "send a selection to the Mac and verify a returned copy")):
        mode = modes.add_parser(name, help=purpose)
        mode.add_argument("paths", type=Path, nargs="+", metavar="PATH")
        if name == "roundtrip":
            mode.add_argument("--to", type=Path, help="where to save the returned selection")
    args = parser.parse_args()
    if not 1 <= args.max_gib < 2**33:
        parser.error("--max-gib must be a whole number from 1 to 8589934591")
    limit = args.max_gib * GIB
    original = None if args.mode == "receive" else prepare_sources(args.paths, limit)
    folder = args.to if original is None else original.entries[0].path.parent
    if args.mode == "roundtrip" and args.to is not None:
        folder = args.to
    if args.mode != "send" and (not folder.is_dir() or not os.access(folder, os.W_OK)):
        raise ValueError("Choose an existing, writable destination folder.")
    if args.mode == "roundtrip":
        check_space(folder, original.size)
    cable = Cable(args.interface)
    session = secrets.token_hex(16)
    print("Plain TCP over USB. Use only non-sensitive files with a trusted Mac.")
    if original:
        print(f"Selected {len(original.entries):,} items ({original.size:,} bytes).")
    print("Paste this block into Mac Terminal:\n")
    print(mac_block(cable.mac, session, args.mode, limit, installed=args.mac_helper), flush=True)
    if not args.preview:
        transfer(cable, session, args.mode, original, folder, limit)


if __name__ == "__main__":
    try:
        main()
    except (EOFError, KeyboardInterrupt):
        sys.exit("Cancelled.")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"USB file transfer stopped. {error}\n"
                 "Check the destination before retrying. Use a fresh Mac command.")

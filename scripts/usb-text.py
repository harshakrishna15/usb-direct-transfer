#!/usr/bin/env python3
"""One small non-sensitive text file over a temporary Apple USB link.

Run this on Ubuntu. Paste the printed commands into macOS Terminal.
Use only with a trusted Mac. The transfer is unencrypted.
"""

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import select
import shlex
import socket
import subprocess
import sys
import time

LIMIT = 8 * 1024 * 1024
PORT = 48393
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

    def connect(self, wait):
        _, index = self.identity
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            if usb_identity(self.name) != self.identity:
                raise ValueError("USB link changed. Start again with a fresh Mac command.")
            sock = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_BINDTODEVICE, self.name.encode() + b"\0")
                sock.bind((self.local, 0, 0, index))
                sock.settimeout(2)
                sock.connect((self.mac, PORT, 0, index))
                sock.settimeout(15)
                return sock
            except (TimeoutError, ConnectionRefusedError, ConnectionResetError):
                sock.close()
                time.sleep(1)
            except BaseException:
                sock.close()
                raise
        raise TimeoutError("No Mac listener. Stop any old Mac command with Ctrl+C and try again.")


def mac_block(peer, source=None, digest=None, *, return_copy=True):
    # Use the scope printed by macOS for this specific peer. It can change on reconnect.
    address = """addr=$(ifconfig | awk '$1=="inet6" && index($2,"%s%%")==1 {print $2; exit}')""" % peer
    send = ('{ wc -c < "$f" && shasum -a 256 < "$f" && cat "$f"; }'
            f' | nc -6 -l "$addr" {PORT} >/dev/null')
    if source is None:
        return address + f'''
if [ -n "$addr" ] && f=$(osascript -e 'POSIX path of (choose file with prompt "Choose a non-sensitive .txt file to send to Ubuntu")'); then
  if [ -f "$f" ] && [ ! -L "$f" ] && [[ "$f" == *.[tT][xX][tT] ]] && [ "$(wc -c < "$f")" -le {LIMIT} ]; then
    echo "Sending to Ubuntu over USB"
    {send} && echo "Check Ubuntu for the verified file path."
  else
    echo "Choose a regular .txt file up to 8 MiB."
  fi
else
  echo "No file chosen or USB address unavailable."
fi'''
    filename = source.name if source.name.isprintable() and len(source.name.encode()) <= 240 else "note.txt"
    verified = 'echo "Verified on Mac."'
    if return_copy:
        verified = f'echo "Verified on Mac. Sending it back."\n    {send}'
    return address + f'''
if [ -n "$addr" ] && d=$(mktemp -d "$HOME/Downloads/USB-XXXXXX"); then
  f="$d"/{shlex.quote(filename)}
  echo "Receiving into $f"
  if nc -6 -d -l "$addr" {PORT} > "$f" && [ "$(shasum -a 256 < "$f" | cut -d' ' -f1)" = {digest} ]; then
    {verified}
    open -R "$f"
  else
    echo "Transfer failed or checksum mismatch. The Mac copy may be incomplete."
  fi
else
  echo "Check the USB connection and Downloads access."
fi'''


def check_text(data):
    if len(data) > LIMIT or b"\0" in data:
        raise ValueError("Use a UTF-8 text file up to 8 MiB.")
    data.decode("utf-8")


def read_mac(stream):
    # macOS wc pads the byte count. shasum uses "-" as the stdin filename.
    size = stream.readline(32)
    digest = stream.readline(100)
    if (not re.fullmatch(rb"[ \t]*[0-9]+\n", size) or int(size) > LIMIT
            or not re.fullmatch(rb"[a-f0-9]{64}[ \t]+-\n", digest)):
        raise ValueError("Unexpected data. Use the printed Mac command and close other transfers.")
    data = stream.read(int(size))
    if len(data) != int(size) or hashlib.sha256(data).hexdigest().encode() != digest[:64]:
        raise ValueError("Incomplete file or mismatched checksum. Nothing saved.")
    check_text(data)
    return data


def save_new(folder, stem, data):
    for n in range(1000):
        path = folder / (stem + (f"-{n}" if n else "") + ".txt")
        try:
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except FileExistsError:
            continue
        with os.fdopen(fd, "wb") as out:
            out.write(data)
        return path
    raise ValueError("No available destination filename.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interface", default="udtusb0")
    parser.add_argument("--preview", action="store_true", help="print the Mac command and exit")
    modes = parser.add_subparsers(dest="mode", required=True)
    receive = modes.add_parser("receive", help="choose a file on the Mac to send to Ubuntu")
    receive.add_argument("--to", type=Path, default=Path.home() / "Downloads")
    send = modes.add_parser("send", help="send an Ubuntu text file to the Mac")
    send.add_argument("file", type=Path)
    loop = modes.add_parser("roundtrip", help="send an Ubuntu file to the Mac and get it back")
    loop.add_argument("file", type=Path)
    args = parser.parse_args()
    source = getattr(args, "file", None)
    digest = None
    if source is None:
        folder, stem = args.to, "from-mac"
    else:
        if source.suffix.lower() != ".txt" or source.is_symlink() or not source.is_file():
            raise ValueError("Choose a regular .txt file on Ubuntu.")
        with source.open("rb") as inp:
            original = inp.read(LIMIT + 1)
        check_text(original)
        digest = hashlib.sha256(original).hexdigest()
        folder, stem = source.parent, source.stem + "-returned"
        if not stem.isprintable() or len(stem.encode()) > 240:
            stem = "note-returned"
    if args.mode != "send" and (not folder.is_dir() or not os.access(folder, os.W_OK)):
        raise ValueError("Choose an existing, writable destination folder.")
    cable = Cable(args.interface)
    print("Plain TCP over USB. Use only non-sensitive text with a trusted Mac.")
    print("Paste this block into Mac Terminal:\n")
    print(mac_block(cable.mac, source, digest, return_copy=args.mode == "roundtrip"), flush=True)
    if args.preview:
        return
    if source is None:
        print("\nWaiting up to 5 minutes for the Mac file. Ctrl+C cancels.", flush=True)
    else:
        input("\nWhen the Mac says Receiving, press Enter here on Ubuntu to send. ")
        with cable.connect(10) as sock:
            if select.select([sock], [], [], 0.3)[0]:
                raise ValueError("Unexpected response. Check the Mac command. Nothing sent.")
            sock.sendall(original)
            sock.shutdown(socket.SHUT_WR)
            if sock.recv(1):
                raise ValueError("Unexpected data from the Mac.")
        if args.mode == "send":
            print(f'Sent {len(original)} bytes. Check Mac Terminal for "Verified on Mac."')
            return
        print("Sent. Waiting for the Mac to verify and return the file.", flush=True)
    with cable.connect(300 if source is None else 30) as sock, sock.makefile("rb") as stream:
        data = read_mac(stream)
    if source is not None and data != original:
        raise ValueError("Returned bytes differ. Nothing saved.")
    path = save_new(folder, stem, data)
    print(f"Verified {len(data)} bytes. Saved {path.absolute()}")
    print(f"SHA-256 {hashlib.sha256(data).hexdigest()}")


if __name__ == "__main__":
    try:
        main()
    except (EOFError, KeyboardInterrupt):
        sys.exit("Cancelled.")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"USB text transfer stopped. {error}")

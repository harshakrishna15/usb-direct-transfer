# USB text transfer between Ubuntu and macOS

Send one UTF-8 `.txt` file up to 8 MiB in either direction over a USB-C cable. Run the scripts on Ubuntu and paste the commands they print into Terminal on the Mac.

**Use non-sensitive files and a trusted Mac.** The receiver checks the SHA-256 checksum for copying errors. The connection uses plain TCP without encryption or device authentication.

## Start the USB link on Ubuntu

Connect an unlocked Apple silicon Mac directly to Ubuntu with a USB-C data cable. Keep the Mac awake and allow the USB accessory if prompted. The tested setup used Ubuntu 26.04, a MacBook Pro (`05ac:1902`) and an Apple USB-C Charge Cable.

Ubuntu needs Python 3.10+, `iproute2`, `iputils-ping`, a current stable Rust toolchain with Cargo, and a C compiler. The Mac uses built-in tools.

Run this from the repository folder as a regular user.

```sh
./scripts/usb-link.sh
```

The script builds the [Ubuntu USB helper](usb-ncm/) and asks for `sudo` to start a temporary network adapter. Leave it running when you see `udtusb0 active`. Open a second Ubuntu terminal in the same folder for the transfer.

## Ubuntu → Mac

Replace the example path with your file.

```sh
./scripts/usb-text.py send "$HOME/Documents/note.txt"
```

1. Copy the printed block into Mac Terminal.
2. When the Mac shows **Receiving**, press Enter on Ubuntu.
3. Look for **Verified on Mac**. Finder reveals the file in a new folder under `~/Downloads/`.

To have the Mac send a copy back for comparison, use `roundtrip` in place of `send`. Ubuntu checks every byte and saves a separate `note-returned.txt` next to the original.

## Mac → Ubuntu

```sh
./scripts/usb-text.py receive
```

Paste the printed block into Mac Terminal and choose the file in the dialog. Ubuntu waits up to five minutes, checks the size and SHA-256, then prints the saved path. The default is `~/Downloads/from-mac.txt`. If the name is taken, Ubuntu adds a number. Use `receive --to DIRECTORY` to choose an existing destination folder.

## Stop or reconnect

- Stop the helper with Ctrl+C or unplug the cable. Cancel any waiting terminal commands with Ctrl+C.
- After reconnecting, restart the helper and generate a fresh Mac command. If the adapter name changes, put `--interface udtusb1` before `send`, `receive` or `roundtrip`, using the name the helper printed.
- To inspect the Mac before starting the link, run `./scripts/usb-link.sh --check`. The helper needs an unused Apple USB networking interface, Linux TAP (`/dev/net/tun`) and IPv6. It leaves any attached kernel driver in place.

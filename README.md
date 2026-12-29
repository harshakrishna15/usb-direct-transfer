# USB file transfer between Ubuntu and macOS

## Desktop app

Open [USB Direct Transfer](DESKTOP.md) on both computers and plug in the cable. Two new installations automatically remember the first computer connected directly over USB 2 or Thunderbolt. Use your own computers for that first connection. Choose files or folders on either computer to send them to the other. No code, script, Wi-Fi, router or internet connection is needed for this setup.

## Standalone USB scripts

Send **one regular file of any type** in either direction over a USB-C cable. Photos, videos, PDFs, ZIP archives, programs, text and files without extensions all use the same commands. The default is **64 GiB per file**. You can change it with `--max-gib` on Ubuntu.

**Use non-sensitive files and a trusted Mac.** The receiver checks the SHA-256 checksum for copying errors. The connection uses plain TCP without encryption or device authentication.

## Which cable works?

Use a direct **USB-C to USB-C data cable**. The Apple USB-C Charge Cable worked both ways on the tested MacBook Pro and Ubuntu PC at a negotiated USB 2 speed of 480 Mbps. No Thunderbolt connection was needed.

| Cable | What to expect |
| --- | --- |
| Apple [60 W](https://www.apple.com/shop/product/mw493am/a/60w-usb-c-charge-cable-1-m) or [240 W](https://www.apple.com/shop/product/myqt3am/a/240w-usb-c-charge-cable-2-m) USB-C Charge Cable | Apple specifies USB 2 data for both. Wattage describes charging power. |
| Other USB-C cables rated for data at 480 Mbps or higher | Expected to work when the Mac exposes its USB network adapter. USB 3 and [USB4](https://www.usb.org/usb4) cables with USB 2 support can also carry that connection. |
| Thunderbolt cable with USB data support | Optional. If the computers negotiate a Thunderbolt network instead, this USB helper will not see an Apple USB device. |
| Power-only cable, USB data blocker, MagSafe or Lightning | Cannot provide this USB-C network link. |

The speed on the package is an upper bound. The ports, Mac device mode and cable determine the actual connection. Check with `./scripts/usb-link.sh --check` **before** starting the helper. It inspects the device without claiming it. The supported Apple USB IDs are `05ac:1902`, `05ac:1903` and `05ac:1905`. Only `05ac:1902` has been tested here.

## Start the USB link on Ubuntu

Connect an unlocked Apple silicon Mac directly to Ubuntu with a USB-C data cable. Keep the Mac awake and allow the USB accessory if prompted. The tested setup used Ubuntu 26.04, a MacBook Pro (`05ac:1902`) and an Apple USB-C Charge Cable.

Ubuntu needs Python 3.10+, `iproute2`, `iputils-ping`, a current stable Rust toolchain with Cargo, and a C compiler. The Mac commands use zsh or bash, `/usr/bin/perl` with its `Socket` and `IO::Select` modules, `shasum` and standard macOS utilities. Use a local destination that supports hard links, such as ext4 or APFS.

Run this from the repository folder as a regular user.

```sh
./scripts/usb-link.sh
```

The script builds the [Ubuntu USB helper](usb-ncm/) and asks for `sudo` to start a temporary network adapter. The helper drops administrator privileges before forwarding traffic. It does not install a kernel module, mount either computer's drive, or change Wi-Fi settings. Leave it running when you see `udtusb0 active`. Open a second Ubuntu terminal in the same folder for the transfer.

Run the commands below on **Ubuntu**. Paste the fresh block each one prints into **Mac Terminal**. The earlier `./scripts/usb-text.py` command also works for all file types. Old Mac blocks are specific to a previous transfer.

## Ubuntu → Mac

Replace the example path with your file.

```sh
./scripts/usb-file.py send "$HOME/Pictures/photo.jpg"
```

1. Copy the printed block into Mac Terminal.
2. When the Mac shows **Receiving**, press Enter on Ubuntu.
3. Look for **Verified on Mac**. The Mac confirms the save to Ubuntu and reveals the file in a new folder under `~/Downloads/`.

To have the Mac send a copy back for comparison, use `roundtrip`. Ubuntu compares the returned size and SHA-256 with the original and saves a separate `photo-returned.jpg` next to it.

```sh
./scripts/usb-file.py roundtrip "$HOME/Pictures/photo.jpg"
```

## Mac → Ubuntu

```sh
./scripts/usb-file.py receive
```

Paste the printed block into Mac Terminal and pick a file in the dialog. Ubuntu waits up to five minutes for the selection, verifies the copy, then prints the saved path. For example, choosing `clip.mov` saves `~/Downloads/clip.mov` on Ubuntu. If that name is taken, Ubuntu tries `clip-1.mov`, then `clip-2.mov`. Use `receive --to DIRECTORY` to choose an existing destination folder.

## What gets copied

- The file contents are copied byte for byte, including binary data. The receiver keeps the filename and extension. Only the filename travels from the Mac, never the folder path. A name beginning with a dot gets a visible `received` prefix, and very long or nonportable names may be shortened or adjusted.
- Copies are private to the receiving user and have no execute permission. The tool never runs a received program. On the Mac it reveals the file in Finder. File permissions, timestamps and extended attributes are outside the transfer.
- For a folder, multiple files or a macOS package such as an app bundle, make a ZIP archive first and send the ZIP. Select regular files directly. Symbolic links and device files are unsupported.

## Large files

The script streams data in chunks and checks the SHA-256 as it goes. The size limit applies to each file and can be raised or lowered for a single run. Put `--max-gib` **before** the transfer command. For example, these commands allow up to 256 GiB each.

```sh
./scripts/usb-file.py --max-gib 256 send "$HOME/Videos/clip.mp4"
./scripts/usb-file.py --max-gib 256 receive
./scripts/usb-file.py --max-gib 256 roundtrip "$HOME/Videos/clip.mp4"
```

- Use whole GiB. One GiB is 1,024 MiB. The receiver checks for the file size plus 64 MiB of free space. A round trip needs room for one additional copy on each computer. The destination filesystem must support the file size and hard links.
- Keep both machines awake and leave the source unchanged. Start the helper without `--seconds` for long copies. The setup timer covers the initial connection. A transfer can continue while data is moving.
- Watch the Ubuntu terminal for progress. The Mac may spend time computing a checksum before sending or confirming a large file. Wait for the save confirmation even when progress reaches 100%.

## If the cable comes out

Both computers read their source files without modifying them. A receiver checks the full file before creating the final name. A temporary file in the same folder allows it to publish the verified copy in one step without replacing anything. Ubuntu also syncs the file and directory. A failed write, incomplete transfer or checksum mismatch cannot produce a partial final file.

1. If a terminal is still waiting, press Ctrl+C. The Ubuntu helper releases its USB handles and [temporary TAP adapter](https://docs.kernel.org/networking/tuntap.html) on exit. The Mac listener also has a timeout.
2. Check the destination. A complete copy may already be there if the cable came out while the confirmation was traveling back. A successful first leg of a round trip remains saved on the Mac even if the return fails.
3. Reconnect, run `./scripts/usb-link.sh`, then run the transfer command again and paste the **new** block on the Mac. Each attempt uses a different identifier. An interrupted transfer restarts from the beginning. There is no automatic retry of the file over Wi-Fi.

For a planned disconnect, wait for the save confirmation and press Ctrl+C in the helper terminal. There is no shared drive to eject. An abrupt process kill or power loss can leave a hidden `.incoming-*` or `.usb-file-*.part` file. This protection covers interrupted copies. It cannot protect against physical damage to a connector or a failing drive.

## Other options

- Use `./scripts/usb-link.sh --seconds 600` for a ten-minute session. The helper needs an unused Apple USB networking interface, Linux TAP (`/dev/net/tun`) and IPv6. It leaves any attached kernel driver in place.
- If the adapter name changes, put `--interface udtusb1` before `send`, `receive` or `roundtrip`, using the name the helper printed.

## Test without a Mac

Run from the project folder as a regular user. The shell integration tests use `shasum`, Perl and local IPv6 loopback. They run the generated listener, substitute a test file chooser, Finder and a scoped loopback address, and transfer generated content only. Use `TEST_SHELL=zsh` to run them with zsh when available.

```sh
cargo test --release --locked --manifest-path usb-ncm/Cargo.toml
python3 -B tests/test_usb_text.py -v
```

To also test a binary file one byte over 4 GiB, choose a local disk with at least 13 GiB free for the three temporary files. For example, use the current project folder.

```sh
TMPDIR="$PWD" USB_TEST_LARGE=1 python3 -B tests/test_usb_text.py ShellTests.test_four_gib_roundtrip -v
```

The simulated USB errors and dropped connections exercise both directions. Large transfers on real hardware and physical hot unplug with this revision still need a separate test.

# USB file and folder transfers between Ubuntu and macOS

## Before you plug in

- Use one dry, undamaged **USB-C to USB-C data cable** from the manufacturer or a [USB-IF certified cable](https://usb.org/cable_connector) suited to both computers. Connect directly. For this setup, avoid docks, hubs, splitters, power injectors and adapters. Never join the computers with a passive USB-A to USB-A cable.
- Check both connectors and ports for damage, liquid or debris. If a connector gets unusually hot, you smell burning or either computer warns about power, stop using the connection. Disconnect only if safe and follow the [manufacturer’s safety guidance](https://support.apple.com/guide/macbook-pro/apd9b8f7aa11/mac). Do not test a suspect cable on another device.
- **Stopping a transfer does not switch off USB power.** The hardware manages [USB power negotiation](https://usb.org/usb-charger-pd) and one computer may charge the other. Power can flow before the app sees a data link. Software cannot inspect wiring or insulation, measure cable temperature, or certify a cable.

## Desktop app

Open [USB Direct Transfer](DESKTOP.md) on both computers and plug in the cable. Two new installations automatically remember the first computer connected directly over USB 2, USB 3 or Thunderbolt. Use your own computers for that first connection. Choose files or folders on either computer to send them to the other. No code, script, Wi-Fi, router or internet connection is needed for this setup.

Use **Add to queue** to [line up transfers](DESKTOP.md#queue-transfers) before connecting or while another transfer is running. In the terminal, start `usb-transfer pair --to "$HOME/Downloads"` on each computer. Once paired, each `send` command queues a separate batch for approval.

## Standalone USB scripts

Send **files and whole folders together** in either direction over a USB-C cable. The terminal workflow supports any regular file type. The default is **64 GiB per file**, adjustable with `--max-gib` on Ubuntu.

**Use non-sensitive files and a trusted Mac.** The receiver checks the SHA-256 checksum for copying errors. The connection uses plain TCP without encryption or device authentication.

## Which cable works?

Use a direct **USB-C to USB-C data cable**. The Apple USB-C Charge Cable worked both ways on the tested MacBook Pro and Ubuntu PC at a negotiated USB 2 speed of 480 Mbps. No Thunderbolt connection was needed.

| Cable | What to expect |
| --- | --- |
| Apple [60 W](https://www.apple.com/shop/product/mw493am/a/60w-usb-c-charge-cable-1-m) or [240 W](https://www.apple.com/shop/product/myqt3am/a/240w-usb-c-charge-cable-2-m) USB-C Charge Cable | Apple specifies USB 2 data for both. Wattage describes charging power. |
| USB-C data cables rated for USB 3.0 or USB 3.2 | The desktop app detects USB 3 links at 5, 10 or 20 Gbps when the Mac exposes its USB network adapter at that speed. If the connection negotiates 480 Mbps, the app keeps its USB 2 settings. |
| Other data cables, including [USB4](https://www.usb.org/usb4) cables with USB 2 support | They can carry the USB 2 connection when the Mac exposes its USB network adapter. |
| Thunderbolt cable with USB data support | Optional. If the computers negotiate a Thunderbolt network instead, this USB helper will not see an Apple USB device. |
| Power-only cable, USB data blocker, MagSafe or Lightning | Cannot provide this USB-C network link. |

The speed on the package is an upper bound. The ports, Mac device mode and cable determine the actual connection. Check with `./scripts/usb-link.sh --check` **before** starting the helper. It inspects the device without claiming it. The supported Apple USB IDs are `05ac:1902`, `05ac:1903` and `05ac:1905`. Only `05ac:1902` has been tested here.

### What the USB checks cover

On Ubuntu the app and helper require a directly attached, authorized Mac for USB networking. A hub in the USB path, even a built-in hub, can require using another port. Where Linux exposes the [USB-C roles](https://raw.githubusercontent.com/torvalds/linux/master/Documentation/ABI/testing/sysfs-class-typec), Ubuntu must be the data host. Either computer can supply power.

The app and helper check the [Linux overcurrent counters](https://raw.githubusercontent.com/torvalds/linux/master/Documentation/ABI/testing/sysfs-bus-usb) for the selected port and its paired USB 2 or USB 3 port when available. They refuse to start or stop the data link if either count is positive, invalid or becomes unreadable. A count can come from an earlier device. Inspect the cable and ports before using a different port. The app never resets a counter, changes charging settings or forces a role swap.

If the kernel exposes no counter, the report says monitoring is unavailable and transfers can still proceed. A zero count only describes events the system recorded. These checks apply to Ubuntu USB networking. macOS and Thunderbolt/USB4 networking rely on their own hardware and operating system protections.

## Start the USB link on Ubuntu

Connect an unlocked Apple silicon Mac directly to Ubuntu with a USB-C data cable. Keep the Mac awake and allow the USB accessory if prompted. The tested setup used Ubuntu 26.04, a MacBook Pro (`05ac:1902`) and an Apple USB-C Charge Cable.

Ubuntu needs Python 3.10+, `iproute2`, `iputils-ping`, a current stable Rust toolchain with Cargo, and a C compiler. Keep `scripts/usb-mac.pl` alongside the Ubuntu scripts. The Mac uses zsh or bash, `/usr/bin/perl` with its core modules, `osascript` for the file picker, and standard macOS utilities. Use a local destination that supports hard links and directory renames, such as ext4 or APFS.

Run this from the repository folder as a regular user.

```sh
./scripts/usb-link.sh
```

The script builds the [Ubuntu USB helper](usb-ncm/), checks the USB connection before requesting `sudo`, then repeats the checks before claiming the interfaces. The helper drops administrator privileges before forwarding traffic and monitors the port while running. It does not install a kernel module, mount either computer's drive, or change Wi-Fi settings. Leave it running when you see `udtusb0 active`. Open a second Ubuntu terminal in the same folder for the transfer.

Run the commands below on **Ubuntu**. Paste the fresh block each one prints into **Mac Terminal**. The earlier `./scripts/usb-text.py` command also works for all file types. Old Mac blocks are specific to a previous transfer.

## Ubuntu → Mac

Give `send` one or more paths. You can mix files and folders. Quote each path that contains spaces.

```sh
./scripts/usb-file.py send "$HOME/Pictures/photo.jpg" "$HOME/Documents/Project A" "$HOME/Videos/clip.mp4"
```

1. Copy the entire printed block into Mac Terminal, including the final line.
2. When the Mac shows **Receiving over USB**, press Enter on Ubuntu.
3. Wait for **Verified on Mac**. Finder reveals the result in a new `~/Downloads/USB-…` folder. Each selected item is at the top level of that folder.

To verify a copy in both directions, use `roundtrip`. The Mac keeps its copy, then sends back the same selection. Ubuntu checks the file contents, names and folder structure against what it sent.

```sh
./scripts/usb-file.py roundtrip "$HOME/Documents/Project A" "$HOME/Pictures/photo.jpg" --to "$HOME/Downloads"
```

The returned batch goes into a new `USB-returned-…` folder. One returned file gets a `-returned` suffix before its extension. Without `--to`, the return goes next to the first selected item.

## Mac → Ubuntu

```sh
./scripts/usb-file.py receive
```

Paste the block into Mac Terminal. In the picker, hold **Command (⌘)** and click the files and folders you want, then click **Send**. Ubuntu waits up to five minutes for the selection and prints the verified destination. If you cancel the picker, press Ctrl+C in the waiting Ubuntu terminal.

- One file keeps its name under `~/Downloads`. If `clip.mov` exists, Ubuntu tries `clip-1.mov`, then `clip-2.mov`.
- A folder or several items go into a new `~/Downloads/USB-…` directory. A folder named `Project A` arrives as `USB-…/Project A`, including its subfolders.
- Use `receive --to DIRECTORY` to choose an existing destination folder on Ubuntu.

## What gets copied

- The scripts stream regular files and directories directly. No ZIP or temporary archive is needed. Empty files, empty directories and **hidden contents inside selected folders** are included. Review the selection for private files such as `.env` before sending.
- Only the selected names and their relative structure travel with the data. Two selected items with the same top-level name are numbered. A selected top-level dotfile gets a visible `received` prefix. Nested dotfiles keep their names.
- Both directions preserve Unicode spaces, including the narrow space before AM or PM in Mac screenshot names. The scripts replace line breaks and text direction controls with underscores. Other nonportable names may be adjusted or refused. If two entries collide on the destination filesystem, the batch stops without replacing any existing data.
- Symbolic links, sockets, named pipes and device nodes stop the selection. The scripts do not follow links to files outside a selected folder. Received files are private and have no execute permission. The scripts copy file bytes, without timestamps, permissions, resource forks or extended attributes.
- The receiver checks each SHA-256 and a combined checksum of the ordered names, parent directories, sizes and file hashes. It also checks for edits during the copy and unexpected items in the staging folder before making the selection visible. A single file can still be transferred with the same commands.

## Shorter Mac commands for repeat use

The default command includes the full [Mac helper](scripts/usb-mac.pl), so nothing needs to be installed. For shorter commands, first put an unchanged copy of that file at `~/Downloads/usb-mac.pl` on the Mac. You can transfer it once with `./scripts/usb-file.py send scripts/usb-mac.pl`, then move it from its new `USB-…` folder into Downloads.

Use `--mac-helper` before any transfer command on Ubuntu. The short Mac command checks the local helper's SHA-256 before running it. If the version changes, use the full command again or update the local copy.

```sh
./scripts/usb-file.py --mac-helper receive
```

## Large files

The script streams data in chunks and checks the SHA-256 as it goes. The size limit applies to each file and can be raised or lowered for a single run. Put `--max-gib` **before** the transfer command. For example, these commands allow up to 256 GiB each.

```sh
./scripts/usb-file.py --max-gib 256 send "$HOME/Videos/clip.mp4"
./scripts/usb-file.py --max-gib 256 receive
./scripts/usb-file.py --max-gib 256 roundtrip "$HOME/Videos/clip.mp4"
```

- Use whole GiB. One GiB is 1,024 MiB. The receiver checks for the combined size plus 64 MiB of free space. Leave additional space for filesystem overhead with many small files. A round trip needs room for one extra copy on each computer. A selection can contain up to 1,000,000 entries, counting files and folders.
- Keep both machines awake and leave the source unchanged. Start the helper without `--seconds` for long copies. The setup timer covers the initial connection. A transfer can continue while data is moving.
- Watch the Ubuntu terminal for item and byte progress. Wait for the save confirmation even when progress reaches 100%.

## If the cable comes out

Both computers read the sources without modifying them. An incoming batch stays in a private staging directory until it is complete. If a later file fails, earlier files in that batch are discarded too. A verified batch is published together in a new directory.

The Ubuntu and Mac scripts skip the desktop app’s private `usb-direct-transfer/pairing` folder and its marked `.usb-direct-transfer` recovery folders when copying a larger folder. Selecting one of these folders or a file inside it directly stops the transfer.

1. If a terminal is still waiting, press Ctrl+C. The Ubuntu helper releases its USB handles and [temporary TAP adapter](https://docs.kernel.org/networking/tuntap.html) on exit. The Mac listener also has a timeout.
2. Check the destination. A complete copy may already be there if the cable came out while the confirmation was traveling back. A successful first leg of a round trip remains saved on the Mac even if the return fails.
3. Reconnect, run `./scripts/usb-link.sh`, then run the transfer command again and paste the **new** block on the Mac. Each attempt uses a different identifier. An interrupted transfer restarts from the beginning. There is no automatic retry of the file over Wi-Fi.

For a planned disconnect, wait for the save confirmation and press Ctrl+C in the helper terminal. There is no shared drive to eject. An abrupt process kill or power loss can leave a hidden `.usb-incoming-*` directory. This protection covers interrupted copies. It cannot protect against physical damage to a connector or a failing drive.

## Other options

- Use `./scripts/usb-link.sh --seconds 600` for a ten-minute session. The helper needs an unused Apple USB networking interface, Linux TAP (`/dev/net/tun`) and IPv6. It leaves any attached kernel driver in place.
- If the adapter name changes, put `--interface udtusb1` before `send`, `receive` or `roundtrip`, using the name the helper printed.

## Test without a Mac

The [Linux workflow](https://github.com/harshakrishna15/usb-direct-transfer/actions/workflows/linux.yml) checks Rust formatting, runs Clippy and tests the app, USB helper and transfer scripts on Ubuntu. The large-file tests are opt-in.

Run from the project folder as a regular user. The shell integration tests use `shasum`, Perl and local IPv6 loopback. They run the generated listener, substitute a test file chooser, Finder and a scoped loopback address, and transfer generated content only. Use `TEST_SHELL=zsh` to run them with zsh when available.

```sh
cargo test --release --locked --manifest-path usb-ncm/Cargo.toml
python3 -B tests/test_usb_text.py -v
```

To test a mixed selection with a binary file one byte over 4 GiB, an empty folder and a separate text file, choose a local disk with at least 13 GiB free for the test copies. For example, use the current project folder.

```sh
TMPDIR="$PWD" USB_TEST_LARGE=1 python3 -B tests/test_usb_text.py ShellTests.test_four_gib_roundtrip -v
```

The simulated USB errors and dropped connections exercise both directions. Large transfers on real hardware and physical hot unplug with this revision still need a separate test.

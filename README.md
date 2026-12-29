# USB Direct Transfer

Send files and folders in either direction between two computers over a direct USB-C network link. The CLI and desktop app use the same encrypted protocol and can pair with each other.

An Apple silicon Mac can expose a USB network adapter to a Linux PC over an ordinary [Apple USB-C Charge Cable](https://support.apple.com/en-us/111750) with USB-C connectors at both ends. The USB 2 link runs at up to 480 Mbit/s before overhead. This path works independently of Thunderbolt. Two computers that only act as USB hosts cannot use it. The app pins connections to recognized direct USB or Thunderbolt/USB4 interfaces and ends the session if the selected link disappears.

Windows support depends on a working USB network adapter for the Mac. [Check Windows compatibility](#check-windows-compatibility) before pairing. The temporary `usb-ncm` helper runs on Linux only.

## Build

Use a current stable Rust toolchain and a C compiler on each machine.

```sh
cargo build --locked --release --bin usb-transfer
cargo build --locked --release --features gui --bin usb-transfer-gui
# Linux only, for Macs the installed cdc_ncm driver cannot handle
cargo build --locked --release --bin usb-ncm
```

The desktop app shares the **Receive**, **Send**, and **Settings** layout on macOS and Linux. After building the GUI on a Mac, package and open it with:

```sh
./scripts/package-macos.sh
open "target/release/USB Direct Transfer.app"
```

The [macOS desktop workflow](https://github.com/harshakrishna15/usb-direct-transfer/actions/workflows/macos.yml) also builds a ZIP for Apple silicon Macs. Download it from the successful run’s **Artifacts** section. The bundle uses an ad hoc signature for testing. Building locally is an option if macOS blocks the downloaded bundle.

On Linux, run `./target/release/usb-transfer` or `./target/release/usb-transfer-gui`. The prebuilt Linux x64 test binaries require glibc 2.34 or newer. The Linux app uses `ip` from `iproute2`. The Linux GUI uses OpenGL and the XDG Desktop Portal file chooser provided by your desktop session. Run the app as a regular user.

## Check the Linux cable driver

Plug the Mac directly into the Linux computer using the Apple cable. Keep the Mac awake and unlock it to respond to a USB accessory prompt if one appears. On Linux, check the USB device and its driver.

```sh
uname -r
lsusb -d 05ac:
lsusb -t
./target/release/usb-transfer doctor
```

Look for the Mac's Apple USB ID in `lsusb`, `Driver=cdc_ncm` in `lsusb -t`, and a ready cable interface in `doctor`. A rate of `480M` in the USB tree is USB 2.0 High-Speed. Upstream Linux 7.3 includes the Mac `05ac:1902` and `05ac:1905` entries. The `05ac:1903` entry was added separately. Distribution kernels can backport these entries, so check the driver on the actual computer. [Linux 7.3 driver](https://github.com/torvalds/linux/blob/v7.3/drivers/net/usb/cdc_ncm.c) · [MacBook Air 1903 support](https://github.com/torvalds/linux/commit/a8d0451967fc0a34c4b0c21368986a81b4e14862)

If Linux lists the USB device but the cable adapter is missing, `modinfo -F alias cdc_ncm` can show which Apple IDs the installed module matches. An alias includes both the vendor and product, such as `v05ACp1902`. If the adapter exists but is down, enable it in the Linux network settings. Once both computers have usable addresses on the cable, begin pairing. The manual address setup below also works for Mac ↔ Linux.

### Use the charging cable without installing a kernel module

If `doctor` sees the Mac at 480 Mbit/s and reports that the stock driver cannot attach, run the following on Linux. Keep the Mac awake and allow the connection if macOS prompts you. The first command inspects the USB descriptors without changing anything.

```sh
./target/release/usb-ncm --check
sudo ./target/release/usb-ncm
```

Leave that terminal open. The helper claims one unused Mac USB networking pair, creates a temporary Linux TAP adapter such as `udtusb0`, then drops administrator privileges before forwarding traffic. It leaves the installed kernel modules, Secure Boot, firewall and Wi-Fi settings alone. Stop it with Ctrl+C or unplug the cable. For a timed test add `--seconds 600`. Only the helper needs sudo.

In another terminal run `./target/release/usb-transfer doctor`. Look for a ready **USB · usb-ncm** interface with a link-local IPv6 address starting with `fe80::`. Open the normal app on both computers and pair. In **Settings → Manual pairing**, you can select just the cable interface and leave the peer address blank for discovery. To pin the CLI to USB, substitute the local interface names reported by `doctor` on each computer and use an existing destination folder.

```sh
# Linux
./target/release/usb-transfer pair --interface udtusb0 --to "$HOME/Downloads"
# Mac, from the folder containing the app. The en number varies.
"./USB Direct Transfer.app/Contents/MacOS/usb-transfer" pair --interface en3 --to "$HOME/Downloads"
```

To watch incoming and outgoing bytes on the Mac, run `netstat -ib -I en3 -w 1` with the Mac's USB interface name. On Ubuntu the helper prints cumulative USB byte counts every ten seconds. These include protocol traffic. Check the app's completion message to verify a file was saved. For an independent checksum, compare `sha256sum "path/to/file"` on Linux with `shasum -a 256 "path/to/file"` on the Mac.

The helper requires Linux usbfs, `/dev/net/tun`, iproute2 and IPv6. It accepts the Apple NCM layout on `05ac:1902`, `05ac:1903` and `05ac:1905`. The first pair (interfaces 0 and 1) was tested with a MacBook Pro `05ac:1902` at 480 Mbit/s on Ubuntu 26.04. Use `--second` only if you need the other pair (2 and 3). The helper refuses to detach a driver already using the chosen interfaces. It carries link-local IPv6 neighbor discovery, echo tests and the app's UDP 48394 and TCP 48393 traffic. Use IPv6 for manual pairing with this helper. The IPv4 instructions below apply to native network adapters.

In a 32 MiB TCP test with an Apple USB-C charging cable on that setup, Linux sent at 27.3 MiB/s and received at 32.6 MiB/s. The file's SHA-256 matched on both computers and after the return trip. These are single-run measurements using macOS netcat. Encrypted app throughput can differ.

### Send a text file with Mac Terminal

Use this demo with a trusted Mac and a **non-sensitive UTF-8 `.txt` file up to 8 MiB**. It uses plain TCP and SHA-256 over the cable. Use the [paired app](#connect-and-transfer) for encryption, folders and larger files. Close other pairing or transfer sessions before the demo.

Leave `sudo ./target/release/usb-ncm` running on Linux. Run the following commands as a regular user in a second Linux terminal from the project folder. The script needs Python 3.10 or newer, `ip` and `ping`. The Mac uses its built-in Terminal tools.

**Mac to Linux**

```sh
python3 scripts/usb-text.py receive
```

Paste the printed block into Mac Terminal and choose the file in the dialog. Linux waits up to five minutes, checks the size and SHA-256, then prints the saved path. Look in `~/Downloads/from-mac.txt` on Linux. Existing files are preserved by adding a number to the new name. Use `receive --to DIRECTORY` for another existing folder.

**Linux to Mac and back**

```sh
python3 scripts/usb-text.py roundtrip "$HOME/Documents/note.txt"
```

Substitute the path to your text file. Paste the printed block into Mac Terminal. When the Mac prints **Receiving**, press Enter in the Linux terminal. The Mac saves a copy under `~/Downloads/USB-XXXXXX/`, verifies it and sends it back. Linux compares the returned bytes with the original and saves a separate `note-returned.txt` alongside it.

If the helper reports a different adapter, put `--interface udtusb1` before the subcommand, using the actual adapter name. If you reconnect or restart the helper, run the script again to get a fresh Mac command. To cancel, press Ctrl+C in each waiting terminal. Stop the helper with Ctrl+C when finished.

### Live connection diagnostics

The desktop app shows cable status in **Send** and **Receive**. Open **Settings → Connection diagnostics** for live checks, **Connection activity**, and **Copy report**. On Linux, the checks cover Mac and Thunderbolt detection, driver binding, the network adapter, carrier, and usable IP addresses.

For the same diagnostic in a terminal:

```sh
./target/release/usb-transfer doctor --watch --seconds 60 --report /tmp/usb-connection-report.txt
```

Omit `--seconds` to watch until Ctrl+C. `--report` saves the latest snapshot and up to 80 activity entries whenever the report changes. A peer address supplied with `--watch` is probed once at startup. On Linux, USB detection works even when network inspection fails; unavailable checks are marked **Unknown**. The report includes recent kernel USB/Thunderbolt history when accessible, omits USB serial-number lines, and distinguishes phones from the known Mac USB product IDs. A historical phone connection is evidence of that earlier USB data connection, rather than detection of the currently connected Mac. Changes shorter than the one-second sampling interval may only appear in kernel history. Idle controller suspension is reported as context and does not by itself establish the cause of a connection problem.

### Ubuntu 26.04 LTS with the generic 7.0 kernel

Skip this section when using `usb-ncm`. If you prefer a kernel driver and your Mac enumerates as `05ac:1902`, `05ac:1903`, or `05ac:1905` but your running kernel has no matching `cdc_ncm` alias, the build helper can backport the upstream device entries to the matching Canonical module. This keeps your existing Ubuntu install and kernel. The helper builds locally as a regular user. Canonical's TPM-backed full-disk encryption installation uses a kernel snap that restricts out-of-tree modules. [Canonical module rebuild guide](https://ubuntu.com/kernel/docs/how-to/develop-customise/build-kernel-module/) · [Ubuntu 26.04 kernel snap limitations](https://documentation.ubuntu.com/release-notes/26.04/changes-since-previous-interim/)

For the standard Ubuntu generic kernel, install the build dependencies and fetch source for the installed module package. Run `apt source` with Ubuntu source repositories enabled. Use the extracted directory reported by `apt source` in the final command.

```bash
kernel=$(uname -r)
sudo apt update
sudo apt install build-essential dpkg-dev dkms kmod python3 "linux-headers-$kernel"
source_version=$(dpkg-query -W -f='${source:Version}' "linux-modules-$kernel")
source_work=$(mktemp -d)
(cd "$source_work" && apt source "linux=$source_version")
bash scripts/ubuntu-26.04-cdc-ncm.sh "$source_work/linux-7.0.0"
```

The helper checks that the Ubuntu source version and headers match the running kernel. Its output is under `target/ubuntu-26.04-cdc-ncm/$kernel` unless you supply a destination. The output includes the patched module source, a DKMS configuration locked to that kernel, and a build of `cdc_ncm.ko` with all six Mac control-interface aliases.

To install the backport, let Ubuntu DKMS build and sign it. If Ubuntu prompts you to enroll its local Machine Owner Key (MOK), complete enrollment at the next reboot with Secure Boot enabled. [Ubuntu DKMS manual](https://manpages.ubuntu.com/manpages/resolute/man8/dkms.8.html) · [Ubuntu Secure Boot module signing](https://documentation.ubuntu.com/security/security-features/platform-protections/secure-boot/)

```bash
module_dir="$PWD/target/ubuntu-26.04-cdc-ncm/$kernel"
sudo dkms install "$module_dir" -k "$kernel"
modinfo -k "$kernel" -F filename cdc_ncm
modinfo -k "$kernel" -F signer cdc_ncm
```

After rebooting, plug in the Mac and check `lsusb -t` and `usb-transfer doctor`. For rollback, use `dkms status -m usb-direct-transfer-cdc-ncm` to find the installed package version, then run `sudo dkms remove -m usb-direct-transfer-cdc-ncm -v VERSION -k "$(uname -r)"` and reboot. DKMS restores the stock module. Kernel updates have their own module directory. Check the installed driver again after an update, and rebuild against the new kernel's matching source if the Apple ID is still missing.

## Check Windows compatibility

The app can send and receive through a recognized Windows network adapter. This project has verified the Apple charging cable on Ubuntu and macOS. Windows hardware validation is still pending. The Linux helper and its text demo cannot set up a Windows link.

Windows 11 includes [Microsoft's USB NCM driver](https://learn.microsoft.com/en-us/windows-hardware/drivers/usbcon/supported-usb-classes). The tested MacBook Pro presents USB ID `05ac:1902` with no interrupt endpoint on either control interface. [An independent Windows test with this ID](https://github.com/HexBen123/apple-ncm-tap-windows/blob/main/README.md#read-only-baseline) found that Windows detected the USB device but failed to create a working network adapter.

With the Mac awake and connected, run these read-only commands in Windows PowerShell. They report the supported Mac USB IDs without printing device serial numbers.

```powershell
$mac = '^USB\\VID_05AC&PID_190[235](?:[&\\]|$)'
Get-PnpDevice -PresentOnly | Where-Object InstanceId -Match $mac | Format-Table Status, Class, FriendlyName
Get-NetAdapter -IncludeHidden | Where-Object PnPDeviceID -Match $mac | Format-Table Name, Status, InterfaceDescription
```

If the first command lists USB devices but the second shows no matching network adapter, Windows needs a compatible driver before this app can transfer files over the cable. If a matching adapter is **Up**, run `usb-transfer.exe doctor` to check for a usable address, then try pairing and verifying a small file in each direction. An **Up** status alone does not establish peer connectivity.

## Connect and transfer

1. Connect both computers directly using the cable. Run `usb-transfer doctor` or open **Settings → Connection diagnostics** in the app if the cable status needs attention.
2. Start `usb-transfer pair --to "/path/to/receive-folder"` on both machines, or open both apps and choose **Pair**. The CLI folder must already exist. In the app, choose the destination when reviewing an incoming batch.
3. Compare the pairing code on both screens. Approve on both computers only if the codes match. Pair again after unplugging or restarting.
4. On either side, choose the files or folders to send. In the CLI use `send PATH...` with double quotes around paths containing spaces. In the app, drop items into the window or use **Add items** on the **Send** screen to choose files and folders together.
5. Review and approve the batch on the receiving side. The result lists renamed and skipped items. Existing items are preserved.

For manual pairing, open **Settings → Manual pairing**, select the cable interface, and enter the other computer's cable IP on **both** sides. In the CLI, use `pair --interface NAME --peer ADDRESS --to DIR`. You can omit the suffix from an IPv6 link-local address because the app uses your local cable interface to scope it. `doctor --interface NAME --peer ADDRESS` can probe the link while the other computer is waiting to pair.

If the cable adapters are up but lack addresses on a shared subnet, assign distinct unused private IPv4 addresses to the cable adapters, for example `192.168.77.1` and `192.168.77.2` with subnet mask `255.255.255.0`. Leave the gateway blank on those adapters and use the assigned peer addresses for manual pairing. Allow Local Network access on the Mac if prompted.

Discovery uses link-local multicast on UDP 48394. Pairing and the diagnostics probe use TCP 48393. If discovery stalls on Linux, pairing and benchmarks can try an outbound connection to a single peer the system already knows on that cable. If a firewall exception is still needed, scope it to the app and the direct cable interface.

If the pairing port is in use, a new attempt waits for it to become free. This applies to the desktop app and terminal commands. You can cancel the waiting attempt while the other session continues.

## Retry or discard

The transfer bar shows the bytes copied and estimates the time remaining once data starts moving. **Cancel transfer** stops the cable session and retains staged data on the destination drive, just as unplugging does. Pair again, send the same unchanged paths in the same order, and approve the same destination. The receiver verifies completed files before reusing them. When both apps support checkpoints, retrying an interrupted large file resumes at its last verified checkpoint. A received folder only appears in the destination after all of its files verify.

Open **Settings → Saved transfers** to review interrupted transfers for the selected save folder. Use **Retry last transfer** on the sending computer to resend the last batch from the open app. In the CLI, use `pending` and `discard ID` within a paired session, or run `usb-transfer pending --to DIR` and `usb-transfer discard ID --to DIR` separately. Discard removes the local staging data for that batch.

## Verification

```sh
cargo test --locked --all-features
cargo test --locked --release encrypted_loopback_transfers_a_file_larger_than_four_gib -- --ignored
```

The encrypted integration tests use localhost. The large-file test uses a 4 GiB sparse source and writes a full copy to the temporary directory.

On the Mac and Linux hardware, verify CLI transfers in both directions over the actual charging cable first. Include a batch of files and folders, conflicting and Unicode names, and a file larger than 4 GiB. Leave Wi-Fi on during an unplug test, confirm the session ends, and check that a retry after restarting the app reuses verified staged data. For desktop verification, repeat the workflow with both apps and pair the GUI with the CLI in both directions.

For a raw TCP baseline, run `usb-transfer bench --mib 512` on both peers with the same size, adding the same interface and peer options as for pairing if needed. Compare the directional MiB/s with a large encrypted, verified file copy on the same cable, using fast local storage. Use 80% of the raw baseline as a tuning reference.

The Apple silicon download includes the terminal tool inside the app. From the folder containing the app, run `"./USB Direct Transfer.app/Contents/MacOS/usb-transfer" bench --mib 512` on the Mac.

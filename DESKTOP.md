# USB Direct Transfer for Ubuntu and macOS

Send files and folders in either direction over USB or Thunderbolt. The desktop app sets up the connection when you choose **Pair**. Leave **Settings → Manual pairing** on **Automatic**. You can skip the USB setup script and the Mac Terminal commands.

## Pair the computers

1. Connect the unlocked Mac directly to Ubuntu with a USB-C data cable. Keep the Mac awake and allow the accessory if macOS asks.
2. Open **USB Direct Transfer** on both computers. Choose **Pair** on each. You can start on either side.
3. If Ubuntu asks to run **usb-ncm**, approve the request in the system dialog. The app continues automatically. Allow local network access on the Mac if prompted.
4. Compare the pairing codes on both screens. Approve on both computers only if the codes match.
5. On the sender, use **Send → Add items** or drag files and folders into the app. On the receiver, review the selection and choose a save folder before accepting.

The app uses an encrypted session and verifies the received files. To change cables, choose **Disconnect** and pair again. If the cable comes out, the session ends. The app keeps verified data for retries and never moves a session to Wi-Fi. Pair again and retry the same selection into the same destination to reuse saved progress.

## What the app detects

| Connection | What happens when you choose Pair |
| --- | --- |
| Thunderbolt or USB4 networking | The app prefers a ready Thunderbolt network on both machines. It uses the operating system’s adapter directly. |
| Apple USB-C Charge Cable with USB 2 data | Ubuntu identifies the Mac at 480 Mbit/s and displays **USB 2**. macOS identifies its Apple USB network adapter and displays **USB**. |
| A supported Mac with no active USB driver | Ubuntu waits briefly for Thunderbolt, checks the Mac’s USB interfaces, then asks for permission to create a temporary adapter. |
| A working native USB adapter or a verified temporary adapter | The app reuses that link. It leaves adapters it did not start alone when you disconnect. |
| No data link | Pair waits up to two minutes for setup. Choose **Cancel** to stop. A power-only cable cannot provide a connection. |

The connector shape alone does not determine the link. USB mode requires a Mac exposing Apple USB networking. Ubuntu recognizes Apple product IDs `05ac:1902`, `05ac:1903` and `05ac:1905`. The original USB cable tests used a MacBook Pro with `05ac:1902`. The speed is the negotiated link rate. File transfers include protocol and disk overhead.

Ubuntu uses its normal desktop authorization dialog through `pkexec`. Only the USB helper needs elevation. It claims an unused USB networking pair, creates a temporary TAP adapter and drops administrator privileges before forwarding traffic. It installs no kernel module. Canceling, disconnecting, quitting or unplugging terminates an app-managed link. A new session may require approval again.

## Get the app

**Apple silicon Mac** — Open the latest successful [macOS desktop build](https://github.com/harshakrishna15/usb-direct-transfer/actions/workflows/macos.yml) and download the Apple silicon ZIP under **Artifacts**. Unzip it and open **USB Direct Transfer.app**. The test build is ad hoc signed. You can also build from source.

**Ubuntu** — Launch `usb-transfer-gui` as a regular user. Keep the matching `usb-ncm` executable in the same directory. Ubuntu needs `iproute2`, OpenGL and a desktop file chooser. Automatic USB setup also needs IPv6, Linux TAP, `pkexec` and a desktop polkit authentication agent. The optional fallback for a pre-existing script adapter uses `iputils-ping`.

To build from the project folder with a current stable Rust toolchain and C compiler, run this once on each platform you want to build.

```sh
cargo build --locked --release --features gui --bins
```

On Ubuntu, launch `target/release/usb-transfer-gui`. On macOS, create and open the application bundle.

```sh
./scripts/package-macos.sh target/release/usb-transfer-gui target/release/usb-transfer
open "target/release/USB Direct Transfer.app"
```

## Troubleshooting

- **Settings → Connection diagnostics** shows the interfaces, recent connection changes and available addresses. `target/release/usb-transfer doctor` provides a read-only report. Neither starts a helper.
- If a USB permission prompt is dismissed, choose **Pair** to try again. If another transfer script is using the cable, finish that transfer and stop its helper before pairing.
- If discovery stalls, check the firewall on the cable interface. Discovery uses UDP 48394 and pairing uses TCP 48393. The temporary adapter carries only link-local IPv6 neighbor discovery, echo tests and the app’s discovery and session traffic.
- Use **Settings → Manual pairing** only to pin an existing adapter or enter a peer address. **Reset to automatic** restores automatic cable setup.
- The terminal app supports the same encrypted pairing with `target/release/usb-transfer pair --to "$HOME/Downloads"` on each computer. The separate Python file script uses a different, unencrypted protocol.

## Verification

Run `cargo test --locked --release --all-features` for the app and USB helper tests. To include the separate large-file test, run `cargo test --locked --release --lib encrypted_loopback_transfers_a_file_larger_than_four_gib -- --ignored`.

For a hardware check, start with the Apple charging cable and no helper running. Pair, compare codes and send a small test folder in each direction. Verify that the temporary adapter disappears after disconnect. Repeat with a Thunderbolt cable and confirm the app shows Thunderbolt without a USB authorization prompt.

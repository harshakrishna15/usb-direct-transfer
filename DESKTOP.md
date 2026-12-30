# USB Direct Transfer for Ubuntu and macOS

Choose files or folders on either computer. The app sends them directly to the other computer over the cable. Both apps use the same **Transfers** screen. No script, Wi-Fi, router or internet connection is required.

## Plug in and connect

**Use your own computers for the first connection.** Two fresh installations trust the first compatible computer they meet over the direct cable. There is no code to enter or compare during this first connection.

1. Open the updated app on both computers. Leave **Settings → Pairing mode** on **Automatic**.
2. Connect the unlocked Mac directly to Ubuntu with a USB-C data cable or Thunderbolt cable. The apps connect and remember each other automatically. If the cable is already plugged in, just open both apps.
3. Allow the accessory and local network access on macOS if prompted. For USB 2, Ubuntu may ask you to authorize **usb-ncm** in the system dialog. The app continues automatically.

## Send either way

1. Click **Choose files** or **Choose folders** to browse with your system’s file picker. You can select several items or drop files and folders together into the window, even before connecting.
2. Review the list. If two items have the same name, the app shows their folders underneath. Use **Add files** or **Add folders** to include more items, **×** to remove one, or **Clear all** to start over.
3. Once connected, click **Send to Mac** on Ubuntu or **Send to Ubuntu** on the Mac.
4. On the other computer, review the incoming items and total size. Click **Save folder** to change where they’ll go. The app starts with Downloads when available and remembers your choice.
5. Click **Accept transfer** or **Decline**. After receiving, click **Open folder** to see your files.

| Action | Ubuntu | macOS |
| --- | --- | --- |
| Choose or add files | Ctrl+O | Command+O |
| Choose or add folders | Ctrl+Shift+O | Command+Shift+O |
| Open Settings | Ctrl+, | Command+, |
| Return from Settings or cancel the picker | Esc | Esc |

Canceling the picker leaves the list unchanged. Each transfer needs approval, even for remembered computers. The app encrypts transfers and verifies received files. If a transfer stops, review the list and send it again to the same save folder to reuse verified progress. The receiver can see partial copies in **Settings → Interrupted transfers**. The app never switches an active transfer to a different link.

## Reconnect and forget

Both apps recognize the same partner over USB 2 or Thunderbolt. Each user account remembers one other computer. The app stores its private TLS key, certificate and the fingerprint of the other computer’s certificate in a private file under its application data directory. Keep that file private. On later connections the apps check both certificates before exchanging any file offers.

Choose **Disconnect** to stop. To reconnect, plug the cable in again or choose **Connect** on both computers. To remove the saved pairing, disconnect and open **Settings → Remembered computer → Forget computer**. Forget on both sides to start a fresh automatic pairing.

If either computer already remembers a different identity, the apps require matching codes before accepting the change. Only approve a replacement you intended. An older app, the command-line tool or a manually configured first connection can also require code comparison.

## What the app detects

The USB 2 path uses the same Apple USB networking method as the standalone script. Thunderbolt uses its own direct network interface. Both carry IP traffic inside the cable. Discovery and transfer sockets are bound to the selected cable interface. Local network permission on the Mac allows this communication.

| Connection | What happens when connecting |
| --- | --- |
| Thunderbolt or USB4 networking | The app prefers a ready Thunderbolt network on both machines. It uses the operating system’s adapter directly. |
| Apple USB-C Charge Cable with USB 2 data | Ubuntu identifies the Mac at 480 Mbit/s and displays **USB 2**. macOS identifies its Apple USB network adapter and displays **USB**. |
| A supported Mac with no active USB driver | Ubuntu waits briefly for Thunderbolt, checks the Mac’s USB interfaces, then asks for permission to create a temporary adapter. |
| A working native USB adapter or a verified temporary adapter | The app reuses that link. It leaves adapters it did not start alone when you disconnect. |
| No data link | Connection setup waits up to two minutes once started. Choose **Cancel** to stop. A power-only cable cannot provide a connection. |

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
- If a USB permission prompt is dismissed, choose **Connect** to try again. If another transfer script is using the cable, finish that transfer and stop its helper before pairing.
- If discovery stalls, check the firewall on the cable interface. Discovery uses UDP 48394 and pairing uses TCP 48393. The temporary adapter carries only link-local IPv6 neighbor discovery, echo tests and the app’s discovery and session traffic.
- Use **Settings → Pairing mode** to specify a cable interface or peer address if needed. **Reset to automatic** restores automatic cable setup.
- The terminal app supports the same encrypted pairing with `target/release/usb-transfer pair --to "$HOME/Downloads"` on each computer. The separate Python file script uses a different, unencrypted protocol.

## Verification

Run `cargo test --locked --release --all-features` for the app and USB helper tests. To include the separate large-file test, run `cargo test --locked --release --lib encrypted_loopback_transfers_a_file_larger_than_four_gib -- --ignored`.

For a hardware check, start with the Apple charging cable and no helper running. With both apps open, check that pairing starts automatically and send a small test folder in each direction. Verify that the temporary adapter disappears after disconnect. Switch to Thunderbolt, then back to USB 2. Each cable should reconnect automatically. Check that Thunderbolt skips USB authorization and that forgetting only one side restores code comparison.

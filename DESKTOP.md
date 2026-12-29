# USB Direct Transfer for Ubuntu and macOS

Choose files or folders on either computer. The app sends them directly to the other computer over the cable. Both apps use the same **Transfers** screen. No script, Wi-Fi, router or internet connection is required.

## Connect the first time

1. Open the updated app on both computers. Connect the unlocked Mac directly to Ubuntu with a USB-C data cable or Thunderbolt cable. Allow the accessory if macOS asks.
2. Choose **Pair** on both computers. Leave **Settings → Manual pairing** on **Automatic**.
3. If Ubuntu asks to run **usb-ncm**, approve it in the system dialog. Allow local network access on the Mac if prompted.
4. Compare the codes. Only if they match, leave **Remember this computer and reconnect automatically** checked and select **Codes match** on both screens.

## Send either way

1. In **Transfers** on the computer with the files, click **Choose files and folders…**. Check the items and choose **Send to Mac** on Ubuntu or **Send to Ubuntu** on the Mac. You can also drop items into the app, review the list and click the same send button. Items picked before pairing are held for review.
2. The other app shows the incoming items and size. Check the save folder and choose **Accept transfer** or **Decline**. The initial folder is Downloads when available. To change it, click **Save folder**.

Each offer needs approval, even for remembered computers. The app encrypts transfers and verifies the received files. To retry an interrupted transfer, use the same selection and destination to reuse verified progress. The app never switches an active transfer to a different link.

## Reconnect and forget

Open both apps and plug in either cable. The apps check the saved computer automatically. Ubuntu may ask for permission to start its temporary USB adapter again. This system prompt is separate from the pairing code.

Each user account remembers one other computer. Both apps must agree to save the pairing. The app stores its private TLS key, certificate and the fingerprint of the other computer’s certificate in a private file under its application data directory. Keep it private. Each connection checks the certificates on both sides before skipping code comparison. Older versions and the command-line tool still require a code each time.

Choose **Disconnect** to stop. Choose **Pair** to reconnect on the same cable, or unplug it and connect again. To remove the saved pairing, disconnect first, then open **Settings → Remembered computer → Forget computer**. Forgetting on either side requires another code comparison. Replacing a different remembered computer requires explicit approval.

## What the app detects

The USB 2 path uses the same Apple USB networking method as the standalone script. Thunderbolt uses its own direct network interface. Both carry IP traffic inside the cable. Discovery and transfer sockets are bound to the selected cable interface. Local network permission on the Mac allows this communication.

| Connection | What happens when connecting |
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

For a hardware check, start with the Apple charging cable and no helper running. Pair, remember the computers and send a small test folder in each direction. Verify that the temporary adapter disappears after disconnect. Switch to Thunderbolt, then back to USB 2. Each cable should reconnect without another code. Check that Thunderbolt skips USB authorization and that forgetting either computer restores code comparison.

# USB Direct Transfer for Ubuntu and macOS

Use **Transfers** on either computer to send files and folders over a direct cable connection. No script, Wi-Fi, router or internet connection is required.

## Plug in and connect

**Check the cable first.** Use one undamaged USB-C to USB-C data or Thunderbolt cable. Keep both ports dry and clear of debris. Avoid hubs, splitters and power injectors. Never use a passive USB-A to USB-A cable. If a connector gets unusually hot or a power warning appears, stop using it and disconnect if safe. See [cable and power precautions](README.md#before-you-plug-in).

**Use your own computers for the first connection.** Two fresh installations trust the first compatible computer they meet over the direct cable. There is no code to enter or compare during this first connection.

1. Open the updated app on both computers. Leave **Settings → Pairing mode** on **Automatic**.
2. Connect the unlocked Mac directly to the Ubuntu computer with a USB-C data cable or Thunderbolt cable. If the cable is already connected, open the app on both computers. The status at the top of the window shows the other computer’s name and the cable type. Hover over a shortened name to see it in full.
3. Allow the accessory and local network access on macOS if prompted. For USB 2 or USB 3, Ubuntu may ask you to authorize **usb-ncm** in the system dialog. The app continues automatically.

After pairing, updated apps exchange computer names over the encrypted connection. Each app uses the name from system settings or falls back to the hostname. An older app that does not share a name will still appear as **Mac** or **Ubuntu**.

## Send either way

1. Select **Add items**. On Ubuntu, choose **Files** or **Folders** to open the system dialog. On macOS, select files and folders together in the same dialog. You can also drag a combination of files and folders into the window on either platform, even before connecting.
2. Review the source paths and sizes. The app counts files inside each folder in the background and shows a combined size for multiple items. Hover over a shortened path to see the full name. Select **Add items** to include more files or folders, **×** to remove an item, or **Clear all** to start over.
3. Once connected, check the recipient’s name and click **Send to** followed by that name.
4. On the receiving computer, review the incoming items and total size. Select **Save to** to change the destination, or **Choose save folder…** if no folder is set. The app uses Downloads by default when available and remembers your choice.
5. Select **Accept transfer** or **Decline**. After the transfer completes, select **Details** for the paths, sizes and speed summary or **Open folder** to view the received files.

The bar and percentage show progress for the whole transfer. The current file, bytes copied and estimated time left appear around the bar. For a multi-file transfer, hover over the file name to see how much of that file has been copied.

Select **More details** to see the current speed and a graph of the last 30 seconds, including time spent in the compact view. Hover over the line to see a sample. **Average** and **Peak** cover the whole transfer. Speeds exclude bytes already complete at the start of a resumed transfer. Very short transfers can finish before a speed sample is available. Choose **Fewer details** to collapse the graph.

The expanded view also shows the source (**From**) and destination (**To**). The sender shares source folder names in the offer and the receiver shares the save folder after approval. A leading `~` stands for the other user's home folder. Older apps may omit the remote path.

| Action | Ubuntu | macOS |
| --- | --- | --- |
| Add items | Ctrl+O for files | Command+O for files and folders |
| Add folders only | Ctrl+Shift+O | Command+Shift+O |
| Open Settings | Ctrl+, | Command+, |
| Return from Settings or cancel the picker | Esc | Esc |

Canceling the picker leaves the list unchanged. Each transfer needs approval, even for remembered computers. The app encrypts transfers and verifies received files. If a transfer stops, review the list and send it again to the same save folder to reuse verified progress. The receiver can see partial copies in **Settings → Interrupted transfers**. The app never switches an active transfer to a different link.

If a saved transfer record is missing or damaged, a retry starts from the beginning. The app preserves the old progress in a hidden `.damaged-…` folder inside the save folder’s `.usb-direct-transfer` directory. Discarding an unreadable record also sets that data aside. Files already delivered stay in place. A fresh copy may get a numbered name.

## Queue transfers

1. Select files or folders and choose **Add to queue** (**Queue** in a narrow window). Items with the same batch number travel together. Repeat to line up more batches, even before connecting.
2. Once connected, choose **Start queue**. If you have a new selection too, **Send all** sends it after the numbered batches. The receiver approves each batch separately and can choose a different save folder for each one.
3. While sending or receiving, use **Add items**, a keyboard shortcut or drag and drop. Review the new selection and choose **Add to queue** to send it after the current transfer. Simply picking or dropping files leaves them unsent.

**Queue** appears during a transfer when you have items waiting or selected. Open it to review them. Use the arrows to move a whole batch, **×** to remove one item or **Clear all** to remove all unsent items. **Back to transfer** or Esc returns to progress.

**Pause queue** lets the current transfer finish and holds the rest. Choose **Resume queue** while the current transfer is still running, or **Start queue** once it finishes. **Details** shows the completed batches from that run.

If a batch fails, is declined or is canceled, the queue stops. Review the unsent items and start again when ready. Reconnecting alone never sends them. The queue lasts until you quit the app.

Keep the original files in place until their transfer finishes. The app checks selected items again before offering them, including files inside a previewed folder. If an item changes while queued, remove it and add it again to review the current version. Then start the queue again.

## Reconnect and forget

Both apps recognize the same partner over USB 2, USB 3 or Thunderbolt. Each user account remembers one other computer. The app stores its private TLS key, certificate and the fingerprint of the other computer’s certificate in a private file under its application data directory. Keep that file private. On later connections the apps check both certificates before exchanging any file offers.

The app skips its private pairing folder when you select a larger folder, including a backup with the same directory layout. It also refuses direct selections inside that pairing folder.

Choose **Disconnect** to stop. To reconnect, plug the cable in again or choose **Connect** on both computers. To remove the saved pairing, disconnect and open **Settings → Remembered computer → Forget computer**. Forget on both sides to start a fresh automatic pairing.

If either computer already remembers a different identity, the apps require matching codes before accepting the change. Only approve a replacement you intended. An older app, the command-line tool or a manually configured first connection can also require code comparison.

## What the app detects

Choose **Cable help** while waiting or **Settings → Connection diagnostics** at any time. On Ubuntu the app checks for a direct USB path, device authorization, the USB data role when available and recorded overcurrent on the connector. It checks both new and existing USB adapters and stops a USB session if a fault appears. A recorded event can predate the current cable. Follow the warning before trying another port.

The app can still transfer when Linux has no overcurrent counter. A successful check cannot verify cable wiring, temperature or actual power draw. One computer may charge the other even after **Disconnect**. The app never controls charging. The [USB checks and limitations](README.md#what-the-usb-checks-cover) describe what Ubuntu can report. Thunderbolt and macOS do not use the Linux USB checks.

Ubuntu reads the negotiated speed of the connected Mac each time you connect. With both apps updated, Ubuntu shares the speed with the Mac over the encrypted connection after pairing. The Mac may display **USB** until then. There is no speed setting to change.

USB 2 and USB 3 use Apple USB networking. Thunderbolt uses its own direct network interface. Discovery and transfer sockets are bound to the selected cable interface. Local network permission on the Mac allows this communication.

| Connection | What happens when connecting |
| --- | --- |
| Thunderbolt or USB4 networking | The app prefers a ready Thunderbolt network on both machines. It uses the operating system’s adapter directly. |
| USB 2 at 480 Mbit/s | The app displays **USB 2** and keeps its USB 2 transfer settings. |
| USB 3.0 or USB 3.2 at 5, 10 or 20 Gbit/s | The app displays **USB 3** with the negotiated rate, such as **USB 3 (10 Gbps)**. |
| USB with an unknown rate | The app displays **USB** and uses conservative settings. |
| A supported Mac with no active USB driver | Ubuntu waits briefly for Thunderbolt, checks the Mac’s USB interfaces, then asks for permission to create a temporary adapter. |
| A working native USB adapter or a verified temporary adapter | The app reuses that link. It leaves adapters it did not start alone when you disconnect. |
| No data link | Connection setup waits up to two minutes once started. Choose **Cancel** to stop. A power-only cable cannot provide a connection. |

The connector shape alone does not determine the link. USB mode requires a Mac exposing Apple USB networking. Ubuntu recognizes Apple product IDs `05ac:1902`, `05ac:1903` and `05ac:1905`. The original USB cable tests used a MacBook Pro with `05ac:1902`. Even a faster cable can negotiate 480 Mbit/s if either port or the Mac’s USB networking mode limits the connection. The rate in the header describes the link. Actual transfer speed depends on the computers, storage, and protocol overhead.

Ubuntu uses its normal desktop authorization dialog through `pkexec`. Only the USB helper needs elevation. It claims an unused USB networking pair, creates a temporary TAP adapter and drops administrator privileges before forwarding traffic. It installs no kernel module. Canceling, disconnecting, quitting or unplugging terminates an app-managed link. A new session may require approval again.

## Getting the most out of USB 2 and USB 3

After any current transfer finishes, quit and reopen the updated apps. On USB 3 the Ubuntu helper can combine more packets in each request, up to 63 KiB when the kernel and device allow it. It tries smaller sizes when necessary. It adjusts the number of requests in flight based on the negotiated speed, block size, sustained traffic and slow writes. A native USB network driver manages its own requests. For large files the app overlaps reading, checksum calculation and writing.

**For a first copy**, the app samples the data before deciding whether to compress it. On USB 3 it also compares the time spent compressing with the estimated time saved sending fewer bytes. It backs off when compression costs too much or the data is already compressed, as it usually is with videos, photos and archives. Videos are never transcoded. A large new video will usually need to cross the cable in full.

**For repeat copies**, update both apps and choose the same save folder. After you accept, the apps compare SHA-256 checksums for matching paths in that folder. They skip hidden paths, links and special files.

- An identical file stays in place with its existing timestamp. The app verifies the whole file and avoids creating a duplicate.
- If `video.mp4` differs, the app reuses matching 1 MiB blocks at the same offsets and transfers the rest. It verifies the complete result and saves it as `video (2).mp4` or the next available name. Both originals stay intact. A folder with different contents also gets a separate copy.
- A renamed video or an edit that shifts the data to new offsets can still require a full transfer. Select **Details** after a transfer to see how much data came from existing files when a match was found.

Transfers and checksum exchanges stay encrypted. Both computers verify SHA-256 on the original bytes. Progress and speed count original bytes, so reuse or compression can make the displayed rate higher than the cable’s throughput. Older apps automatically use the features both sides support. To resume, send the same selection to the same save folder. The apps recheck saved data even if you switch between USB 2 and USB 3.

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

Run `cargo test --locked --release --all-features` for the app and USB helper tests. To include the large-file tests for a first copy and for changes past 4 GiB, run `cargo test --locked --release --lib four_gib -- --ignored --test-threads=1`.

For a hardware check, start with the Apple charging cable and no helper running. With both apps open, check that pairing starts automatically and send a small test folder in each direction. Verify that the temporary adapter disappears after disconnect. Reconnect with a USB 3 data cable and compare both headers after pairing with the negotiated rate in Ubuntu’s connection diagnostics. Test resuming a large file in the same destination after reconnecting over USB 2. If available, check that Thunderbolt skips USB authorization and that forgetting only one side restores code comparison.

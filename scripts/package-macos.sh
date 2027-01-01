#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
binary="${1:-target/release/usb-transfer-gui}"
cli="${2:-}"
if [[ "$(uname -s)" != Darwin ]]; then
    echo "Run this script on macOS." >&2
    exit 1
fi
if [[ ! -f "$binary" || ! -x "$binary" ]]; then
    echo "Build the GUI first: cargo build --locked --release --features gui --bin usb-transfer-gui" >&2
    exit 1
fi
if [[ -n "$cli" && ( ! -f "$cli" || ! -x "$cli" ) ]]; then
    echo "Build the terminal tool first with cargo build --locked --release --bin usb-transfer." >&2
    exit 1
fi

release="$PWD/target/release"
app="$release/USB Direct Transfer.app"
version="$(awk -F '"' '/^version = / { print $2; exit }' Cargo.toml)"
mkdir -p "$release"
scratch="$(mktemp -d "$release/.gui-package.XXXXXX")"
prepared="$scratch/USB Direct Transfer.app"
previous="$scratch/previous.app"

cleanup() {
    if [[ ( -e "$previous" || -L "$previous" ) && ! -e "$app" && ! -L "$app" ]]; then
        mv "$previous" "$app" || return
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT

assets="src/bin/usb-transfer-gui/assets"
resources="$prepared/Contents/Resources"
icons="$scratch/Transfer.iconset"
mkdir -p "$prepared/Contents/MacOS" "$resources" "$icons"
install -m 644 "$assets/Inter-LICENSE.txt" "$assets/Lucide-LICENSE.txt" "$resources/"
# Use the same artwork in Finder and in the running app. Build both display
# scales with macOS tools so packaging needs no additional dependencies.
for size in 16 32 128 256 512; do
    for scale in 1 2; do
        pixels=$((size * scale))
        suffix=""
        if [[ "$scale" == 2 ]]; then suffix="@2x"; fi
        /usr/bin/sips -z "$pixels" "$pixels" "$assets/app-icon-1024.png" \
            --out "$icons/icon_${size}x${size}${suffix}.png" >/dev/null
    done
done
/usr/bin/iconutil -c icns "$icons" -o "$resources/Transfer.icns"
install -m 755 "$binary" "$prepared/Contents/MacOS/usb-transfer-gui"
if [[ -n "$cli" ]]; then
    install -m 755 "$cli" "$prepared/Contents/MacOS/usb-transfer"
    /usr/bin/codesign --force --sign - --timestamp=none "$prepared/Contents/MacOS/usb-transfer"
fi
cat > "$prepared/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>USB Direct Transfer</string>
    <key>CFBundleExecutable</key>
    <string>usb-transfer-gui</string>
    <key>CFBundleIconFile</key>
    <string>Transfer.icns</string>
    <key>CFBundleIdentifier</key>
    <string>local.usb-direct-transfer</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Find and connect to the other computer over the direct USB cable.</string>
</dict>
</plist>
PLIST

/usr/bin/plutil -lint "$prepared/Contents/Info.plist" >/dev/null
/usr/bin/codesign --force --sign - --timestamp=none "$prepared"
/usr/bin/codesign --verify --strict "$prepared"
if [[ -n "$cli" ]]; then
    /usr/bin/codesign --verify --strict "$prepared/Contents/MacOS/usb-transfer"
fi
if [[ -e "$app" || -L "$app" ]]; then
    mv "$app" "$previous"
fi
mv "$prepared" "$app"
printf '%s\n' "$app"

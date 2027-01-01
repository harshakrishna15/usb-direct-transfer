#!/usr/bin/env bash
# Build as the current user. Only the temporary USB adapter needs sudo.
set -eu
cd -- "$(dirname -- "$0")/.."

if [[ $(uname -s) != Linux || $EUID == 0 ]]; then
    echo "Run this script as a regular user on Ubuntu." >&2
    exit 1
fi

if ! command -v cargo >/dev/null; then
    if [[ ! -x target/tooling/cargo/bin/cargo ]]; then
        echo "Install a current stable Rust toolchain with Cargo on Ubuntu." >&2
        exit 1
    fi
    export CARGO_HOME="$PWD/target/tooling/cargo"
    export RUSTUP_HOME="$PWD/target/tooling/rustup"
    export PATH="$CARGO_HOME/bin:$PATH"
fi

cargo build --locked --release --manifest-path usb-ncm/Cargo.toml --target-dir target
for arg in "$@"; do
    case "$arg" in
        --check|--help|-h) exec ./target/release/usb-ncm "$@" ;;
    esac
done
# Fail before sudo on a blocked port. The elevated helper repeats the checks
# against the connection present after the prompt.
./target/release/usb-ncm --check "$@" >/dev/null
exec sudo -- "$PWD/target/release/usb-ncm" "$@"

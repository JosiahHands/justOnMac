#!/bin/bash
# Installs Rust into tools/rust/ without changing the rest of the Mac.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

RUSTUP_VERSION="1.29.3"
RUSTUP_SHA256="63752a1919a3a4793173ec70f8f212621a7ce38ba6a246095984482f4de20f9f"
TARGET="aarch64-apple-darwin"

if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
    download="$(mktemp -d)"
    trap 'rm -rf "$download"' EXIT
    curl --proto '=https' -fsSL -o "$download/rustup-init" \
        "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$TARGET/rustup-init"
    echo "$RUSTUP_SHA256  $download/rustup-init" | shasum -a 256 -c -
    chmod +x "$download/rustup-init"
    "$download/rustup-init" -y --no-modify-path --default-toolchain none
fi

# Installs the version set in rust-toolchain.toml.
rustup toolchain install
cargo --version

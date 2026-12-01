#!/bin/bash
# Builds the program, and puts these in run/:
# - justOnMac: the Terminal version
# - justOnMac.app: the same program, but it opens in its own window
# - justOnMac.zip: the app, ready to download
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

cargo build --release --locked --manifest-path program/Cargo.toml
install -m 755 program/target/release/just-on-mac run/justOnMac

app="run/justOnMac.app"
rm -rf "$app" run/justOnMac.zip
mkdir -p "$app/Contents/MacOS"
cp program/Info.plist "$app/Contents/"
cp run/justOnMac "$app/Contents/MacOS/"
# This signature doesn't say who made the app, but it covers the whole app.
# Without it, macOS can say a downloaded copy is damaged and refuse to open it.
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
# Zip files keep the app's permission to run. Browsers remove it from a plain
# program.
ditto -c -k --keepParent "$app" run/justOnMac.zip

echo "Built run/justOnMac, run/justOnMac.app and run/justOnMac.zip"

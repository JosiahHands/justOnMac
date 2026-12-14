#!/bin/bash
# Builds the program for Apple Silicon and Intel, and puts these in run/:
# - justOnMac: the Terminal version
# - justOnMac.app: the same program, but it opens in its own window
# - justOnMac.zip: the app, ready to download
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

targets=(aarch64-apple-darwin x86_64-apple-darwin)
programs=()
for target in "${targets[@]}"; do
    # Whole-program optimisation raises the games' average frame rate by
    # 3-4% under Rosetta, but triples the build time, so only the Intel
    # build has it. The rest keeps Cargo's defaults.
    lto=false codegen_units=16
    if [ "$target" = x86_64-apple-darwin ]; then
        lto=fat codegen_units=1
    fi
    CARGO_PROFILE_RELEASE_LTO=$lto CARGO_PROFILE_RELEASE_CODEGEN_UNITS=$codegen_units \
        cargo build --release --locked --manifest-path program/Cargo.toml --target "$target"
    programs+=("program/target/$target/release/just-on-mac")
done
# Combine them into one program. macOS chooses the right one for each Mac.
lipo -create -output run/justOnMac "${programs[@]}"
codesign --force --sign - run/justOnMac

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

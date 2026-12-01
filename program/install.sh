#!/bin/bash
# Installs or updates justOnMac, then runs it in the same Terminal window. The
# README has the command that runs this.
set -euo pipefail

url="https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac"
folder="$HOME/justOnMac"

# uname can say that an Apple Silicon Mac is an Intel one, so ask macOS.
if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" != "1" ]; then
    echo "justOnMac needs an Apple Silicon Mac." >&2
    exit 1
fi
version="$(sw_vers -productVersion)"
if [ "${version%%.*}" -lt 26 ]; then
    echo "justOnMac needs macOS 26 or later. This Mac has macOS $version." >&2
    exit 1
fi

# Keep the old copy until the new one has finished downloading.
echo "Downloading justOnMac..."
mkdir -p "$folder"
curl --fail --location --proto "=https" --progress-bar \
    --output "$folder/justOnMac.new" "$url"
chmod +x "$folder/justOnMac.new"
mv -f "$folder/justOnMac.new" "$folder/justOnMac"

exec "$folder/justOnMac"

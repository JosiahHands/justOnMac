#!/bin/bash
# Builds the program and puts the clickable binary in run/.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

cargo build --release --locked --manifest-path program/Cargo.toml
install -m 755 program/target/release/just-on-mac run/justOnMac
echo "Built run/justOnMac"

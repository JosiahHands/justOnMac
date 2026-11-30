#!/bin/bash
# Checks formatting, runs the linter and runs the tests.
# Add --ignored to run only the test that downloads Bridgeplay.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

cargo fmt --manifest-path program/Cargo.toml -- --check
cargo clippy --locked --manifest-path program/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path program/Cargo.toml -- "$@"

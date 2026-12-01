#!/bin/bash
# Checks the licenses and formatting, then runs the linter and the tests.
# Add --ignored to run only the tests that download real files.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/env.sh"

tools/licenses.sh --check
cargo fmt --manifest-path program/Cargo.toml -- --check
cargo clippy --locked --manifest-path program/Cargo.toml --all-targets -- -D warnings
/usr/bin/python3 tests/test_tools.py
cargo test --locked --manifest-path program/Cargo.toml -- "$@"

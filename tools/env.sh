# Shared by the scripts in this folder. Keeps Rust inside tools/rust/.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export RUSTUP_HOME="$ROOT/tools/rust/rustup"
export CARGO_HOME="$ROOT/tools/rust/cargo"
# The oldest macOS that Apple's developer tools can build for. If this changes,
# also change program/Info.plist, program/install.sh and the README.
export MACOSX_DEPLOYMENT_TARGET="12.0"
export PATH="$CARGO_HOME/bin:$PATH"
cd "$ROOT"

# Shared by the scripts in this folder. Keeps Rust inside tools/rust/.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export RUSTUP_HOME="$ROOT/tools/rust/rustup"
export CARGO_HOME="$ROOT/tools/rust/cargo"
export PATH="$CARGO_HOME/bin:$PATH"
cd "$ROOT"

#!/usr/bin/env bash
# Local CI: fail fast on the same checks a hosted runner would.
set -euo pipefail

cd "$(dirname "$0")/.."

echo "==> cargo fmt --check"
cargo fmt --all -- --check

echo "==> cargo clippy"
cargo clippy --all-targets -- -D warnings

echo "==> cargo test"
cargo test --all

# The release artifact is Windows-only but the code is developed on Linux;
# without this, Windows-only paths drift until someone boots a Windows host.
./scripts/check-windows.sh

echo "==> cargo build --release"
cargo build --release

echo "OK: all CI checks passed."
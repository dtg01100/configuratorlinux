#!/usr/bin/env bash
# Device-less validation: run the production binary against a simulated
# iOS device (the "virtual bench" in tests/virtual_bench/).
#
# This is the whole Layer-4 surface — enumeration, the pairing trust
# handshake, the TLS lockdown session, supervised enrollment (PKCS#7
# escalation, cloud-config push, silent profile install, the
# IsSupervised verify poll) — with no usbmuxd, no USB, and no hardware.
# The only thing simulated is the far end of the socket; everything on
# this side of it is the code that ships.
#
# Usage:
#   ./scripts/virtual-smoke.sh            # bench tests only
#   ./scripts/virtual-smoke.sh --full      # fmt + clippy + the whole suite
#
# Exit non-zero on the first failing check.
set -euo pipefail

cd "$(dirname "$0")/.."

if [ "${1:-}" = "--full" ]; then
    echo "==> cargo fmt --check"
    cargo fmt --all -- --check

    echo "==> cargo clippy"
    cargo clippy --all-targets -- -D warnings
fi

echo "==> virtual bench: production binary vs simulated device"
cargo test --test virtual_bench -- --nocapture

echo ""
echo "OK: the binary passed every device flow against the virtual bench."
echo "    (No real device was involved — point USBMUXD_SOCKET_ADDRESS at the"
echo "     bench's socket and the same binary talks to it; see"
echo "     tests/virtual_bench/main.rs for the manual GUI variant.)"

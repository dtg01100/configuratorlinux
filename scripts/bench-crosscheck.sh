#!/usr/bin/env bash
# Cross-validate the virtual bench against a THIRD-PARTY client.
#
# Nothing in the iOS-tooling ecosystem ships a device simulator (see
# docs/specs/test-strategy.md §"Cross-validation"), so the next best
# oracle is an independent *client*: pymobiledevice3's mux and lockdown
# implementations were written from the real wire, and they reject
# reply shapes a real usbmuxd/lockdownd would never produce. Running
# them against the bench is how the bench's `MessageType: Attached`,
# `MessageType: Result` and `Request` echo fields were found missing.
#
# The check is deliberately optional: it needs `pymobiledevice3` on the
# PATH (pipx/uvx install pymobiledevice3) and is not part of CI. When
# the tool isn't installed, this script says so and exits 0.
#
# Usage:
#   ./scripts/bench-crosscheck.sh
set -euo pipefail

cd "$(dirname "$0")/.."

PM3="$(command -v pymobiledevice3 || true)"
if [ -z "$PM3" ]; then
    echo "skip: pymobiledevice3 is not installed (uvx/pipx install pymobiledevice3)."
    echo "      The bench cross-check needs its independent mux/lockdown clients."
    exit 0
fi

UDID="00008110-001234ABCD"
SOCK="$(mktemp -d "${TMPDIR:-/tmp}/vbench-cross.XXXXXX")/usbmuxd.sock"

cleanup() {
    [ -n "${BENCH_PID:-}" ] && kill "$BENCH_PID" 2>/dev/null || true
    rm -rf "$(dirname "$SOCK")"
}
trap cleanup EXIT

# Build the ignored test binary and run it directly. Going through
# `cargo test` would leave the test process alive here: killing cargo does
# not kill the child it spawned, and `manual_gui_bench` parks forever.
echo "==> building the virtual bench"
BENCH_BIN="$(cargo test --test virtual_bench manual_gui_bench --no-run \
    --message-format=json |
    sed -n '/"name":"virtual_bench"/s/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)" ||
    { echo "error: could not build the virtual bench test binary"; exit 1; }
[ -x "$BENCH_BIN" ] ||
    { echo "error: could not locate the virtual bench test binary"; exit 1; }

echo "==> starting the virtual bench at $SOCK"
VBENCH_SOCKET="$SOCK" \
    "$BENCH_BIN" --ignored --exact manual_gui_bench --nocapture \
    >/dev/null 2>&1 &
BENCH_PID=$!

# The bench appears once the test has bound the socket (a fresh build can
# take a while; a warm one ~25 s).
for _ in $(seq 1 240); do
    [ -S "$SOCK" ] && break
    kill -0 "$BENCH_PID" 2>/dev/null || {
        echo "error: the bench exited before its socket appeared"; exit 1; }
    sleep 1
done
[ -S "$SOCK" ] || { echo "error: bench socket never appeared"; exit 1; }
echo "    bench up (device $UDID)"

echo "==> pymobiledevice3 enumerates the bench (independent mux + lockdown client)"
export USBMUXD_SOCKET_ADDRESS="$SOCK"
LIST="$("$PM3" usbmux list 2>/dev/null)"
echo "$LIST" | grep -q "$UDID" \
    || { echo "error: pymobiledevice3 did not list the bench device:"; echo "$LIST"; exit 1; }
echo "$LIST" | grep -q "Bench iPad" \
    || { echo "error: lockdown values did not come through:"; echo "$LIST"; exit 1; }
echo "    listed: $UDID (\"Bench iPad\", iPad7,11, 18.3.2)"

echo "==> pymobiledevice3 pairs with the bench (its own trust-handshake implementation)"
"$PM3" lockdown pair >/dev/null 2>&1 \
    || { echo "error: pymobiledevice3 could not pair with the bench"; exit 1; }
echo "    paired"

echo "==> OUR binary uses the pair record pymobiledevice3 wrote (interop)"
OUT="$(target/debug/configuratorlinux device list 2>/dev/null || \
       target/release/configuratorlinux device list 2>/dev/null)"
echo "$OUT" | grep -q "paired" \
    || { echo "error: our binary did not accept the foreign pair record:"; echo "$OUT"; exit 1; }
echo "    our lockdown session opened over their record: $OUT"

echo ""
echo "OK: two independent client stacks agree on the same virtual device."
echo "    (The bench speaks the wire closely enough that pymobiledevice3 pairs"
echo "     with it, and our binary accepts pymobiledevice3's pair record.)"

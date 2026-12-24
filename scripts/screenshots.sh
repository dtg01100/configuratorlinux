#!/usr/bin/env bash
# Render real screenshots of the GUI, headless.
#
# The repo shipped HTML mockups instead of PNGs because capturing the real
# app "needs a desktop VM". It does not: Xvfb + xdotool + ffmpeg drive the
# actual binary, with the virtual bench supplying a device, so the images in
# docs/screenshots/ are what the app renders — not a design mockup.
#
# Usage:
#   ./scripts/screenshots.sh
#
# Requires: Xvfb/`xvfb-run`, `xdotool`, `ffmpeg`, and a built tree (the
# script builds). Skips with a message when a tool is missing.
#
# Caveat: the nav coordinates below are for a 1280x800 window and the current
# top-bar layout. If the nav changes, update the CLICK_* values — the script
# takes a screenshot after each click, so a wrong one is visible immediately.

set -euo pipefail

cd "$(dirname "$0")/.."

for tool in xvfb-run xdotool ffmpeg; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "skip: $tool is not installed"
        exit 0
    fi
done

# Always capture inside a private Xvfb server. Do not trust an inherited
# DISPLAY: this box has one (Xwayland), and x11grab against it returns an
# all-black frame behind the compositor while the app opens where nobody can
# see it. The marker stops the re-exec from looping.
if [ "${CONFIGURATORLINUX_XVFB:-}" != "1" ]; then
    export CONFIGURATORLINUX_XVFB=1
    exec xvfb-run -a -s "-screen 0 1440x900x24" "$0" "$@"
fi

# winit prefers Wayland when the session offers it; the capture is X11.
unset WAYLAND_DISPLAY
export WINIT_UNIX_BACKEND=x11 LIBGL_ALWAYS_SOFTWARE=1

OUT=docs/screenshots
WORK=${TMPDIR:-/tmp}/configuratorlinux-screenshots
CFG=$WORK/config
SOCK=$WORK/usbmuxd.sock
UDID=00008110-001234ABCD
BIN=target/debug/configuratorlinux

mkdir -p "$OUT"
# Drop the previous set so a renamed shot cannot leave a stale duplicate.
rm -f "$OUT"/0*.png
rm -rf "$WORK"
# Keep default data paths inside the throwaway work dir so the screenshots do
# not capture the build machine's home directory.
export XDG_DATA_HOME=$WORK/data
mkdir -p "$CFG/profiles" "$WORK" "$XDG_DATA_HOME"

echo "==> building"
cargo build --quiet
cargo test --test virtual_bench --no-run --quiet >/dev/null 2>&1 || true
BENCH=$(ls -t target/debug/deps/virtual_bench-* 2>/dev/null | grep -v '\.d$' | head -1)
if [ -z "$BENCH" ]; then
    echo "skip: the virtual bench test binary was not built"
    exit 0
fi

echo "==> a store worth photographing"
org_id=$("$BIN" --config-dir "$CFG" org create --name "Acme Corp" \
    --mdm-url https://mdm.acme.example.com/mdm |
    sed -n 's/.*org \([0-9a-f-]*\).*/\1/p' | head -1)
"$BIN" --config-dir "$CFG" org update "$org_id" \
    --address "1 Candy Lane" --phone "+1 555 0142" \
    --email "it@acme.example.com" >/dev/null
"$BIN" --config-dir "$CFG" enroll init --org "$org_id" >/dev/null
"$BIN" --config-dir "$CFG" org set-wifi "$org_id" \
    --ssid acme_wlan --password screenshots --encryption WPA2 >/dev/null
# Profile filename follows the scanner's convention
# (<sanitized name>-<org uuid>-<date>) so the Profiles screen attributes
# the file to Acme Corp instead of "(unknown)".
"$BIN" --config-dir "$CFG" profile build "$org_id" \
    --out "$CFG/profiles/Acme Corp-${org_id}-2026-12-01.mobileconfig" >/dev/null
"$BIN" --config-dir "$CFG" org create --name "Northwind Traders" \
    --mdm-url https://mdm.northwind.example.com/mdm >/dev/null

echo "==> starting the virtual bench"
VBENCH_SOCKET=$SOCK "$BENCH" --ignored --exact manual_gui_bench \
    >"$WORK/bench.log" 2>&1 &
BENCH_PID=$!
APP_PID=""
cleanup() {
    [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null || true
    kill "$BENCH_PID" 2>/dev/null || true
    wait 2>/dev/null || true
}
trap cleanup EXIT

for _ in $(seq 1 120); do
    [ -S "$SOCK" ] && break
    sleep 0.25
done
if [ ! -S "$SOCK" ]; then
    echo "error: the bench socket never appeared"
    tail -20 "$WORK/bench.log" || true
    exit 1
fi
export USBMUXD_SOCKET_ADDRESS=$SOCK
# The Devices screen shows a paired row, which is the interesting state.
"$BIN" device pair "$UDID" >/dev/null 2>&1 || true

echo "==> launching the app"
"$BIN" --config-dir "$CFG" >"$WORK/app.log" 2>&1 &
APP_PID=$!
sleep 7
WINDOW=$(xdotool search --name configuratorlinux | tail -1)
xdotool windowsize "$WINDOW" 1280 800
sleep 1.5

snap() {
    sleep 1
    # -draw_mouse 0: otherwise ffmpeg stamps the X11 crosshair cursor over
    # the active nav tab (the pointer is still parked on the last click).
    ffmpeg -y -loglevel error -f x11grab -draw_mouse 0 \
        -video_size 1280x800 -i "$DISPLAY" -frames:v 1 "$OUT/$1.png"
}
click() {
    xdotool mousemove "$1" "$2"
    sleep 0.3
    xdotool click 1
    sleep 0.8
}

# Top-bar tab centres at this width.
CLICK_DEVICES=253
CLICK_ORGS=320
CLICK_ENROLLMENT=397
CLICK_FIRMWARE=486
CLICK_PROFILES=566
CLICK_ABOUT=626
ROW=17

click $CLICK_DEVICES $ROW
snap 01-devices
click $CLICK_ORGS $ROW
snap 02-orgs

click $CLICK_ENROLLMENT $ROW
# Pick the org (first entry after "(none)") and the bench device.
# Coordinates track the current Cards layout (stepper band + 200px cards).
click 320 362
click 200 427
click 320 423
click 200 488
snap 03-enrollment
# The confirmation modal, then run it to completion. The bench enrollment
# takes ~1.5 s, so the result also covers the stepper's done states and the
# Recent enrollments table.
click 100 515
snap 04-enrollment-confirm
click 763 475
sleep 6
snap 05-enrollment-complete

click $CLICK_FIRMWARE $ROW
snap 06-firmware
click $CLICK_PROFILES $ROW
snap 07-profiles
click $CLICK_ABOUT $ROW
snap 08-about

echo "OK: wrote $(ls "$OUT"/*.png | wc -l) screenshots to $OUT/"

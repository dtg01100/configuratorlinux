#!/usr/bin/env bash
# Cross-check the Windows build from a Linux box.
#
# Why this exists: the Windows release is built on a Windows host, but the
# code is developed on Linux, and nothing in the Linux CI compiled the
# Windows-only paths. Three regressions accumulated unnoticed — a cfg(unix)
# capability probe, `UsbmuxdAddr::UnixSocket` (a variant that does not exist
# on Windows), and a `#[forbid(unsafe_code)]` that the Win32 ShellExecuteW
# call site violated. `cargo build` for the Windows target catches all three.
#
# Skips cleanly when the target or the mingw C toolchain is absent, so it is
# safe to call from the shared CI script.
set -euo pipefail

cd "$(dirname "$0")/.."

TARGET=x86_64-pc-windows-gnu
sysroot=$(rustc --print sysroot)
if [ ! -d "$sysroot/lib/rustlib/$TARGET" ]; then
    echo "skip: $TARGET std not installed (rustup target add $TARGET)"
    exit 0
fi
if ! command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
    echo "skip: x86_64-w64-mingw32-gcc not on PATH (mingw-w64 is needed for aws-lc-rs)"
    exit 0
fi

echo "==> cargo check --all-targets --target $TARGET"
cargo check --all-targets --target "$TARGET"

echo "==> cargo clippy --all-targets --target $TARGET"
cargo clippy --all-targets --target "$TARGET" -- -D warnings

echo "OK: the Windows target compiles."
echo "    (One smoke case needs a Unix socket and is skipped there; the virtual"
echo "     bench itself runs over TCP on Windows.)"

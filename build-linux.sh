#!/bin/sh
# Builds target/x86_64-unknown-linux-musl/release/gitlab-status (static).
# Needs: rustup target add x86_64-unknown-linux-musl, and zig on PATH.
set -eu
cd "$(dirname "$0")"
export CC_x86_64_unknown_linux_musl="$PWD/tools/zig-cc"
export AR_x86_64_unknown_linux_musl="$PWD/tools/zig-ar"
exec cargo build --release --target x86_64-unknown-linux-musl "$@"

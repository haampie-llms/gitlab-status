#!/bin/sh
# Builds target/x86_64-unknown-linux-musl/release/gitlab-status (static), on
# any host. rustup installs the Rust target by itself (rust-toolchain.toml).
#
# The TLS library (ring) has C and assembly sources, so a C compiler for the
# target is needed as well. The first of these that is found is used:
#   - $CC_x86_64_unknown_linux_musl, if it is set
#   - musl-gcc, on x86_64 Linux (Debian, Ubuntu: apt install musl-tools)
#   - zig, on any host
set -eu
cd "$(dirname "$0")"
if [ -n "${CC_x86_64_unknown_linux_musl:-}" ]; then
  :
elif [ "$(uname -sm)" = "Linux x86_64" ] && command -v musl-gcc >/dev/null; then
  : # what the build looks for by default
elif command -v zig >/dev/null; then
  export CC_x86_64_unknown_linux_musl="$PWD/tools/zig-cc"
  export AR_x86_64_unknown_linux_musl="$PWD/tools/zig-ar"
else
  echo "$0: no C compiler for x86_64-linux-musl found:" \
    "install musl-tools (on x86_64 Linux) or zig" >&2
  exit 1
fi
exec cargo build --release --target x86_64-unknown-linux-musl "$@"

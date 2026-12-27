#!/bin/sh
# The program for a release, without the folder names of this computer in it.
# On Linux: for Linux. On a Mac: for the Macs whose Rust target is installed.
set -eu
cd "$(dirname "$0")/.."
for d in "$HOME"/.cargo/registry/src/*; do r="${r:-} --remap-path-prefix=$d=crates"; done
export RUSTFLAGS="$r --remap-path-prefix=$PWD=farfold --remap-path-prefix=$HOME=home"
if [ "$(uname -s)" = Darwin ]; then
  libs=$(rustc --print sysroot)/lib/rustlib
  for m in arm64:aarch64 x86_64:x86_64; do
    t=${m#*:}-apple-darwin
    [ -d "$libs/$t/lib" ] || { echo "no Rust target $t: no farfold-macos-${m%:*}"; continue; }
    cargo build --release --target "$t" --target-dir target/pub ${JOBS:+-j $JOBS}
    # A new Mac starts only signed programs. This signature has no name in it.
    strip -o "target/pub/farfold-macos-${m%:*}" "target/pub/$t/release/farfold"
    codesign --force --sign - --identifier dev.farfold "target/pub/farfold-macos-${m%:*}"
  done
  exit
fi
cargo build --release --target x86_64-unknown-linux-musl --target-dir target/pub

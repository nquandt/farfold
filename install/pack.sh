#!/bin/sh
# Puts all files of a release into one folder: pack.sh <folder> <address> <farfold.exe>
# The programs for the Mac come from install/build.sh on a Mac: put them into target/pub first. The Linux
# program comes from install/build.sh, and farfold.exe from `cargo build --release --features winfsp`.
set -eu
cd "$(dirname "$0")/.."
mkdir -p "$1"
strip -o "$1/farfold-linux-x86_64" target/pub/x86_64-unknown-linux-musl/release/farfold
for f in target/pub/farfold-macos-*; do [ ! -f "$f" ] || cp "$f" "$1/"; done
sed "s|@FROM@|$2|" install/install.sh > "$1/install.sh"
python3 install/notices.py > "$1/THIRD-PARTY.txt"
cp "$3" "$1/farfold-windows-x86_64.exe"
sed "s|@FROM@|$2|" install/install.ps1 > "$1/install.ps1"
cd "$1" && sha256sum farfold-*-* > SHA256SUMS

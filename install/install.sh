#!/bin/sh
# Installs farfold for this user, and asks for the invite. For Linux and macOS.
#   curl -fsSL <address>/install.sh | sh -s -- [invite]
#   To remove it again: farfold service uninstall
#   With --server, as root: shares folders of this computer. --user says who can read them.
set -eu
FROM="${FARFOLD_FROM:-@FROM@}"
say() { printf '%s\n' "$*"; }
die() { say "Error: $*" >&2; exit 1; }

server=no; user=root; invite=
while [ $# -gt 0 ]; do
  case "$1" in
    --server) server=yes ;;
    --user) shift; [ $# -gt 0 ] || die "--user needs a name"; user=$1 ;;
    farfold2_*) invite=$1 ;;
    *) die "unknown option: $1" ;;
  esac
  shift
done

case "$(uname -s)" in
  Linux)
    [ "$(uname -m)" = x86_64 ] || die "there is no build for $(uname -m) yet"
    file=farfold-linux-x86_64
    sum() { sha256sum "$1"; }
    command -v systemctl >/dev/null || die "farfold needs systemd" ;;
  Darwin)
    [ $server = no ] || die "a Mac can only open drives. The shared folders must be on Linux"
    # A program for Intel can start this on a new Mac. Then `uname` says x86_64 too.
    if [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then file=farfold-macos-arm64; else die "there is no build for Macs with Intel yet"; fi
    sum() { shasum -a 256 "$1"; } ;;
  *) die "this installer is for Linux and macOS" ;;
esac
command -v curl >/dev/null || die "farfold needs curl for the installation"
if [ $server = yes ]; then
  [ "$(id -u)" = 0 ] || die "--server needs root: use sudo"
  id "$user" >/dev/null 2>&1 || die "no user has the name $user"
else
  [ "$(id -u)" != 0 ] || die "drives belong to a normal user: do not use sudo"
  # macOS has all that it needs.
  if [ "$(uname -s)" = Linux ]; then
    command -v fusermount3 >/dev/null || die "farfold needs FUSE. Install the package fuse3, and start this again"
    [ -r /dev/fuse ] || die "this computer has no /dev/fuse"
  fi
fi

t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
say "Downloading farfold"
curl -fsSL "$FROM/$file" -o "$t/farfold" || die "cannot download $file"
curl -fsSL "$FROM/SHA256SUMS" -o "$t/sums"
want=$(sed -n 's/^\([0-9a-f]\{64\}\) [ *]'"$file"'$/\1/p' "$t/sums")
have=$(sum "$t/farfold" | cut -d' ' -f1)
[ -n "$want" ] && [ "$want" = "$have" ] || die "the download is damaged. Try again"
chmod 755 "$t/farfold"

if [ $server = yes ]; then
  "$t/farfold" service install --user "$user"
  say; say "Now share a folder:   sudo farfold --dir /var/lib/farfold share /path/to/folder --name files"
  say "and invite a computer: sudo farfold --dir /var/lib/farfold invite"
  exit 0
fi

"$t/farfold" service install
f="$HOME/.local/bin/farfold"
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) say "Add ~/.local/bin to your PATH to use the command farfold" ;; esac
# With `curl | sh`, the input is the script. The questions need the terminal.
if (: < /dev/tty) 2>/dev/null; then
  if [ -z "$invite" ]; then
    printf 'The invite (Enter: later): ' > /dev/tty
    read -r invite < /dev/tty || true
  fi
  [ -z "$invite" ] || "$f" join "$invite" < /dev/tty
elif [ -n "$invite" ]; then
  "$f" join "$invite"
fi
[ -n "$invite" ] || say "When you have an invite: farfold join <invite>"

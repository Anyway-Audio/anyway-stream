#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Installs the prebuilt `anyway` command from a GitHub release of Anyway
# Stream, on Linux (x86-64, arm64; glibc 2.35 or later) or macOS (Apple
# silicon). It downloads the archive for this machine and the release's
# SHA256SUMS, checks the archive against it, and installs `anyway` into
# PREFIX/bin (default ~/.local/bin) and its licence and notices into
# PREFIX/share/doc/anyway-stream. It never runs sudo: on Linux it prints the
# one `sudo setcap` line the command needs, for you to run.
#
# Usage: sh install.sh [--version VERSION] [--prefix PREFIX]
#   or:  curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh | sh -s -- [options]
#   --version V   the release to install, e.g. 0.1.0-beta.4 (default: the
#                 newest release, pre-releases included, that has a build
#                 for this machine)
#   --prefix P    install into P/bin (default: $HOME/.local)
#   --help        this text
# Environment: ANYWAY_VERSION and ANYWAY_PREFIX are read as the two
# options; ANYWAY_RELEASES_URL replaces
# https://github.com/Anyway-Audio/anyway-stream/releases/download (for a
# mirror or a test).
#
# Needs: curl or wget, tar, and sha256sum or shasum.

set -eu

repo="Anyway-Audio/anyway-stream"
version="${ANYWAY_VERSION:-}"
prefix="${ANYWAY_PREFIX:-}"
releases="${ANYWAY_RELEASES_URL:-https://github.com/$repo/releases/download}"
api="https://api.github.com/repos/$repo/releases?per_page=30"
min_glibc="2.35"

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
usage() {
  cat <<'USAGE'
Installs the prebuilt `anyway` command (Anyway Stream) for Linux or macOS.

Usage: sh install.sh [--version VERSION] [--prefix PREFIX]
  --version V   the release to install, e.g. 0.1.0-beta.4 (default: the
                newest release that has a build for this machine)
  --prefix P    install into P/bin (default: $HOME/.local)
  --help        this text

Environment: ANYWAY_VERSION, ANYWAY_PREFIX (the two options), and
ANYWAY_RELEASES_URL (a mirror of the releases' download folder).
It never runs sudo; on Linux it prints the setcap line to run.
USAGE
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version) [ "$#" -ge 2 ] || die "--version needs a value"; version="$2"; shift 2 ;;
    --version=*) version="${1#*=}"; shift ;;
    --prefix) [ "$#" -ge 2 ] || die "--prefix needs a value"; prefix="$2"; shift 2 ;;
    --prefix=*) prefix="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option '$1' (try --help)" ;;
  esac
done

version="${version#v}"
case "$version" in
  "") ;;
  *[!0-9A-Za-z.+-]*) die "'$version' is not a version (want e.g. 0.1.0-beta.4)" ;;
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) die "'$version' is not a version (want e.g. 0.1.0-beta.4)" ;;
esac

if [ -z "$prefix" ]; then
  [ -n "${HOME:-}" ] || die "HOME is not set; give --prefix"
  prefix="$HOME/.local"
fi
case "$prefix" in
  /*) ;;
  *) prefix="$(pwd)/${prefix#./}" ;;
esac
bindir="$prefix/bin"
docdir="$prefix/share/doc/anyway-stream"

# --- What machine this is ---------------------------------------------------

os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Linux)
    case "$arch" in
      x86_64|amd64) arch=x86_64 ;;
      aarch64|arm64) arch=aarch64 ;;
      *) die "no prebuilt binary for Linux on '$arch' (x86_64 and aarch64 only); build from source: cargo install anyway-cli" ;;
    esac
    # A 64-bit kernel can run a 32-bit system (Raspberry Pi OS 32-bit does).
    if [ "$(getconf LONG_BIT 2>/dev/null || echo 64)" = 32 ]; then
      die "this is a 32-bit system on a 64-bit kernel; the prebuilt binary is 64-bit only. Build from source: cargo install anyway-cli"
    fi
    # The binary is built against glibc; musl systems (Alpine) cannot run it.
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
    case "$glibc" in
      "glibc "*) glibc=${glibc#glibc } ;;
      *) die "no GNU C library found (musl or another libc?); the prebuilt binary needs glibc $min_glibc or later. Build from source: cargo install anyway-cli" ;;
    esac
    g_major=${glibc%%.*}; g_rest=${glibc#*.}; g_minor=${g_rest%%.*}
    m_major=${min_glibc%%.*}; m_minor=${min_glibc#*.}
    case "$g_major$g_minor" in
      *[!0-9]*|"") die "could not read the glibc version ('$glibc')" ;;
    esac
    if [ "$g_major" -lt "$m_major" ] || { [ "$g_major" -eq "$m_major" ] && [ "$g_minor" -lt "$m_minor" ]; }; then
      die "glibc $glibc is older than $min_glibc, which the prebuilt binary needs. Build from source: cargo install anyway-cli"
    fi
    target="$arch-unknown-linux-gnu"
    ;;
  Darwin)
    # Under Rosetta, uname says x86_64 on an Apple silicon Mac.
    if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
      arch=arm64
    fi
    case "$arch" in
      arm64|aarch64) target="aarch64-apple-darwin" ;;
      *) die "no prebuilt binary for Intel Macs; build from source: cargo install anyway-cli" ;;
    esac
    ;;
  *)
    die "no installer for '$os'. Windows: download the .zip from https://github.com/$repo/releases (Windows is not supported yet)"
    ;;
esac

# --- Tools --------------------------------------------------------------------

if command -v curl >/dev/null 2>&1; then
  fetch() { curl --proto '=https,file' --proto-redir '=https' --fail --silent --show-error --location --retry 3 -o "$2" "$1"; }
  fetch_stdout() { curl --proto '=https' --proto-redir '=https' --fail --silent --show-error --location --retry 3 \
    -H 'Accept: application/vnd.github+json' "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget --quiet --https-only -O "$2" "$1"; }
  fetch_stdout() { wget --quiet --https-only --header='Accept: application/vnd.github+json' -O - "$1"; }
else
  die "needs curl or wget"
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  die "needs sha256sum or shasum"
fi
command -v tar >/dev/null 2>&1 || die "needs tar"

# --- Which release --------------------------------------------------------

if [ -z "$version" ]; then
  # The newest release with a build for this target. GitHub's
  # releases/latest leaves out pre-releases, and every release so far is
  # one, so the list is read instead (newest first). Each download URL is
  # .../releases/download/v<version>/anyway-<version>-<target>.tar.gz.
  list=$(fetch_stdout "$api") || die "could not read the list of releases from $api"
  url=$(printf '%s\n' "$list" | tr ',' '\n' \
    | sed -n 's|.*"browser_download_url" *: *"\([^"]*/anyway-[^"/]*-'"$target"'\.tar\.gz\)".*|\1|p' \
    | head -n 1)
  [ -n "$url" ] || die "no release has a build for $target yet; build from source: cargo install anyway-cli"
  file=${url##*/}
  version=${file#anyway-}
  version=${version%-"$target".tar.gz}
fi

tag="v$version"
archive="anyway-$version-$target.tar.gz"
base="$releases/$tag"

# --- Download and check ------------------------------------------------------

tmp=$(mktemp -d 2>/dev/null || mktemp -d -t anyway-install) || die "could not make a temporary folder"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' HUP INT TERM

say "Anyway Stream $version for $target"
say "  from $base/"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "could not download $base/SHA256SUMS (is $version a release with binaries?)"
fetch "$base/$archive" "$tmp/$archive" || die "could not download $base/$archive"

want=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
[ -n "$want" ] || die "SHA256SUMS has no line for $archive"
got=$(sha256 "$tmp/$archive")
if [ "$got" != "$want" ]; then
  die "checksum mismatch for $archive: got $got, SHA256SUMS says $want. Nothing was installed."
fi
say "  checksum ok: $got"

(cd "$tmp" && tar -xzf "$archive") || die "could not unpack $archive"
src="$tmp/anyway-$version-$target"
[ -f "$src/anyway" ] || die "$archive does not hold anyway-$version-$target/anyway"

# --- Install -------------------------------------------------------------------

mkdir -p "$bindir" 2>/dev/null || die "could not create $bindir; give a --prefix you can write to"
[ -w "$bindir" ] || die "$bindir is not writable by $(id -un 2>/dev/null || echo you); give a --prefix you can write to (this script never runs sudo)"
# Copied beside the old one, then renamed over it: a running copy is not
# disturbed, and a failed copy leaves the old one in place.
cp "$src/anyway" "$bindir/.anyway.new.$$" || die "could not write into $bindir"
chmod 755 "$bindir/.anyway.new.$$"
mv -f "$bindir/.anyway.new.$$" "$bindir/anyway" || { rm -f "$bindir/.anyway.new.$$"; die "could not replace $bindir/anyway"; }

if mkdir -p "$docdir" 2>/dev/null; then
  for f in LICENSE README.md CHANGELOG.md COMMERCIAL.md TRADEMARKS.md THIRD-PARTY-NOTICES.txt; do
    if [ -f "$src/$f" ]; then cp "$src/$f" "$docdir/$f"; fi
  done
fi

say "Installed $bindir/anyway"
say "  licence and notices: $docdir/"
"$bindir/anyway" --version 2>/dev/null || say "  (note: $bindir/anyway --version did not run here)"

case ":${PATH:-}:" in
  *":$bindir:"*) ;;
  *)
    say ""
    say "$bindir is not on your PATH. Add it, for example in ~/.profile:"
    say "  export PATH=\"$bindir:\$PATH\""
    ;;
esac

if [ "$os" = Linux ]; then
  say ""
  say "One more step on Linux, which this script does not do for you:"
  say ""
  say "  sudo setcap cap_net_bind_service,cap_sys_nice+ep $bindir/anyway"
  say ""
  say "Why: PTP uses UDP ports 319 and 320, which Linux keeps for root"
  say "(cap_net_bind_service), and 'anyway send' wants real-time scheduling"
  say "(cap_sys_nice). setcap gives this one file those two rights and no"
  say "others, so the command itself never runs as root. Run it again after"
  say "every reinstall or update: replacing the file removes them. It has no"
  say "effect on a file system mounted nosuid."
  say "The firewall (UDP 319-320 and IGMP): README, \"On a fresh Linux machine\"."
fi

if [ "$os" = Darwin ]; then
  say ""
  say "macOS: this build is not signed with a Developer ID or notarized yet."
  say "Downloaded by this script it is not quarantined and runs as it is."
fi

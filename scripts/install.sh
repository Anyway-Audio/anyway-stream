#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Installs the prebuilt `anyway` command from a GitHub release of Anyway
# Stream, on Linux (x86-64, arm64; glibc 2.35 or later) or macOS (Apple
# silicon). It downloads the archive for this machine and the release's
# SHA256SUMS, checks the archive against it and, where the GitHub CLI (`gh`)
# is installed and signed in, checks the archive's build attestation (that
# Anyway Stream's release workflow built this very file, at this version's
# tag: nothing is installed if it did not), and installs `anyway` into
# PREFIX/bin (default ~/.local/bin) and its licence and notices into
# PREFIX/share/doc/anyway-stream. It never runs sudo: on Linux it prints the
# one `sudo setcap` line the command needs, for you to run.
#
# What is checked, and what is still trusted (docs/verifying-downloads.md).
# SHA256SUMS comes from the same release as the archive and is not signed:
# it shows the download is whole, not who made it. The attestation is the
# check of that: it is signed through Sigstore with the identity of the
# GitHub Actions run that built the file, and it is taken only for this
# repository, its workflow .github/workflows/release.yml, this version's
# tag, the commit that tag names (which must be on main) and a runner of
# GitHub's. A file put into a release by hand, or by anything but that
# workflow, has none and is refused. It does not show that the workflow or
# the source at that tag is what it should be: that rests on who may change
# main and make a v* tag (a setting of the repository: verifying-downloads.md).
# Still trusted: GitHub (its Actions runners and its account of which
# workflow ran), Sigstore, the people who can change this repository's main
# and tag it, this script itself, and `gh`. Without `gh`, or with it
# not signed in, the attestation is not checked and the script says so: then
# the release itself is trusted too. Releases up to 0.1.0-beta.7 were made
# before attestations and have none: their archives are installed only if
# they are the files that were in those releases on 2026-12-22, by their
# SHA-256, kept in this script.
#
# Usage: sh install.sh [--version VERSION] [--prefix PREFIX]
#   or:  curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh | sh -s -- [options]
#   --version V   the release to install, e.g. 0.1.0-beta.4 (default: the
#                 newest release, pre-releases included, that has a build
#                 for this machine)
#   --prefix P    install into P/bin (default: $HOME/.local)
#   --require-attestation  install nothing unless the build attestation
#                 was checked (so: needs `gh`, signed in, and a release that
#                 has attestations)
#   --no-attestation  do not check the build attestation (SHA256SUMS only)
#   --help        this text
# Environment: ANYWAY_VERSION and ANYWAY_PREFIX are read as the two
# options; ANYWAY_RELEASES_URL replaces
# https://github.com/Anyway-Audio/anyway-stream/releases/download (for a
# mirror or a test; the attestation is asked of GitHub all the same, by the
# file's SHA-256); ANYWAY_ATTESTATION is auto (the default: checked where
# `gh` can), require or off, as the two options.
#
# Needs: curl or wget, tar, and sha256sum or shasum. To check the build
# attestation: the GitHub CLI (`gh`, with `gh attestation verify`), signed in.

set -eu

repo="Anyway-Audio/anyway-stream"
version="${ANYWAY_VERSION:-}"
prefix="${ANYWAY_PREFIX:-}"
attestation="${ANYWAY_ATTESTATION:-auto}"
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
  --require-attestation  install nothing unless the download's build
                attestation was checked (needs the GitHub CLI, gh, signed in)
  --no-attestation  do not check it: the release's SHA256SUMS only
  --help        this text

The download is checked against the release's SHA256SUMS (that it is whole)
and, where gh is installed and signed in, against its build attestation (that
Anyway Stream's release workflow built it, at that version's tag). Without gh
the second check is not made, and the script says so.

Environment: ANYWAY_VERSION, ANYWAY_PREFIX (the two options),
ANYWAY_ATTESTATION (auto, require or off), and
ANYWAY_RELEASES_URL (a mirror of the releases' download folder).
It never runs sudo; on Linux it prints the setcap line to run.
USAGE
}

# A version is MAJOR.MINOR.PATCH, digits only, with an optional
# pre-release part after '-' (letters, digits, dots and hyphens, no empty
# part): 0.1.0, 0.1.0-beta.4.
valid_version() {
  _v=$1
  _core=${_v%%-*}
  case "$_core" in
    *[!0-9.]*|.*|*.|*..*) return 1 ;;
    *.*.*.*) return 1 ;;
    *.*.*) ;;
    *) return 1 ;;
  esac
  if [ "$_core" != "$_v" ]; then
    _pre=${_v#*-}
    case "$_pre" in
      ""|*[!0-9A-Za-z.-]*|.*|*.|*..*) return 1 ;;
    esac
  fi
  return 0
}

# Single quotes around a value, for a line meant to be pasted into a shell.
shell_quote() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

# The archives of the releases made before attestations (up to 0.1.0-beta.7), by SHA-256, as
# they were in the releases on 2026-12-22 (GitHub's own record of each file's SHA-256, which
# was also each release's SHA256SUMS). The list is closed: nothing is ever added to it. A
# file of one of those versions is installed only when it is one of these, so that such a
# release cannot be changed afterwards, with its SHA256SUMS, and still install.
unattested_archives() {
  cat <<'PINS'
7b6e37b2ba5282ff44ab0cadd448477258826bdfaf451b90a19e20095fc27d4d  anyway-0.1.0-beta.4-aarch64-apple-darwin.tar.gz
b95d8c789c4324309e48e260dfbb6111977707047120199d299a82d845f67737  anyway-0.1.0-beta.4-aarch64-unknown-linux-gnu.tar.gz
169db5e1e381ef5a5e5499490c515ea5f85cabc865d0c9d8541190f5c93e9c49  anyway-0.1.0-beta.4-x86_64-unknown-linux-gnu.tar.gz
049a2a02f91039cbb8b42703ce4d4a4fdd644ca1d5bb6d1799c637ba51ac86a2  anyway-0.1.0-beta.5-aarch64-apple-darwin.tar.gz
7ab3a3498f34a01c909c8e3089b8f9efae00b6f79cdaecbce338ec76a1cdf39a  anyway-0.1.0-beta.5-aarch64-unknown-linux-gnu.tar.gz
67649174b9a2ceaf4458ebc03007c8f0ae11744574167d8fe69663b73da8e65a  anyway-0.1.0-beta.5-x86_64-unknown-linux-gnu.tar.gz
adeb867c7c4268800ad051f0b6fada7178231e76de1ef78cf581dd99a7d962b2  anyway-0.1.0-beta.6-aarch64-apple-darwin.tar.gz
65aeb18c547f9bf676f881c444e274d25f29a8904d435da9bc47d3fc694bd87f  anyway-0.1.0-beta.6-aarch64-unknown-linux-gnu.tar.gz
b9b2890228e9835a9f9c3ce7a3b20623e67ba685417df2d9dbf44862efc17164  anyway-0.1.0-beta.6-x86_64-unknown-linux-gnu.tar.gz
e91df7558272567e7d1ac4a487344346996017c24d1579348062cf011e95bce4  anyway-0.1.0-beta.7-aarch64-apple-darwin.tar.gz
ce25d64ac257ad899e88a9b188469c847e6757727ec9d265cff68ceccb13f163  anyway-0.1.0-beta.7-aarch64-unknown-linux-gnu.tar.gz
765d23e614ba97dab62f59ca2157523c5bfa3fcca27164dfaaac812da1be005a  anyway-0.1.0-beta.7-x86_64-unknown-linux-gnu.tar.gz
PINS
}

# The build attestation of a downloaded file (see "What is checked" at the
# top): that this repository's release workflow built it, from this version's
# tag, at the commit that tag names, which is on main, on a runner of
# GitHub's. `gh api` reads the tag and whether its commit is on main;
# `gh attestation verify` asks GitHub for the attestations of the file's
# SHA-256 and checks their Sigstore signatures. Ends the script, with nothing
# installed, when any of that does not hold; says so and goes on when the
# check cannot be made (no gh, or gh not signed in: its status 4), unless one
# was required. A release from before attestations has none: its file must be
# one of unattested_archives. $2 is the file's SHA-256. Uses $version, $tag,
# $repo and $attestation.
check_attestation() {
  _file=$1
  _sum=$2
  _name=${_file##*/}
  if [ "$attestation" = off ]; then
    say "  build attestation: not checked (turned off); SHA256SUMS alone vouches for this download."
    return 0
  fi
  case "$version" in
    0.1.0-alpha.*|0.1.0-beta.[1-7])
      unattested_archives | grep -q -x -F -- "$_sum  $_name" ||
        die "REFUSED: $version was released before attestations, and $_name is not the file that was in that release on 2026-12-22 (by its SHA-256, kept in this script). Nothing was installed. (--no-attestation installs on SHA256SUMS alone.)"
      if [ "$attestation" = require ]; then
        die "$_name has no build attestation: $version was released before attestations. Nothing was installed (--require-attestation)."
      fi
      say "  build attestation: none: $version was released before attestations."
      say "  It is the file that was in that release on 2026-12-22 (by its SHA-256, kept in this script); who built it is not shown."
      return 0 ;;
  esac
  _why=""
  if ! command -v gh >/dev/null 2>&1; then
    _why="the GitHub CLI (gh) is not installed"
  elif ! gh attestation verify --help 2>/dev/null | grep -q -- '--source-digest'; then
    _why="this gh is too old to check one (it has no 'gh attestation verify --source-digest')"
  else
    # The tag itself (refs/tags/TAG: a branch of that name is not asked about), and the
    # commit it names. A signed or annotated tag is an object of its own, which names it.
    _status=0
    _ref=$(gh api "repos/$repo/git/ref/tags/$tag" --jq '.object.type + " " + .object.sha' 2>&1) || _status=$?
    if [ "$_status" = 0 ] && [ "${_ref%% *}" = tag ]; then
      _ref=$(gh api "repos/$repo/git/tags/${_ref#* }" --jq '.object.type + " " + .object.sha' 2>&1) || _status=$?
    fi
    if [ "$_status" = 4 ]; then
      _why="gh is not signed in (gh auth login, then run this again)"
    else
      _refused="Nothing was installed. (If GitHub could not be reached, try again; --no-attestation installs on SHA256SUMS alone.)"
      _commit=${_ref#* }
      if [ "$_status" != 0 ] || [ "${_ref%% *}" != commit ] ||
         ! printf '%s\n' "$_commit" | grep -Eqx '[0-9a-f]{40}'; then
        printf '%s\n' "$_ref" | sed 's/^/  gh: /' >&2
        die "REFUSED: could not read $repo's tag $tag, which $_name should have been built from. $_refused"
      fi
      # base...head: "behind" or "identical" says main holds the commit; "ahead" or
      # "diverged", that the tag is of a commit that is not on main.
      _on=$(gh api "repos/$repo/compare/main...$_commit" --jq .status 2>&1) || {
        printf '%s\n' "$_on" | sed 's/^/  gh: /' >&2
        die "REFUSED: could not find whether $repo's tag $tag is on main. $_refused"
      }
      case "$_on" in
        identical|behind) ;;
        *) die "REFUSED: $repo's tag $tag ($_commit) is not on main ($_on): a release is built from main. Nothing was installed." ;;
      esac
      _out=$(gh attestation verify "$_file" --repo "$repo" \
        --signer-workflow "$repo/.github/workflows/release.yml" \
        --source-ref "refs/tags/$tag" --source-digest "$_commit" \
        --deny-self-hosted-runners 2>&1) || _status=$?
      case "$_status" in
        0)
          say "  build attestation ok: signed for a run of $repo's release workflow, on a runner of"
          say "  GitHub's, at the tag $tag (commit $_commit, which is on main)."
          say "  That is where this file was built, as GitHub and Sigstore say; it is not a check of the source."
          return 0 ;;
        4) _why="gh is not signed in (gh auth login, then run this again)" ;;
        *)
          printf '%s\n' "$_out" | sed 's/^/  gh: /' >&2
          die "REFUSED: $_name has no build attestation that passes: nothing shows that $repo's release workflow built it at $tag ($_commit). $_refused" ;;
      esac
    fi
  fi
  if [ "$attestation" = require ]; then
    die "the build attestation of $_name could not be checked: $_why. Nothing was installed (--require-attestation)."
  fi
  say "  build attestation: NOT checked: $_why."
  say "  The checksum shows the download is whole, not who built it: this release on GitHub is trusted as it is."
  return 0
}

# The whole script is this function, called on the last line, so that a
# download cut short (`curl ... | sh`) runs nothing.
main() {
while [ "$#" -gt 0 ]; do
  case "$1" in
    --version) [ "$#" -ge 2 ] || die "--version needs a value"; version="$2"; shift 2 ;;
    --version=*) version="${1#*=}"; shift ;;
    --prefix) [ "$#" -ge 2 ] || die "--prefix needs a value"; prefix="$2"; shift 2 ;;
    --prefix=*) prefix="${1#*=}"; shift ;;
    --require-attestation) attestation=require; shift ;;
    --no-attestation) attestation=off; shift ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown option '$1' (try --help)" ;;
  esac
done

case "$attestation" in
  auto|require|off) ;;
  *) die "ANYWAY_ATTESTATION is auto, require or off (got '$attestation')" ;;
esac
version="${version#v}"
if [ -n "$version" ] && ! valid_version "$version"; then
  die "'$version' is not a version (want e.g. 0.1.0-beta.4)"
fi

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
  # wget cannot be told to refuse a redirect to http as curl is; every URL
  # given to it must be https (checked below), and --https-only is added
  # where this wget has it (GNU wget; not BusyBox's).
  if wget --help 2>&1 | grep -q -- '--https-only'; then wget_https="--https-only"; else wget_https=""; fi
  # shellcheck disable=SC2086
  fetch() { wget --quiet $wget_https -O "$2" "$1"; }
  # shellcheck disable=SC2086
  fetch_stdout() { wget --quiet $wget_https --header='Accept: application/vnd.github+json' -O - "$1"; }
  case "$releases" in
    https://*) ;;
    *) die "with wget, ANYWAY_RELEASES_URL must be an https:// URL (got '$releases'); file:// needs curl" ;;
  esac
else
  die "needs curl or wget"
fi
case "$releases" in
  https://*|file://*) ;;
  *) die "ANYWAY_RELEASES_URL must be an https:// or file:// URL (got '$releases')" ;;
esac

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
  valid_version "$version" || die "the release list gave '$version', which is not a version"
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
check_attestation "$tmp/$archive" "$got"

(cd "$tmp" && tar -xzf "$archive") || die "could not unpack $archive"
src="$tmp/anyway-$version-$target"
[ -f "$src/anyway" ] || die "$archive does not hold anyway-$version-$target/anyway"

# --- Install -------------------------------------------------------------------

mkdir -p "$bindir" 2>/dev/null || die "could not create $bindir; give a --prefix you can write to"
[ -w "$bindir" ] || die "$bindir is not writable by $(id -un 2>/dev/null || echo you); give a --prefix you can write to (this script never runs sudo)"
# Copied beside the old one, then renamed over it: a running copy is not
# disturbed, and a failed copy leaves the old one in place.
new="$bindir/.anyway.new.$$"
cp "$src/anyway" "$new" || { rm -f "$new"; die "could not write into $bindir"; }
chmod 755 "$new" || { rm -f "$new"; die "could not make $new executable"; }
mv -f "$new" "$bindir/anyway" || { rm -f "$new"; die "could not replace $bindir/anyway"; }

docs_ok=no
if mkdir -p "$docdir" 2>/dev/null; then
  docs_ok=yes
  for f in LICENSE README.md CHANGELOG.md COMMERCIAL.md TRADEMARKS.md THIRD-PARTY-NOTICES.txt; do
    if [ -f "$src/$f" ]; then cp "$src/$f" "$docdir/$f" || docs_ok=no; fi
  done
fi

say "Installed $bindir/anyway"
if [ "$docs_ok" = yes ]; then
  say "  licence and notices: $docdir/"
else
  say "  (could not copy the licence and notices into $docdir; they are in the archive)"
fi
"$bindir/anyway" --version 2>/dev/null || say "  (note: $bindir/anyway --version did not run here)"

case ":${PATH:-}:" in
  *":$bindir:"*) ;;
  *)
    say ""
    say "$bindir is not on your PATH. Add it, for example in ~/.profile:"
    say "  export PATH=$(shell_quote "$bindir"):\"\$PATH\""
    ;;
esac

if [ "$os" = Linux ]; then
  say ""
  say "One more step on Linux, which this script does not do for you:"
  say ""
  say "  sudo setcap cap_net_bind_service,cap_sys_nice+ep $(shell_quote "$bindir/anyway")"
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
}

main "$@"

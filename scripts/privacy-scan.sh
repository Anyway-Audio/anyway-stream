#!/usr/bin/env bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Fails if the tracked files, or the files of any crate `cargo publish`
# would upload, hold private network detail. Two layers:
#
# (a) Generic patterns, which need no list of secrets:
#     - private IPv4 addresses (dotted, or as Rust's `Ipv4Addr::new(a, b,
#       c, d)` and `Ipv4Addr::from([a, b, c, d])`): 10/8, 172.16/12, 192.168/16, 100.64/10
#       (carrier-grade NAT and overlay networks), 169.254/16 (link-local).
#       Documentation ranges (192.0.2/24, 198.51.100/24, 203.0.113/24),
#       loopback, 0.0.0.0, multicast (224/4) and public addresses are not
#       reported; nor are the bases of the private ranges (10.0.0.0 and so
#       on), which name a range, not a machine.
#     - MAC addresses and EUI-64 clock identities (written with `:` or `-`,
#       as 16 hex digits with `fffe` in the middle, as `xxxxxx.fffe.xxxxxx`,
#       or as eight `0x` bytes with `0xff, 0xfe` in the middle) unless
#       obviously synthetic: a group (multicast) address, all octets the
#       same, a device part below 0x000100, or a device part counting up
#       (123456, 334455).
#     - home folders: /home/<name> and /Users/<name>, except placeholder
#       names (user, you, runner, ...).
#     - mail addresses, except no-reply forms and documentation domains
#       (example.com/.net/.org, .example, .test, .invalid, .localhost).
#     Anything else that is not private goes in the allow-list
#     (scripts/privacy-allowlist.txt), one entry per line with a reason.
#
# (b) An optional private deny-list: a file of fixed strings, one per line
#     (`#` starts a comment), matched without regard to case. Its path is
#     given in PARADISO_PRIVACY_DENYLIST and it is never committed. A match
#     is reported by file and line only, never by the text matched.
#
# Usage: scripts/privacy-scan.sh [--no-packages] [--allowlist FILE] [--dir DIR]
#   --no-packages   scan the tracked files only, not the packaged crates
#   --allowlist F   use F as the allow-list (default scripts/privacy-allowlist.txt)
#   --dir DIR       scan every file under DIR instead of the repository
#                   (no git, no packages; for the script's own tests)
# Exit status: 0 clean, 1 findings, 2 usage or setup error.

set -euo pipefail
export LC_ALL=C

packages=1
dir=
allowlist=
while [ $# -gt 0 ]; do
  case "$1" in
    --no-packages) packages=0 ;;
    --allowlist) allowlist=${2:?--allowlist needs a file}; shift ;;
    --dir) dir=${2:?--dir needs a folder}; shift ;;
    -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d'; exit 0 ;;
    *) echo "privacy-scan: unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

[ -z "$allowlist" ] || allowlist=$(realpath -m "$allowlist")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ -n "$dir" ]; then
  root=$(cd "$dir" && pwd)
  packages=0
else
  root=$(git rev-parse --show-toplevel)
fi
cd "$root"
if [ -z "$allowlist" ]; then
  allowlist="$root/scripts/privacy-allowlist.txt"
fi
shown_allowlist=$(realpath -m --relative-to="$root" "$allowlist")

# ---- The allow-list: `path GLOB -- reason` or `match TOKEN GLOB -- reason`.
# GLOB is a shell pattern on the repository-relative path (`*` crosses `/`).
# TOKEN is written as the scan reports it (MAC and EUI-64 in lower case with
# `-`). Every entry needs a reason.
: >"$work/allow.path"
: >"$work/allow.match"
if [ -f "$allowlist" ]; then
  n=0
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n + 1))
    case "$line" in '' | '#'*) continue ;; esac
    rule=${line%% -- *}
    reason=${line#* -- }
    if [ "$rule" = "$line" ] || [ -z "${reason// /}" ]; then
      echo "privacy-scan: $shown_allowlist:$n: entry has no ' -- reason'" >&2
      exit 2
    fi
    read -r kind a b extra <<<"$rule"
    case "$kind" in
      path)
        if [ -z "$a" ] || [ -n "$b" ]; then echo "privacy-scan: $shown_allowlist:$n: want 'path GLOB -- reason'" >&2; exit 2; fi
        printf '%s\t%s\n' "$n" "$a" >>"$work/allow.path" ;;
      match)
        if [ -z "$b" ] || [ -n "$extra" ]; then echo "privacy-scan: $shown_allowlist:$n: want 'match TOKEN GLOB -- reason'" >&2; exit 2; fi
        printf '%s\t%s\t%s\n' "$n" "$a" "$b" >>"$work/allow.match" ;;
      *) echo "privacy-scan: $shown_allowlist:$n: unknown kind '$kind'" >&2; exit 2 ;;
    esac
  done <"$allowlist"
elif [ -n "$dir" ]; then
  : # a test may scan with no allow-list
else
  echo "privacy-scan: no allow-list at $allowlist" >&2
  exit 2
fi

: >"$work/used"
path_allowed() { # $1 = path; prints nothing, returns 0 if a path rule covers it
  local n glob
  while IFS=$'\t' read -r n glob; do
    # shellcheck disable=SC2053 # the glob is meant to match as a pattern
    if [[ $1 == $glob ]]; then echo "$n" >>"$work/used"; return 0; fi
  done <"$work/allow.path"
  return 1
}

# ---- The files: tracked ones (or all under --dir), less path-allowed ones.
if [ -n "$dir" ]; then
  (find . -type f | sed 's|^\./||' | sort) >"$work/all"
else
  git ls-files >"$work/all"
fi

# The packaged crates: every Cargo.toml with a [package] that is not
# `publish = false`, in both workspaces. `cargo package --list` names the
# files of the .crate; each is mapped back to the file it is made from.
# Generated ones are made from files scanned anyway: Cargo.toml (from
# Cargo.toml.orig and the workspace's Cargo.toml), Cargo.lock (from the
# workspace's Cargo.lock), .cargo_vcs_info.json (a commit and a relative
# path only).
: >"$work/packaged"
crates=0
if [ "$packages" = 1 ]; then
  while IFS= read -r manifest; do
    grep -q '^\[package\]' "$manifest" || continue
    grep -qE '^publish *= *false' "$manifest" && continue
    cdir=$(dirname "$manifest")
    name=$(sed -n 's/^name *= *"\(.*\)"/\1/p' "$manifest" | head -n1)
    readme=$(sed -n 's/^readme *= *"\(.*\)"/\1/p' "$manifest" | head -n1)
    if ! cargo package --list --allow-dirty --quiet --manifest-path "$manifest" >"$work/list" 2>"$work/list.err"; then
      echo "privacy-scan: cargo package --list failed for $name:" >&2
      cat "$work/list.err" >&2
      exit 2
    fi
    crates=$((crates + 1))
    while IFS= read -r entry; do
      case "$entry" in
        Cargo.toml | Cargo.lock | .cargo_vcs_info.json) continue ;;
        Cargo.toml.orig) src="$manifest" ;;
        *)
          if [ -n "$readme" ] && [ "$entry" = "$(basename "$readme")" ] && [ ! -e "$cdir/$entry" ]; then
            src="$cdir/$readme"
          else
            src="$cdir/$entry"
          fi ;;
      esac
      src=$(realpath -m --relative-to="$root" "$src")
      if [ ! -f "$src" ]; then
        echo "privacy-scan: $name packages '$entry', which is not a file here ($src)" >&2
        exit 2
      fi
      printf '%s\t%s\n' "$src" "$name" >>"$work/packaged"
    done <"$work/list"
  done < <(grep -E '(^|/)Cargo\.toml$' "$work/all")
  # Packaged files that are not tracked (untracked files cargo would take).
  cut -f1 "$work/packaged" | sort -u | comm -23 - <(sort -u "$work/all") >"$work/extra"
  cat "$work/extra" >>"$work/all"
fi

: >"$work/scan"
skipped=0
while IFS= read -r f; do
  [ -f "$f" ] || continue # a tracked file deleted in the working tree
  if path_allowed "$f"; then skipped=$((skipped + 1)); continue; fi
  printf '%s\n' "$f" >>"$work/scan"
done < <(sort -u "$work/all")

# The file names themselves, as one more file.
mkdir -p "$work/names"
cp "$work/scan" "$work/names/file-names"

files=$(wc -l <"$work/scan")

# ---- (a) Generic patterns. Each grep prints path:line:match.
hex='[0-9A-Fa-f]'
g() { # $1 = kind, $2 = extended regex
  { tr '\n' '\0' <"$work/scan"; printf '%s\0' "$work/names/file-names"; } |
    xargs -0 grep -HnoIE -e "$2" -- 2>/dev/null |
    sed "s|^$work/names/file-names:|(file names):|" |
    sed "s|^|$1\t|" || true
}
{
  g ipv4 '\b[0-9]{1,3}(\.[0-9]{1,3}){3}\b'
  g ipv4 'Ipv4Addr::(new|from)\(\[? *[0-9]{1,3}, *[0-9]{1,3}, *[0-9]{1,3}, *[0-9]{1,3}'
  g mac "\b$hex{2}([:-]$hex{2}){5}([:-]$hex{2}){0,2}\b"
  g eui "\b(0x)?$hex{6}[Ff]{2}[Ff][Ee]$hex{6}\b"
  g eui "\b$hex{6}\.[Ff]{2}[Ff][Ee]\.$hex{6}\b"
  g eui "0x$hex{2}, *0x$hex{2}, *0x$hex{2}, *0x[Ff]{2}, *0x[Ff][Ee], *0x$hex{2}, *0x$hex{2}, *0x$hex{2}"
  g home '/(home|Users)/[A-Za-z0-9._-]+'
  g mail '[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}\b'
} >"$work/candidates"

awk -F'\t' '
function hexval(s,   i, v, c) {
  v = 0; s = tolower(s)
  for (i = 1; i <= length(s); i++) { c = index("0123456789abcdef", substr(s, i, 1)) - 1; v = v * 16 + c }
  return v
}
# Lower case, octets joined by "-", from any of the written forms.
function canon(t,   s, out, i) {
  s = tolower(t); gsub(/0x/, "", s); gsub(/[^0-9a-f]/, "", s)
  out = ""
  for (i = 1; i <= length(s); i += 2) out = out (out == "" ? "" : "-") substr(s, i, 2)
  return out
}
function synthetic(c,   o, n, nic, i, same, d, prev, up) {
  n = split(c, o, "-")
  if (n != 6 && n != 8) return 1           # not an address (7 octets)
  if (hexval(o[1]) % 2 == 1) return 1      # a group address: multicast, PTP, broadcast
  same = 1
  for (i = 2; i <= n; i++) if (o[i] != o[1]) same = 0
  if (same) return 1
  nic = o[n-2] o[n-1] o[n]
  if (hexval(nic) < 256) return 1
  up = 1; prev = -1
  for (i = 1; i <= 6; i++) {
    d = hexval(substr(nic, i, 1))
    if (prev >= 0 && (d < prev || d > prev + 1)) up = 0
    prev = d
  }
  return up
}
{
  kind = $1; rest = $2
  p = index(rest, ":"); path = substr(rest, 1, p - 1); rest = substr(rest, p + 1)
  p = index(rest, ":"); line = substr(rest, 1, p - 1); tok = substr(rest, p + 1)
  if (kind == "ipv4") {
    if (tok ~ /^Ipv4Addr/) { sub(/^[^(]*\(\[? */, "", tok); gsub(/, */, ".", tok) }
    split(tok, q, ".")
    if (q[1] > 255 || q[2] > 255 || q[3] > 255 || q[4] > 255) next
    a = q[1] + 0; b = q[2] + 0
    priv = (a == 10) || (a == 172 && b >= 16 && b <= 31) || (a == 192 && b == 168) ||
           (a == 100 && b >= 64 && b <= 127) || (a == 169 && b == 254)
    if (!priv) next
    if (tok ~ /^(10\.0\.0\.0|172\.16\.0\.0|192\.168\.0\.0|100\.64\.0\.0|169\.254\.0\.0|169\.254\.255\.255)$/) next
    print path "\t" line "\tprivate IPv4 address\t" tok
  } else if (kind == "mac" || kind == "eui") {
    c = canon(tok)
    if (synthetic(c)) next
    print path "\t" line "\t" (split(c, o, "-") == 8 ? "EUI-64 clock identity" : "MAC address") "\t" c
  } else if (kind == "home") {
    split(tok, q, "/"); name = tolower(q[3])
    if (name ~ /^(user|users|username|you|yourname|me|name|someone|example|runner|shared|guest)$/) next
    print path "\t" line "\thome folder\t" tok
  } else if (kind == "mail") {
    t = tolower(tok); at = index(t, "@"); local = substr(t, 1, at - 1); dom = substr(t, at + 1)
    if (local ~ /^(noreply|no-reply|donotreply|do-not-reply)$/) next
    if (dom ~ /(^|\.)noreply\.github\.com$/) next
    if (t == "git@github.com") next
    if (dom ~ /^(example\.(com|net|org)|localhost)$/ || dom ~ /\.(example|test|invalid|localhost)$/) next
    print path "\t" line "\tmail address\t" tok
  }
}' "$work/candidates" | sort -u >"$work/findings.raw"

# The allow-list's `match` entries.
: >"$work/findings"
while IFS=$'\t' read -r path line kind tok; do
  ok=0
  while IFS=$'\t' read -r n atok glob; do
    # shellcheck disable=SC2053
    if [ "$tok" = "$atok" ] && [[ $path == $glob ]]; then ok=1; echo "$n" >>"$work/used"; break; fi
  done <"$work/allow.match"
  [ "$ok" = 1 ] || printf '%s:%s: %s: %s\n' "$path" "$line" "$kind" "$tok" >>"$work/findings"
done <"$work/findings.raw"

# ---- (b) The private deny-list.
deny=0
if [ -n "${PARADISO_PRIVACY_DENYLIST:-}" ]; then
  if [ ! -r "$PARADISO_PRIVACY_DENYLIST" ]; then
    echo "privacy-scan: PARADISO_PRIVACY_DENYLIST names no readable file" >&2
    exit 2
  fi
  grep -vE '^[[:space:]]*(#|$)' "$PARADISO_PRIVACY_DENYLIST" >"$work/deny" || true
  deny=$(wc -l <"$work/deny")
  if [ "$deny" -gt 0 ]; then
    { tr '\n' '\0' <"$work/scan"; printf '%s\0' "$work/names/file-names"; } |
      xargs -0 grep -HnIiF -f "$work/deny" -- 2>/dev/null |
      sed "s|^$work/names/file-names:|(file names):|" |
      awk -F: '{ print $1 ":" $2 ": deny-list entry (text not shown)" }' >>"$work/findings" || true
  fi
  echo "privacy-scan: deny-list given, $deny entries"
else
  echo "privacy-scan: deny-list not given, generic patterns only"
fi

# ---- Report.
echo "privacy-scan: $files files scanned ($skipped skipped by path rules), $crates packaged crates"
if [ "$packages" = 1 ]; then
  echo "privacy-scan: packaged files not tracked by git: $(wc -l <"$work/extra")"
  sed 's/^/  untracked, packaged: /' "$work/extra"
fi
# Entries that matched nothing are stale: said, not fatal.
if [ -s "$work/allow.path" ] || [ -s "$work/allow.match" ]; then
  cut -f1 "$work/allow.path" "$work/allow.match" | sort -u | comm -23 - <(sort -u "$work/used") |
    sed "s|^|privacy-scan: warning: allow-list line matched nothing: $shown_allowlist:|" || true
fi
if [ -s "$work/findings" ]; then
  echo "privacy-scan: FOUND $(wc -l <"$work/findings") (fix the text, or add an allow-list entry with a reason):"
  sort -u "$work/findings" | sed 's/^/  /'
  exit 1
fi
echo "privacy-scan: clean"

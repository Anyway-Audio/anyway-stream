#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# One end of a real run of `anyway link` between two places over a VPN: a
# 997 Hz tone each way, the other end's recorded and compared with a tone
# sample by sample. Start the listening end first. Linux or macOS (whose
# bash is 3.2). It keeps the machine awake; a closed lid still puts a Mac to
# sleep, so leave it open and on its charger.
#
# Usage: scripts/link-run.sh listen|call FAR-ADDRESS [SECONDS [LINK-FLAG...]]
#
# Build both ends from the same commit, and build both again when one changes:
# ends whose link messages have different versions do not hear each other, and
# the caller then says "No answer". The summary gives the version at each end.
#
# FAR-ADDRESS is the other end's address on the VPN, SECONDS the length
# (default 3600). A listening end counts from its own start, so give it more
# if the caller comes later. Further arguments go to `anyway link` (`--delay
# safe`; `--bind ADDR`, to be sure of the address this end uses).
# ANYWAY_TARGET is where `anyway` and `examples/tone_check` were built
# (default target/release of this clone).
#
# It leaves a folder DATE-ROLE in ~/link-runs, or in LINK_RUN_DIR if set:
#   summary.txt   the figures
#   link.log      a line a second, with the time
#   status.log    `anyway link status` each minute, and the VPN's path
#   far.wav       what was heard (1 GB an hour; delete it when done)
# The folder holds the VPN's addresses: do not publish it.

set -euo pipefail

[ $# -ge 2 ] || { sed -n '6,33s/^# \{0,1\}//p' "$0"; exit 2; }
role=$1 far=$2 seconds=${3:-3600}
shift $(($# < 3 ? $# : 3))
case $role in
  listen) end=(listen --from "$far") extra=60 ;; # waits for the caller, and outlasts it
  call) end=(call "$far") extra=0 ;;
  *) echo "link-run: listen or call, not $role" >&2; exit 2 ;;
esac
target=$(cd "${ANYWAY_TARGET:-$(dirname "$0")/../target/release}" && pwd)
anyway=$target/anyway check=$target/examples/tone_check
[ -x "$anyway" ] && [ -x "$check" ] || {
  echo "link-run: build first: cargo build --release -p anyway-cli, and" >&2
  echo "  cargo build --release -p anyway-stream --example tone_check" >&2
  exit 2
}
folder=${LINK_RUN_DIR:-$HOME/link-runs}/$(date +%Y%m%d-%H%M%S)-$role
(umask 077 && mkdir -p "$folder")
cd "$folder"
free_mb=$(($(df -Pk . | awk 'NR == 2 { print $4 }') / 1024))
need_mb=$(((seconds + extra) * 288000 / 1000000 + 100))
[ "$free_mb" -gt "$need_mb" ] || { echo "link-run: $need_mb MB needed, $free_mb free" >&2; exit 1; }

stamped() { while IFS= read -r line; do printf '%s %s\n' "$(date +%H:%M:%S)" "$line"; done; }
# Which way the VPN goes: straight there, or through a relay.
tailscale=$(command -v tailscale || true)
app=/Applications/Tailscale.app/Contents/MacOS/Tailscale
[ -n "$tailscale" ] || [ ! -x "$app" ] || tailscale=$app
way() { [ -z "$tailscale" ] || "$tailscale" status 2>/dev/null | grep -F "$far " || true; }

{
  echo "$role, $seconds s, $("$anyway" --version), $(uname -sm)"
  echo "began $(date)"
  way
} | tee summary.txt
echo "In $folder. Ctrl-C ends it early, with a summary."
# ${@+...}: bash 3.2 takes an empty list for an unset one.
"$anyway" link "${end[@]}" --name "$role" --tone 997 --wav far.wav \
  --seconds $((seconds + extra)) ${@+"$@"} > >(stamped >link.log) 2>&1 &
link=$!
trap 'kill -INT $link 2>/dev/null || true' INT TERM

# A sleeping laptop is not a bad line: awake while the link runs.
awake=
if command -v caffeinate >/dev/null; then
  caffeinate -is -w $link &
  awake=$!
elif command -v systemd-inhibit >/dev/null; then
  systemd-inhibit --what=sleep:idle:handle-lid-switch --why="link run" \
    tail -f --pid=$link /dev/null 2>/dev/null &
  awake=$!
fi
sleep 1
[ -n "$awake" ] && kill -0 $awake 2>/dev/null ||
  echo "This machine is not kept awake: see that it does not sleep." | tee -a summary.txt

minute=0
while kill -0 $link 2>/dev/null; do
  sleep 1 || true
  minute=$(((minute + 1) % 60))
  if [ $minute = 20 ]; then
    { "$anyway" link status || true; way; } 2>&1 | stamped >>status.log
    tail -n 1 link.log
  fi
done
wait $link || true
sleep 1

{
  echo "ended $(date)"
  way
  echo
  grep -E 'error:|messages version|Stopped\.|Recorded' link.log || true
  echo "delay raised: $(grep -c 'Delay raised' link.log || true) times;" \
    "seconds with nothing heard: $(grep -c 'Nothing heard' link.log || true)"
  echo
  echo "What was recorded (the silence at the very end is the other end leaving):"
  if [ -s far.wav ]; then "$check" far.wav 997 | tail -n 40; else echo "nothing"; fi
} | tee -a summary.txt

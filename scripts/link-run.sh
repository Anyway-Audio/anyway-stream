#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# One end of a real run of `anyway link` between two places over a VPN: a
# 997 Hz tone each way, the other end's recorded and compared with a tone
# sample by sample. Start the listening end first. Linux or macOS.
#
# Usage: scripts/link-run.sh listen|call FAR-ADDRESS [SECONDS [LINK-FLAG...]]
#
# FAR-ADDRESS is the other end's address on the VPN, SECONDS the length
# (default 3600). Further arguments go to `anyway link` (`--delay safe`).
# ANYWAY_TARGET is where `anyway` and `examples/tone_check` were built
# (default target/release of this clone).
#
# It leaves a folder link-run-DATE-ROLE in the current one:
#   summary.txt   the figures
#   link.log      a line a second, with the time
#   status.log    `anyway link status` each minute, and the VPN's path
#   far.wav       what was heard (1 GB an hour; delete it when done)
# The folder holds the VPN's addresses: do not publish it.

set -euo pipefail

[ $# -ge 2 ] || { sed -n '6,24s/^# \{0,1\}//p' "$0"; exit 2; }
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
folder=$PWD/link-run-$(date +%Y%m%d-%H%M%S)-$role
mkdir "$folder"
cd "$folder"
free_mb=$(df -Pm . | awk 'NR == 2 { print $4 }')
need_mb=$(((seconds + extra) * 288000 / 1000000 + 100))
[ "$free_mb" -gt "$need_mb" ] || { echo "link-run: $need_mb MB needed, $free_mb free" >&2; exit 1; }

stamped() { while IFS= read -r line; do printf '%s %s\n' "$(date +%H:%M:%S)" "$line"; done; }
# Which way the VPN goes: straight there, or through a relay.
way() { if command -v tailscale >/dev/null; then tailscale status 2>/dev/null | grep -F "$far " || true; fi; }

# A sleeping laptop is not a bad line.
awake=()
if command -v systemd-inhibit >/dev/null; then
  awake=(systemd-inhibit --what=sleep:idle:handle-lid-switch --why="link run")
  "${awake[@]}" true 2>/dev/null || awake=()
elif command -v caffeinate >/dev/null; then
  awake=(caffeinate -is)
fi

{
  echo "$role, $seconds s, $("$anyway" --version), $(uname -sm)"
  echo "began $(date)"
  way
} | tee summary.txt
echo "In $folder. Ctrl-C ends it early, with a summary."
"${awake[@]}" "$anyway" link "${end[@]}" --name "$role" --tone 997 --wav far.wav \
  --seconds $((seconds + extra)) "$@" > >(stamped >link.log) 2>&1 &
link=$!
trap 'pkill -INT -P $link 2>/dev/null || kill -INT $link 2>/dev/null || true' INT TERM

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
  grep -E 'error:|Stopped\.|Recorded' link.log || true
  echo "delay raised: $(grep -c 'Delay raised' link.log || true) times;" \
    "seconds with nothing heard: $(grep -c 'Nothing heard' link.log || true)"
  echo
  echo "What was recorded (the silence at the very end is the other end leaving):"
  if [ -s far.wav ]; then "$check" far.wav 997 | tail -n 40; else echo "nothing"; fi
} | tee -a summary.txt

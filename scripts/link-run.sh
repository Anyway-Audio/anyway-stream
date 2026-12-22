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
#   status.log    `anyway link status` each minute, the VPN's path, and how
#                 busy the machine is
#   ping-far.log, ping-router.log
#                 five pings a second through the VPN, and to this end's own
#                 router: which part of the way held packets up, and when
#   far.wav       what was heard (1 GB an hour; delete it when done)
# The folder holds the VPN's addresses: do not publish it.

set -euo pipefail

[ $# -ge 2 ] || { sed -n '6,37s/^# \{0,1\}//p' "$0"; exit 2; }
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

# Each line with the time. A ping that is late in both logs was held up
# between this machine and its router; in the first alone, further on.
router=$(ip route show default 2>/dev/null | awk '{ print $3; exit }')
[ -n "$router" ] || router=$(route -n get default 2>/dev/null | awk '/gateway:/ { print $2 }')
pings=
ping -i 0.2 "$far" 2>&1 | stamped >ping-far.log &
pings=$!
if [ -n "$router" ]; then
  ping -i 0.2 "$router" 2>&1 | stamped >ping-router.log &
  pings="$pings $!"
fi
stop_pings() {
  local one
  for one in $pings; do
    # The job is the end of a pipe: its ping ends when nobody reads it.
    kill "$one" 2>/dev/null || true
  done
}

minute=0
while kill -0 $link 2>/dev/null; do
  sleep 1 || true
  minute=$(((minute + 1) % 60))
  if [ $minute = 20 ]; then
    { "$anyway" link status || true; way; uptime; } 2>&1 | stamped >>status.log
    tail -n 1 link.log
  fi
done
wait $link || true
stop_pings
sleep 1

# The slowest pings, and how many took over 50 ms.
slow() {
  [ -s "$1" ] || return 0
  awk -v name="$2" '
    match($0, /time=[0-9.]+/) {
      ms = substr($0, RSTART + 5, RLENGTH - 5) + 0
      count++
      if (ms > 50) { over++; if (over <= 20) list = list "  " $1 " " ms " ms\n" }
      if (ms > most) most = ms
    }
    END {
      printf "pings to %s: %d answered, slowest %.0f ms, %d over 50 ms\n%s", name, count, most, over, list
    }' "$1"
}

{
  echo "ended $(date)"
  way
  echo
  grep -E 'error:|Dropout:|messages version|Stopped\.|Recorded' link.log || true
  echo "delay raised: $(grep -c 'Delay raised' link.log || true) times;" \
    "seconds with nothing heard: $(grep -c 'Nothing heard' link.log || true)"
  slow ping-far.log "the other end"
  slow ping-router.log "this end's router"
  echo
  echo "What was recorded (the silence at the very end is the other end leaving):"
  if [ -s far.wav ]; then "$check" far.wav 997 | tail -n 40; else echo "nothing"; fi
} | tee -a summary.txt

#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Mode (b) of docs/ptp-comparison-protocol.md: PTP followers with a card's
# timestamps, on two machines whose cards have a PTP hardware clock
# (Raspberry Pi 5). Run as root, on a network where nothing else uses the
# two test domains. It refuses domain 0.
#
#   pi.sh leader   --iface eth0 [--domain 110]            on the first Pi, first
#   pi.sh follower --iface eth0 --anyway PATH --tools DIR  on the second Pi
#         [--configs LIST] [--rounds 3] [--seconds 900] [--holdover 300]
#         [--domain 110] [--out DIR]
#   pi.sh stop                                            on the first Pi, after
#
# The leader is ptp4l on the test domain, and a second ptp4l on the next
# domain for the judge, both on the card's own clock, which nothing steers.
# The follower takes each configuration in turn, the order rotated by one
# each round; before each the clocks are put 50 us off with no frequency
# adjustment. Two judges run all the time: ptp4l with free_running on the
# judge's domain (this card's clock less the leader's), and `anyway phc
# offset` (this system clock less this card's). Their sum is the system
# clock's error, whichever program steers whatever. In the last --holdover
# seconds of a run the test domain's messages are dropped (nftables), and
# the judge's are not.
#
# Configurations: hardware stamps: ah (anyway ptp sys), lh (ptp4l and
# phc2sys), sh (statime), fh (sfptpd). Software stamps: as, ls, ss, pd
# (ptpd), pp (PPSi).
set -eu

die() { echo "pi.sh: $*" >&2; exit 1; }
role=${1:-}; [ $# -gt 0 ] && shift
iface=eth0 domain=110 anyway="" tools="" configs=ah,lh,sh,fh,as,ls,ss,pd,pp
rounds=3 seconds=900 holdover=300 out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --iface) iface=$2; shift 2 ;;
    --domain) domain=$2; shift 2 ;;
    --anyway) anyway=$2; shift 2 ;;
    --tools) tools=$2; shift 2 ;;
    --configs) configs=$2; shift 2 ;;
    --rounds) rounds=$2; shift 2 ;;
    --seconds) seconds=$2; shift 2 ;;
    --holdover) holdover=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
[ "$(id -u)" -eq 0 ] || die "needs root"
[ "$domain" -gt 0 ] && [ "$domain" -lt 127 ] || die "domain 1 to 126"
judge=$((domain + 1))
here=$(cd "$(dirname "$0")" && pwd)
run=/run/ptp-compare
mkdir -p "$run"

conf() { # file, domain, priority1, more lines...
  file=$1; shift
  { printf '[global]\ndomainNumber %s\npriority1 %s\n' "$1" "$2"
    shift 2
    printf 'logAnnounceInterval 1\nlogSyncInterval -3\nlogMinDelayReqInterval 0\n'
    printf 'time_stamping hardware\nsummary_interval -3\n'
    printf 'uds_address %s.uds\nuds_ro_address %s.uds-ro\n' "$file" "$file"
    for line in "$@"; do echo "$line"; done
    printf '[%s]\n' "$iface"; } > "$file"
}

case "$role" in
stop)
  for f in "$run"/leader.pid "$run"/judge.pid; do
    [ -f "$f" ] && kill "$(cat "$f")" 2>/dev/null; rm -f "$f"
  done
  exit 0 ;;
leader)
  command -v ptp4l >/dev/null || die "install linuxptp"
  pgrep -x ptp4l >/dev/null && die "a ptp4l runs already: stop it first"
  # The card's clock on the system clock's time, once (TAI - UTC 37 s).
  phc_ctl "$iface" set adj 37 >/dev/null
  conf "$run/leader.conf" "$domain" 10 "free_running 1"
  conf "$run/judge.conf" "$judge" 10 "free_running 1"
  for r in leader judge; do
    nohup ptp4l -f "$run/$r.conf" -m -q > "$run/$r.log" 2>&1 &
    echo $! > "$run/$r.pid"
  done
  sleep 15
  for r in leader judge; do
    grep -q "assuming the grand master role" "$run/$r.log" ||
      die "$r does not lead: see $run/$r.log"
  done
  echo "leading on domains $domain and $judge; end with: sudo sh $0 stop"
  exit 0 ;;
follower) ;;
*) sed -n '10,34p' "$0" >&2; exit 2 ;;
esac

[ -x "$anyway" ] || die "--anyway PATH: the anyway binary"
[ -d "$tools" ] || die "--tools DIR: from prepare.sh, on this machine"
for c in ptp4l phc2sys phc_ctl nft python3; do command -v $c >/dev/null || die "install $c"; done
address=$(ip -4 -o addr show dev "$iface" | awk '{sub("/.*", "", $4); print $4; exit}')
[ -n "$address" ] || die "$iface has no IPv4 address"
for d in chrony chronyd ntp ntpd ntpsec systemd-timesyncd; do
  systemctl is-active --quiet "$d" 2>/dev/null && die "$d steers the system clock: systemctl stop $d"
done
for p in ptp4l phc2sys ts2phc statime sfptpd ptpd ppsi; do
  pgrep -x "$p" >/dev/null && die "$p runs already: stop it first"
done
out=${out:-ptp-pi-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$out"
list=$(echo "$configs" | tr ',' ' ')
for c in $list; do
  case "$c" in
    ah|as|lh|ls) ;;
    sh|ss) [ -x "$tools/statime" ] || die "$c needs $tools/statime" ;;
    fh) [ -x "$tools/sfptpd" ] || die "$c needs $tools/sfptpd" ;;
    pd) [ -x "$tools/ptpd" ] || die "$c needs $tools/ptpd" ;;
    pp) [ -x "$tools/ppsi" ] || die "$c needs $tools/ppsi" ;;
    *) die "unknown configuration $c" ;;
  esac
done

pids=""
end_all() {
  for p in $pids; do kill "$p" 2>/dev/null || true; done
  sleep 2
  for p in $pids; do kill -9 "$p" 2>/dev/null || true; done
  pids=""
  nft delete table ip ptpcompare 2>/dev/null || true
}
trap end_all EXIT
trap 'exit 130' INT TERM HUP

bg() { # log, command...
  log=$1; shift
  "$@" > "$out/$log" 2>&1 &
  pids="$pids $!"
}

{ date -u; uname -r; tr -d '\0' < /proc/device-tree/model 2>/dev/null || true; echo
  "$anyway" --version; ptp4l -v; ethtool -T "$iface"
  echo "configs $configs rounds $rounds seconds $seconds holdover $holdover"
  cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || true
} > "$out/about.txt" 2>&1

start() { # config, directory
  f=$2
  case "$1" in
    ah) bg "$f/self.log" "$anyway" --interface "$address" --domain "$domain" \
          --ptp-hardware-timestamps required ptp sys --untraceable --untraceable-limit-ms 0 \
          --alongside --utc-offset 37 ;;
    as) bg "$f/self.log" "$anyway" --interface "$address" --domain "$domain" \
          --ptp-hardware-timestamps off ptp sys --untraceable --untraceable-limit-ms 0 \
          --alongside --utc-offset 37 ;;
    lh) conf "$out/$f/test.conf" "$domain" 128 "clientOnly 1" "step_threshold 0.128"
        bg "$f/self.log" ptp4l -f "$out/$f/test.conf" -m -q
        bg "$f/phc2sys.log" phc2sys -s "$iface" -c CLOCK_REALTIME -O -37 -R 8 -m -q ;;
    ls) conf "$out/$f/test.conf" "$domain" 128 "clientOnly 1" "step_threshold 0.128"
        sed -i 's/^time_stamping .*/time_stamping software/' "$out/$f/test.conf"
        bg "$f/self.log" ptp4l -f "$out/$f/test.conf" -m -q ;;
    *)  python3 -I "$here/pi-config.py" "$1" "$iface" "$address" "$domain" "$tools" "$out/$f" \
          > "$out/$f/command.txt"
        # One argument a line, made just now by pi-config.py.
        set --
        while IFS= read -r a; do set -- "$@" "$a"; done < "$out/$f/command.txt"
        if [ -d "$tools/ptpd-libs" ]; then
          bg "$f/self.log" env LD_LIBRARY_PATH="$tools/ptpd-libs" "$@"
        else
          bg "$f/self.log" "$@"
        fi ;;
  esac
}

one() { # round, config
  f="r$1-$2"
  mkdir -p "$out/$f"
  echo "$f: $((seconds + holdover)) s ($(date -u +%H:%M:%S))"
  # The card's clock from the system clock, both 50 us off and free.
  phc_ctl "$iface" freq 0 >/dev/null
  python3 -I "$here/pi-config.py" perturb
  phc_ctl "$iface" set adj 37 >/dev/null
  conf "$out/$f/judge.conf" "$judge" 255 "clientOnly 1" "free_running 1" "freq_est_interval -3"
  : > "$out/$f/judge-net.log"
  bg "$f/judge-net.log" python3 -I "$here/pi-config.py" stamp ptp4l -f "$out/$f/judge.conf" -m -q
  bg "$f/judge-sys.log" python3 -I "$here/pi-config.py" stamp "$anyway" phc offset \
    --phc "$iface" --samples 24 --interval 0.125 --utc-offset 37
  sleep 20
  python3 -I "$here/pi-config.py" mark start >> "$out/$f/marks.txt"
  start "$2" "$f"
  test_pid=$!
  sleep "$seconds"
  kill -0 "$test_pid" 2>/dev/null || echo "$f: the program under test ENDED: see self.log" >&2
  if [ "$holdover" -gt 0 ]; then
    # ptp's domainNumber is the fifth octet after the 8 of UDP's header.
    nft -f - <<NFT
table ip ptpcompare {
  chain in { type filter hook input priority 0;
    udp dport { 319, 320 } @th,96,8 $domain drop
  }
}
NFT
    python3 -I "$here/pi-config.py" mark holdover >> "$out/$f/marks.txt"
    sleep "$holdover"
  fi
  python3 -I "$here/pi-config.py" mark end >> "$out/$f/marks.txt"
  end_all
  sleep 3
}

# shellcheck disable=SC2086
set -- $list
n=$#
r=1
while [ "$r" -le "$rounds" ]; do
  i=0
  while [ "$i" -lt "$n" ]; do
    k=$(( (i + r - 1) % n + 1 ))
    eval "c=\${$k}"
    one "$r" "$c"
    i=$((i + 1))
  done
  r=$((r + 1))
done
echo "report: python3 -I $here/pi-report.py $out"
python3 -I "$here/pi-report.py" "$out" --rounds "$rounds" --configs "$configs"

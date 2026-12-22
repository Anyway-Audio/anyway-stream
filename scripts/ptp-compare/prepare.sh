#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Collects the programs run.py compares into DIR, with no root: ptp4l from
# this system, ptpd from Debian's package, statime from its release, PPSi
# and sfptpd built from their sources in a container (nobody reads them),
# tc from this system or Fedora's package, and our own clock library and
# judge compiled here.
#
#   sh scripts/ptp-compare/prepare.sh DIR
set -eu
[ $# -eq 1 ] || { sed -n '5,11p' "$0" >&2; exit 2; }
mkdir -p "$1"
dir=$(cd "$1" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
work=$dir/work
mkdir -p "$work"
debian=docker.io/library/debian:trixie
STATIME=0.5.0
STATIME_SHA=c821404c58b92f4b4bbfa54955b3338f7a311b259c0336420f84024c8b2b8287
PPSI=wrpc-v4.2
SFPTPD=6488fb5ce0d94c77a97b3917db13981433867024

in_container() { # image, script; /o is $work
  podman run --rm --security-opt label=disable -v "$work:/o" "$1" sh -ec "$2"
}

"${CC:-cc}" -O2 -Wall -shared -fPIC -o "$dir/vclock_preload.so" "$here/vclock_preload.c" -ldl -lm
"${CC:-cc}" -O2 -Wall -o "$dir/vclockctl" "$here/vclockctl.c" -lm

command -v ptp4l >/dev/null || { echo "install linuxptp (ptp4l)" >&2; exit 1; }
cp "$(command -v ptp4l)" "$dir/ptp4l"

if tc=$(command -v tc); then
  cp "$tc" "$dir/tc"
  for d in /usr/lib64/tc /usr/lib/tc /usr/lib/x86_64-linux-gnu/tc; do
    [ -f "$d/pareto.dist" ] && rm -rf "$dir/tc-lib" && cp -R "$d" "$dir/tc-lib"
  done
else
  rm -rf "$work/tc" && mkdir "$work/tc"
  (cd "$work/tc" && dnf -y download --repo=fedora --repo=updates iproute-tc && rpm2cpio iproute-tc-*.rpm | cpio -idm)
  cp "$work/tc/usr/bin/tc" "$dir/tc" 2>/dev/null || cp "$work/tc/usr/sbin/tc" "$dir/tc"
  rm -rf "$dir/tc-lib" && cp -R "$work/tc/usr/lib64/tc" "$dir/tc-lib"
fi

rm -rf "$work/ptpd" && mkdir "$work/ptpd"
in_container $debian '
  apt-get update -qq; apt-get install -y -qq --no-install-recommends ptpd >/dev/null
  cp /usr/sbin/ptpd /o/ptpd/; mkdir /o/ptpd/libs
  ldd /usr/sbin/ptpd | awk "/=> \//{print \$3}" | grep -v -E "/lib(c|m)\.so" |
    while read -r l; do cp -L "$l" /o/ptpd/libs/; done'
cp "$work/ptpd/ptpd" "$dir/ptpd"
rm -rf "$dir/ptpd-libs" && cp -R "$work/ptpd/libs" "$dir/ptpd-libs"

rpm=statime-$STATIME-1.$(uname -m).rpm
rm -rf "$work/statime" && mkdir "$work/statime"
curl -fsSL -o "$work/statime/$rpm" \
  "https://github.com/pendulum-project/statime/releases/download/v$STATIME/$rpm"
if [ "$(uname -m)" = x86_64 ]; then
  echo "$STATIME_SHA  $work/statime/$rpm" | sha256sum -c -
fi
(cd "$work/statime" && rpm2cpio "$rpm" | cpio -idm)
cp "$work/statime/usr/bin/statime" "$dir/statime"

rm -rf "$work/src" && mkdir "$work/src"
in_container $debian "
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends git ca-certificates build-essential \
    bison flex python3 libmnl-dev libcap-dev libbsd-dev pkg-config libsystemd-dev >/dev/null
  cd /o/src
  git clone -q -b $PPSI https://gitlab.com/ohwr/project/ppsi.git ppsi
  (cd ppsi && { git submodule update --init -q || true; } && make unix_defconfig && make -j4) \
    >/o/src/ppsi.log 2>&1
  git clone -q https://github.com/Xilinx-CNS/sfptpd sfptpd
  (cd sfptpd && git checkout -q $SFPTPD && make -j4) >/o/src/sfptpd.log 2>&1 ||
    echo 'sfptpd did not build: only mode (b) uses it'"
cp "$work/src/ppsi/ppsi" "$dir/ppsi"
[ -x "$work/src/sfptpd/build/sfptpd" ] && cp "$work/src/sfptpd/build/sfptpd" "$dir/sfptpd"
echo "ready in $dir"

#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Run by cell.py inside a node's namespaces: node.sh NAME COMMAND...
#
# A veth has no device behind it in sysfs, and two programs decline such a
# link: anyway serves only on a link it knows to be wired, and sfptpd runs
# only on a physical interface. Here, in this process's own mount namespace,
# /sys/class/net shows eth0 with a device and a driver under it. Every
# program gets the same view; every other file is the veth's own.
set -eu
name=$1; shift
view=/run/sys-$name
if [ ! -d "$view" ]; then
  mkdir -p "$view/eth0/device/net/eth0"
  ln -s /sys/devices/virtual/net/lo "$view/lo"
  for f in /sys/devices/virtual/net/eth0/*; do
    ln -s "$f" "$view/eth0/${f##*/}" 2>/dev/null || true
  done
  mkdir -p "/run/drivers/pci-veth"
  ln -s /run/drivers/pci-veth "$view/eth0/device/driver"
  echo 0x1234 > "$view/eth0/device/vendor"
  echo 0x5678 > "$view/eth0/device/device"
fi
mount --bind "$view" /sys/class/net
exec "$@"

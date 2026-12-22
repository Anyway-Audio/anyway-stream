#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Checks the SDP of every shape of stream this library sends with AMWA's
# SDPoker (https://github.com/AMWA-TV/sdpoker, Apache-2.0): RFC 4566,
# RFC 4570, ST 2110-10, ST 2110-30 and ST 2110-31 as that tool reads
# them, its "should" checks and line endings included.
#
# The shapes come from crates/anyway-stream/tests/sdp_shapes.rs (opened
# on loopback, written to target/sdp-shapes). SDPoker is fetched at a
# pinned commit into target/sdpoker and run with Node in a container
# (podman, else docker), the image pinned by digest. Nothing of it is
# built into or shipped with this repository.
#
#   scripts/sdpoker.sh
#
# Fails if SDPoker finds anything in any shape, but for the findings
# listed under "Expected" below.
set -eu

SDPOKER_REPO=https://github.com/AMWA-TV/sdpoker.git
SDPOKER_COMMIT=58b68fe5a0aa9872bc8cdeee7f59de3f537320a3
# node:22-alpine.
NODE_IMAGE=docker.io/library/node@sha256:83d923b3c7447fd998cbada9d918d67f64efc7375a104f4ce681f0e8cd496400

cd "$(dirname "$0")/.."
root=$(pwd)
shapes=$root/target/sdp-shapes
tool=$root/target/sdpoker

rm -rf "$shapes"
mkdir -p "$shapes"
ANYWAY_SDP_SHAPES_DIR=$shapes cargo test -p anyway-stream --test sdp_shapes

if [ "$(git -C "$tool" rev-parse HEAD 2>/dev/null || true)" != "$SDPOKER_COMMIT" ]; then
    rm -rf "$tool"
    git init -q "$tool"
    git -C "$tool" fetch -q --depth 1 "$SDPOKER_REPO" "$SDPOKER_COMMIT"
    git -C "$tool" checkout -q FETCH_HEAD
fi

if command -v podman >/dev/null 2>&1; then
    engine=podman
    label=:Z
else
    engine=docker
    label=
fi

# Expected. A stream of 44.1 kHz is AES67's (AES67-2023 7.1), not ST
# 2110-30's, whose rates are 48 and 96 kHz (ST 2110-30 6.2.1): SDPoker
# says so of every 44.1 kHz shape, and it is so.
cat > "$shapes/check.sh" <<'INSIDE'
set -eu
cd /sdpoker
npm ci --omit=dev --ignore-scripts --no-audit --no-fund >/dev/null 2>&1
failed=0
count=0
while read -r file options; do
    count=$((count + 1))
    # shellcheck disable=SC2086
    if out=$(node sdpoker.js --checkEndings --should --useIP4 $options "/shapes/$file" 2>&1); then
        continue
    fi
    case "$file" in
    *-44k1-*)
        rest=$(printf '%s\n' "$out" | grep -v -e 'Found [0-9]* error' -e '^$' |
            grep -v -e '44100' -e 'sampling rate' -e 'Sampling rate' || true)
        if [ -z "$rest" ]; then
            echo "expected (44.1 kHz is outside ST 2110-30): $file"
            continue
        fi
        ;;
    esac
    failed=$((failed + 1))
    echo "FAILED: $file ($options)"
    printf '%s\n' "$out"
done < /shapes/manifest.txt
echo "$count descriptions checked, $failed failed"
[ "$count" -gt 0 ] && [ "$failed" = 0 ]
INSIDE

exec "$engine" run --rm \
    -v "$tool:/sdpoker$label" -v "$shapes:/shapes$label" \
    "$NODE_IMAGE" sh /shapes/check.sh

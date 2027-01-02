<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Installing the `anyway` command

Moved here from the README on 2026-12-19, unchanged but for links. Setting up a fresh Linux machine (`setcap`, the firewall): the README's ["On a fresh Linux machine"](../README.md#on-a-fresh-linux-machine).

Three ways to get the `anyway` command, the first needing no Rust.

**1. A prebuilt binary.** From 0.1.0-beta.4 on, each release's page has the
command for Linux on x86-64 and arm64 (built on Ubuntu 22.04, so for
glibc 2.35 or later: Debian 12 and Raspberry Pi OS 64-bit of the same
date or later, current Fedora; it also needs the ALSA library,
`libasound2` on Debian and Ubuntu, `alsa-lib` on Fedora. 0.1.0-beta.7's
x86-64 one was started in clean Debian 12 and Ubuntu 22.04 containers on
2026-12-22, no more than that; not yet tried on Raspberry
Pi OS; glibc 2.35 stays the floor only as long as GitHub has the 22.04
build machine), macOS on Apple silicon, and Windows on x86-64, with a
`SHA256SUMS` file. On Linux and
macOS, `scripts/install.sh` picks the right archive, checks it against
`SHA256SUMS`, and installs `anyway` into `~/.local/bin`:

    curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh -o install.sh
    less install.sh                   # read it first
    sh install.sh                     # or: sh install.sh --version 0.1.0-beta.19 --prefix ~/apps/anyway

`--version` picks a release (default: the newest that has a binary for
the machine, pre-releases included), `--prefix DIR` installs into
`DIR/bin`. The script never runs `sudo`. On Linux it ends by printing the
one line it leaves to you (see the README's ["On a fresh Linux machine"](../README.md#on-a-fresh-linux-machine) for why):

    sudo setcap cap_net_bind_service,cap_sys_nice+ep ~/.local/bin/anyway

Run it again after each reinstall or update. What the binaries leave out
and how they are labelled:

- They are built without the PipeWire sound card (`send --card`,
  `receive --card`), which needs the build below with `--features pipewire`:
  Ubuntu 22.04, where they are built, has PipeWire 0.3.48, older than the card
  needs. Their `--card` says so and ends. (Anyway Route's Linux packages do
  have a PipeWire card.)
- macOS: signed with a Developer ID and notarized from the first release after
  0.1.0-beta.18; macOS asks Apple for the notarization the first time it runs.
  Up to that one it is not signed: installed by the script it runs as it is
  (curl does not mark it as downloaded), and a copy
  fetched with a browser is stopped by Gatekeeper until
  `xattr -d com.apple.quarantine anyway`. Intel Macs: build from source.
- Windows: a `.zip` on the release page, **not supported yet** (see
  [platforms.md](platforms.md)): it has sent and received on a real network, and receives only with a firewall rule.
- By hand instead of the script: download the archive and `SHA256SUMS`,
  check it with `grep ' anyway-<version>-<target>' SHA256SUMS | sha256sum -c`
  (macOS: `shasum -a 256 -c`), unpack it, and copy `anyway` onto your
  `PATH`. Each archive holds `LICENSE`, `README.md`, `CHANGELOG.md`,
  `COMMERCIAL.md`, `TRADEMARKS.md` and `THIRD-PARTY-NOTICES.txt` (the
  licences of the crates linked in).

**2. From crates.io**, with Rust 1.95 or later and, on Linux, the ALSA
development files (`alsa-lib-devel` on Fedora, `libasound2-dev` on Debian
and Ubuntu). While the project is in pre-release the version must be named:

    cargo install anyway-cli@0.1.0-beta.19

The first `cargo install` takes minutes: it downloads the crates and the
crates.io index. The compile itself takes under a minute on a recent
machine. The program is `~/.cargo/bin/anyway`; on Linux it needs the same
`setcap` line, with that path. The project's own crates are held to exact
versions, so a later library cannot break an earlier command.

**3. From source**, from a clone of this repository:

    git clone https://github.com/Anyway-Audio/anyway-stream && cd anyway-stream
    cargo build --release -p anyway-cli                       # target/release/anyway
    cargo build --release -p anyway-cli --features pipewire   # Linux, with the PipeWire card

`anyway card` on macOS also needs the sound card's plug-in, which neither
the binaries nor `cargo install` provide. It is built and installed from
the clone:

    macos-driver/build.sh
    sudo macos-driver/install.sh      # restarts Core Audio: all sound stops for a moment

then, for example, `anyway card --send "Mac Out@1-2"`. More in
[macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md).

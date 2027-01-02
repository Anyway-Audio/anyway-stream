# Anyway Stream

AES67 audio over IP in Rust: an open, full-stack implementation of the
standard, built to be a library first, with a command (`anyway`) and a
sound card (macOS and Linux) built on it. It is written against the text
of the standards (AES67-2023, SMPTE ST 2110-30, ST 2110-10 and ST 2059-2,
IEEE 1588-2019), tested against real hardware (Dante devices in AES67
mode), and it receives over Wi-Fi: a stream can be played without PTP,
timed from its own packets (`anyway receive "name" --stream-clock`).
Sending, and following PTP, stay on a wired link. Nobody has certified
it and it does not meet every clause yet. Early days.

It is one of three open projects that fit together:

- **Anyway Stream** (this one): AES67, the audio.
- [Anyway Control](https://github.com/Anyway-Audio/anyway-control): AES70 (OCA), the control.
- [Anyway Route](https://github.com/Anyway-Audio/anyway-route): patching, built on both.
  Subscriptions live in the device, come back by themselves after a power
  cut or a pulled cable, and are set over AES70.

The name: Dante wrote the *Inferno* first. This is the other end of the poem.

## Status

On crates.io as a beta while it is tested against hardware: `anyway-stream`
0.1.0-beta.19, with `anyway-stream-audio` 0.1.0-beta.19. `anyway-stream` and
`anyway-stream-audio` may still change before the 1.0 release candidate
([docs/stability.md](docs/stability.md)). The wire formats
(`anyway-stream-proto`), multicast DNS (`anyway-dns`) and the clock servos
(`anyway-ptp-servo`) that they are built on are released from
[Anyway Base](https://github.com/Anyway-Audio/anyway-base), the repository of the crates the Anyway products
share; the first two are frozen.
The sound cards stay alpha. The path is beta, then release candidates, then
1.0, which needs ST 2110-30, ST 2022-7 and Windows support.

**Upgrading to 0.1.0-beta.9 with a grandmaster allow-list:** every
Anyway clock has a new PTP clock identity, so a list made before names
the old ones. Read the first note of 0.1.0-beta.9 in
[CHANGELOG.md](CHANGELOG.md) before you upgrade.

New in 0.1.0-beta.11, and what to change when you move to it:
[CHANGELOG.md](CHANGELOG.md). Before it, 0.1.0-beta.10 has its own notes there.

New in 0.1.0-beta.9 ([CHANGELOG.md](CHANGELOG.md)): `--conformance`,
which turns our departures from the standards off one by one or all at
once (`strict`), and says which it cannot turn off yet; a statement for
AES67-2023, requirement by requirement, which is our own assessment and
no certificate ([docs/conformance/aes67.md](docs/conformance/aes67.md));
`anyway link`, audio between two sites you have joined with a VPN, with
lost packets asked for again and a held delay (it does not encrypt, and
refuses addresses that are not private or a VPN's:
[docs/linking-sites.md](docs/linking-sites.md)); `anyway ptp sys`
sets the system clock from a PTP leader (ptp4l's role), with a step
guard and a grandmaster allow-list; PTP's peer delay mechanism (P2P) and IEEE 1588's default
profiles; `anyway phc --oscillator`; departures stamped by the kernel
where the card does not stamp them; a stream on two legs (ST 2022-7)
merges when its packets are another size than its description says;
every stream shape's description passes AMWA SDPoker in CI; and a
download can be checked against who built it
([docs/verifying-downloads.md](docs/verifying-downloads.md)). The three
shared crates, `anyway-conformance` and `anyway-link-core` are released from Anyway Base and
required by range, no longer with `=`.

## Install

A prebuilt binary, no Rust needed (Linux x86-64 and arm64, macOS on Apple
silicon; Windows is built but not supported yet). The script picks the
archive, checks it against the release's `SHA256SUMS` and, where the GitHub
CLI (`gh`) is installed and signed in, checks its build attestation (that this
repository's release workflow built it; without `gh` that check is not made,
and the script says so:
[what is checked and what is still trusted](docs/verifying-downloads.md)), and
installs `anyway` into `~/.local/bin`, never running `sudo`:

    curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh -o install.sh
    less install.sh                   # read it first
    sh install.sh                     # or: sh install.sh --version 0.1.0-beta.19 --prefix ~/apps/anyway

Or from crates.io, with Rust 1.95 or later and, on Linux, the ALSA
development files (`alsa-lib-devel`, `libasound2-dev`):

    cargo install anyway-cli@0.1.0-beta.19

The binaries leave out the PipeWire sound card, and the Mac card needs its
plug-in built from a clone. Every way to install, and what each leaves out:
[docs/install.md](docs/install.md). New to it?
[docs/first-hour.md](docs/first-hour.md) goes from a fresh account to
hearing a device and sending it a tone.

## On a fresh Linux machine

- Building needs the ALSA development files (`alsa-lib-devel` on Fedora).
- PTP uses ports 319 and 320, which Linux reserves for root, and
  `send` wants real-time scheduling. Give the binary both:
  `sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway`.
  A rebuild removes it, so run it again after each build.
- The firewall must allow UDP 319-320 and IGMP
  (`sudo firewall-cmd --add-protocol=igmp`). Without IGMP the network's
  question about who still wants a multicast stream goes unanswered and the
  stream stops after about a minute.
- The PipeWire sound card needs `--features pipewire` at build time, with
  `pipewire-devel` and `clang-devel` installed: PipeWire 0.3.50 or later
  (the build stops with a plain message on an older one). Ubuntu 22.04's
  0.3.48 is reported to be below it (not checked here).

The rest (other ports, the checks to run, what to expect) is in
[docs/hardware-testing.md](docs/hardware-testing.md).

## Quick start

Use a wired interface on the same switch as the devices (`anyway interfaces`
lists addresses; pass one with `--interface`). Dante devices need AES67 mode
switched on in Dante Controller.

    anyway discover                       # streams announced over SAP or listed by RAVENNA devices
    anyway receive "name" --play          # play a stream on the default output
    anyway receive "name" --wav out.wav   # record a stream, report its health
    anyway record show --all              # record every stream, each channel a track
    anyway send                           # announce and send a 1 kHz tone
    anyway link call ADDRESS --play       # audio from another site, over a VPN

On a wired link, `ptp`, `receive`, `send` and `card` serve PTP whenever
this machine's clock is the best on the network; `--no-serve` only
follows. Read [docs/COMMAND.md](docs/COMMAND.md), "What goes on the
network", before running them on a network that carries live audio.

## Platforms: what works and what does not yet

- **Linux and macOS (Apple silicon):** the library and the command are in
  beta, run on real hardware on one Linux laptop (Fedora) and one Mac; a
  Raspberry Pi 5 (Debian 13) has received streams, nothing more. Other
  Linux distributions and Intel Macs have not been tried.
- **Windows:** planned, not yet supported (#25): it has sent, received
  and followed PTP on a real network, 10 minutes at a time; no sound device was
  tried there ([docs/platforms.md](docs/platforms.md)).
- **Dante in AES67 mode:** every hardware check so far is against one Dante
  device in AES67 mode. No RAVENNA device and no other maker's gear has
  been tried.
- **SMPTE ST 2110-30:** levels A to CX for sending and receiving, against
  hardware at Level A only (48 kHz, 1 ms, 2 channels), on loopback for the
  rest.
- **SMPTE ST 2022-7:** sending and receiving both legs (`anyway send
  --secondary-interface`, `anyway receive` of a duplicated stream), Class A
  or B; tested on loopback only, Anyway Stream to Anyway Stream.
- **The sound cards:** the Core Audio card on macOS (its audio goes to the
  engine of the user at the Mac's screen only; the card itself is an ordinary Core Audio device for every user's programs) and the PipeWire card on Linux, alpha, on their own track; the
  Windows kernel driver is at stage 1, not linked to the engine.
- **Not built:** encrypted (SRTP) streams (marked `!` in `discover`, refused
  by `receive`), unicast stream setup, following PTP over
  Wi-Fi, AES70 and NMOS control. The full list:
  [docs/how-it-works.md](docs/how-it-works.md#not-built-yet).

## Documentation

The reference lives in [docs/](docs/README.md), versioned with the code:
[every command and flag](docs/COMMAND.md), [platforms](docs/platforms.md),
[formats and rates](docs/formats.md), [ST 2110-30](docs/st2110-30.md),
[ST 2022-7](docs/st2022-7.md), [the sound cards](docs/sound-cards.md),
[how it works](docs/how-it-works.md), [hardware results](docs/hardware-results.md),
[troubleshooting](docs/TROUBLESHOOTING.md) and [the crates](docs/crates.md).
What changed, crate by crate: [CHANGELOG.md](CHANGELOG.md). Guides and
how-tos are in the [wiki](https://github.com/Anyway-Audio/anyway-stream/wiki).

If you have gear or a setup we could not test, a report helps more than
anything: [docs/HELP-WANTED.md](docs/HELP-WANTED.md).

## Trust and the network

Anyway Stream is for a trusted LAN only, as AES67 is: none of its protocols
says who sent a packet. Do not run it on an untrusted or public network.
What it bounds and what it does not stop:
[docs/trust-and-the-network.md](docs/trust-and-the-network.md). Security
reports privately: [SECURITY.md](SECURITY.md).

## Contributing and sponsoring

Contributions are accepted under the [Contributor Licence Agreement](CLA.md)
and the Developer Certificate of Origin; see
[CONTRIBUTING.md](CONTRIBUTING.md). Bugs and hardware reports go through
the issue forms.

The Sponsor button at the top of this page supports the maintainer. The
money goes to three things: hardware to test against (AES67 and AES70
devices from more makers than the few on the bench today), the
certificate and accounts needed to sign a Windows driver, and the
development tools the project is built with.

## Licence

Copyright (C) 2026 Chase Fiore. Licensed under the [GNU Affero General
Public License, version 3 or later](LICENSE) (AGPL-3.0-or-later).
Commercial licences are offered too ([COMMERCIAL.md](COMMERCIAL.md)); the
project's names are covered by [TRADEMARKS.md](TRADEMARKS.md). What the
AGPL asks of you, in short: [docs/licensing.md](docs/licensing.md).

<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Anyway Stream documentation

The reference, versioned with the code and reviewed in pull requests. The
project's [README](../README.md) is the short introduction; guides and
how-tos (getting started, receiving, sending, the sound card, PTP basics)
are in the [wiki](https://github.com/Anyway-Audio/anyway-stream/wiki).

## Start here

- [first-hour.md](first-hour.md): from a fresh account to hearing a device and sending it a tone.
- [install.md](install.md): every way to install the `anyway` command, and what each leaves out.
- [COMMAND.md](COMMAND.md): every subcommand, flag, default and exit code, what goes on the network, and trying it against hardware.
- [TROUBLESHOOTING.md](TROUBLESHOOTING.md): when something does not work.
- [recording.md](recording.md): recording many channels of several streams to disk, as tracks that line up (`anyway record`).
- [linking-sites.md](linking-sites.md): audio between two sites: `anyway link` over a VPN, and SRT or RIST gateways.

- [ptp-audio.md](ptp-audio.md): the network card's clock on the audio leader, for PipeWire's AES67 and Inferno (`anyway ptp audio`).

## What it supports

- [platforms.md](platforms.md): Linux, macOS and Windows, what has run where, and Windows' state.
- [formats.md](formats.md): sample rates, encodings (L16, L24, L20, F32, AM824) and packet times.
- [conformance/](conformance/README.md): what is claimed for each standard, with every departure. Statements: [AES67-2023](conformance/aes67.md), [ST 2110-10](conformance/st2110-10.md), [ST 2110-30](conformance/st2110-30.md), [ST 2110-31](conformance/st2110-31.md), [ST 2022-7](conformance/st2022-7.md), [IEEE 1588-2019](conformance/ptp.md) and [ST 2059-2](conformance/st2059-2.md).
- [st2110-30.md](st2110-30.md): SMPTE ST 2110-30: the levels, and how each was measured.
- [st2022-7.md](st2022-7.md): sending and receiving on two networks (SMPTE ST 2022-7).
- [sound-cards.md](sound-cards.md): the macOS Core Audio card, the Linux PipeWire card, and running at the stream's rate.
- [linux-sound-card.md](linux-sound-card.md): the Linux sound card's findings in full.

## How it works

- [how-it-works.md](how-it-works.md): design notes and limits: playout, receiving without PTP, synchronisation failure, discovery, sleep and a lost interface, source filters, and what is not built yet.
- [trust-and-the-network.md](trust-and-the-network.md): the trust model: what a host on the network can do and what is bounded.
- [network-guide.md](network-guide.md): for operators: PTP-aware switches, leader-only ports, IGMP, QoS, spare ports, Wi-Fi, control network, site edges, GNSS antennas, 802.1X.
- [robustness.md](robustness.md): the readers of network input, their limits, and what a hostile host can still do.
- [crates.md](crates.md): the crates and tools in this repository.
- [design/wan-links.md](design/wan-links.md): audio links between sites: what is built, what is planned, and what was tested.
- [design/](design/mac-endpoint-service-design.md): design documents for work in progress.

## Tested on hardware

- [hardware-results.md](hardware-results.md): what has been tried against real devices, and the measured figures.
- [hardware-testing.md](hardware-testing.md): the bench, setting up a machine, and the checks in order.
- [HELP-WANTED.md](HELP-WANTED.md): hardware and setups we could not test, and how to report on them.

## Policies and the project

- [stability.md](stability.md): what is frozen, and when.
- [migrating-to-1.0.md](migrating-to-1.0.md): the API breaks from 0.1.0-beta.1 on, with code before and after.
- [SEVERITY.md](SEVERITY.md): how defects are ranked.
- [RELEASING.md](RELEASING.md): how a release is made.
- [packaging/macos-signing.md](packaging/macos-signing.md): the secrets that sign the Mac programs, and how to try them.
- [verifying-downloads.md](verifying-downloads.md): checking a download against the release's build attestation, what the install script checks, and what is still trusted.
- [licensing.md](licensing.md): the licence, in short, and the earlier releases' licences.
- [STATUS.md](STATUS.md): work in flight across the sessions.
- [../CHANGELOG.md](../CHANGELOG.md): what changed, release by release, with the long form at the end.

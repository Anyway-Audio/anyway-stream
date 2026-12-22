<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The crates and tools in this repository

Moved here from the README on 2026-12-19, unchanged but for links.

| Crate | What it is |
|---|---|
| `crates/anyway-stream-proto` | Wire formats with no I/O: RTP, L16/L24/L20 and Anyway Stream's F32 PCM, the ST 2110-31 AM824 subframe layout, SDP (with the RFC 7273 clock attributes), SAP, PTPv2 messages, RTSP DESCRIBE, and multicast DNS (`dns`, re-exported from `anyway-dns`) |
| `crates/anyway-analyzer` | The stream analyzer, with no I/O: from packets (a pcap or pcapng capture's, or ones a program hands over) it measures AES67 / ST 2110-30 audio streams (packet time, intervals, loss, TS-DF and the AES67 sender timing class, RTP timestamps against PTP, the description against the wire, ST 2022-7 skew) and PTP (leader, quality, intervals, changes, steps), each check with its clause; its report is plain serde types and prints as text. Its own version line, 0.1.0-alpha.1 (see [analyzer.md](analyzer.md) and [design/analyzer.md](design/analyzer.md)) |
| `crates/anyway-dns` | DNS and multicast DNS messages for DNS-SD discovery (sections apart; A, AAAA, PTR, SRV, binary TXT, NSEC, other types kept as bytes; compression; the probe tiebreak), with no I/O, no dependencies, `no_std` with `alloc`; a DNS-SD browser and a multicast DNS responder as state machines; and, with the `std` feature, a thread that drives them on sockets; its own version line, 0.1.0-alpha.2. Shared by RAVENNA discovery here and AES70 discovery in Primo Mobile |
| `crates/anyway-stream` | The engine: PTP ordinary clock (follower and grandmaster), clock model, receiver, packetizer, SAP directory, RAVENNA session browser, discovery of both as one library type (`browse`), clock-locked sound card playout and capture, plus sockets and real-time threads, and a session each for receiving and for sending a whole stream whose health can be read (`receive_session`, `send_session`) |
| `crates/anyway-stream-audio` | Sound devices through the system's audio API (cpal): lists them, plays a received stream on one, captures one for sending. `Output` runs a `Mixer` on a device (several feeds, each on chosen channels; `start_playback` is one feed on one). What it plays is guarded on the way to the card (`anyway_stream::output_guard`): clamped to the card's full scale, samples that are not numbers silenced, both counted (`Output::guarded`) |
| `macos-driver/layout` (`anyway-card-layout`) | The layout of the Mac sound card's shared memory, shared by the plug-in and the program that owns it |
| `macos-driver/card` (`anyway-card`) | The library of the program that owns the Mac sound card: puts streams on the card's inputs and outputs and follows the network's clock (see [macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md)) |
| `windows-driver` | The Windows sound card's kernel driver (C, ACX/KMDF; not a crate). Stage 1, builds with the EWDK, gate-tested in a test-signed virtual machine: one render and one capture endpoint, a test tone, no link to the engine yet (see [windows-driver/README.md](../windows-driver/README.md)) |
| `tools/anyway-cli` | The `anyway` command: `interfaces`, `devices`, `discover`, `ptp`, `receive`, `send`, `card`, `analyze` |
| `tools/anyway-bench` | `anyway-bench` (not published): two machines on one network test each other's PTP, sending and receiving, and print one report (see [its README](../tools/anyway-bench/README.md)) |
| `tools/anyway-wincapture` | `anyway-wincapture` (not published, Windows): captures from the Anyway Card through WASAPI and measures the stage 1 test tone and every discontinuity against QPC (see [windows-driver/README.md](../windows-driver/README.md), "Stage 1 gate checklist") |

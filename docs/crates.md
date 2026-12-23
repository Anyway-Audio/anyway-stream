<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The crates and tools in this repository

Moved here from the README on 2026-12-19, unchanged but for links.

| Crate | What it is |
|---|---|
| `anyway-stream-proto` (in [Anyway Base](https://github.com/Anyway-Audio/anyway-base)) | Wire formats with no I/O: RTP, PCM, the AM824 subframe layout, SDP, SAP, PTPv2 messages with clock quality and management, RTSP. Released from Anyway Base since 0.1.0-beta.8; see its README. |
| `anyway-dns` (in [Anyway Base](https://github.com/Anyway-Audio/anyway-base)) | DNS and multicast DNS messages, a DNS-SD browser and responder, and with `std` a socket driver. Released from Anyway Base since 0.1.0-beta.8; see its README. |
| `anyway-link-core` (in [Anyway Base](https://github.com/Anyway-Audio/anyway-base)) | The logic of audio links between sites: the address rule, the handshake and its messages, repair, the held delay, and stopping a stream the line cannot carry ([design/wan-links.md](design/wan-links.md)). New in Anyway Base 0.1.0-beta.9. |
| `crates/anyway-stream` | The engine: PTP ordinary clock (follower and grandmaster), clock model, receiver, packetizer, SAP directory, RAVENNA session browser, discovery of both as one library type (`browse`), clock-locked sound card playout and capture, plus sockets and real-time threads, and a session each for receiving and for sending a whole stream whose health can be read (`receive_session`, `send_session`) |
| `crates/anyway-stream-audio` | Sound devices through the system's audio API (cpal): lists them, plays a received stream on one, captures one for sending. `Output` runs a `Mixer` on a device (several feeds, each on chosen channels; `start_playback` is one feed on one). What it plays is guarded on the way to the card (`anyway_stream::output_guard`): clamped to the card's full scale, samples that are not numbers silenced, both counted (`Output::guarded`); and its levels are measured, by channel, while somebody watches them (`Output::levels`, `anyway_stream::levels`) |
| `macos-driver/layout` (`anyway-card-layout`) | The layout of the Mac sound card's shared memory, shared by the plug-in and the program that owns it |
| `macos-driver/card` (`anyway-card`) | The library of the program that owns the Mac sound card: puts streams on the card's inputs and outputs and follows the network's clock (see [macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md)) |
| `windows-driver` | The Windows sound card's kernel driver (C, ACX/KMDF; not a crate). Stage 1, builds with the EWDK, gate-tested in a test-signed virtual machine: one render and one capture endpoint, a test tone, no link to the engine yet (see [windows-driver/README.md](../windows-driver/README.md)) |
| `tools/anyway-cli` | The `anyway` command: `interfaces`, `devices`, `discover`, `ptp`, `receive`, `send`, `link`, `card` |
| `tools/anyway-bench` | `anyway-bench` (not published): two machines on one network test each other's PTP, sending and receiving, and print one report (see [its README](../tools/anyway-bench/README.md)) |
| `tools/anyway-wincapture` | `anyway-wincapture` (not published, Windows): captures from the Anyway Card through WASAPI and measures the stage 1 test tone and every discontinuity against QPC (see [windows-driver/README.md](../windows-driver/README.md), "Stage 1 gate checklist") |

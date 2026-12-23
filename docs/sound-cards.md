<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The sound cards

Moved here from the README on 2026-12-19, unchanged but for links. The cards are on their own track, alpha (see [platforms.md](platforms.md)). How to build and use them: [linux-sound-card.md](linux-sound-card.md) and [the Mac card's guide](../macos-driver/docs/sound-card.md).

## Linux: the PipeWire card

On Linux, `anyway send --card` makes a sound card in PipeWire that
programs can play to and that runs at the network's rate, so nothing is
resampled while PipeWire's graph runs at the stream's rate (see the
formats below for another rate), and `anyway receive --card` makes one that programs can
record a stream from. Both are a first version behind the `pipewire`
build feature, tried on one machine. Capture into a stream
has been measured through the `send --card` card; a hardware input
(`send --input`) is not covered by that record: see
[linux-sound-card.md](linux-sound-card.md).

## macOS: the Core Audio card

On macOS, `anyway card` puts streams on a sound card every program
sees, "Anyway Card" (a Core Audio plug-in in `macos-driver/`, installed
separately): each receive on a range of the card's inputs, each send from
a range of its outputs, named from the command line or a TOML file, with
the card following the network's PTP clock so nothing is resampled. On a
wired network, following the AVIO's clock, a stream sent from the card's
outputs and received back onto its inputs came back bit for bit from the
lock to the end of a ten-minute run, with the AVIO's own stream received
beside it, and again for an hour on battery (no resync, no packet lost or
late), on the plug-in installed on 2026-12-12. Since the 2026-12-13 build the card's clock runs with no program open, so
the command locks a few seconds after it starts (5 s on a private PTP
domain, 12 s on the AVIO's clock). On the Wi-Fi network tried, the PTP lock was
too noisy for the card to follow and sends stayed silent. The card's shared
memory goes only to the engine of the user at the Mac's screen, under a
secret name the plug-in gives that user alone, new each time and each time
another user comes to the screen (`docs/design/card-access.md`). The bridge between the card and the network is a
library, `crates/anyway-card-bridge`, that a host drives to add and remove
streams while audio runs (proved on the card over Wi-Fi on 2026-12-13: a
looped stream stayed bit-exact through every add and remove). Not yet tried with a program other than a test client, or with
the AVIO playing a stream from the card. See
[macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md).

## Sound cards at the stream's own rate

Sound cards run at the stream's own rate where the card and the system
let them; where they do not, the audio is resampled, and the command says
so. Defaults stay 48 kHz and 1 ms. Tested on loopback, and with PipeWire
1.6.12 on one machine (graph allowed 48 and 96 kHz); no hardware card at
another rate has been tried.

- `send --input` takes `--rate` and `--packet-time` as a tone does. The
  input is opened at the stream's rate when it offers it, and the
  stream's packets are read from it as they are; else it is opened at its
  own rate and resampled. Even at the same rate the card's clock is not
  the network's, so its drift is steered out through the same filter: the
  samples sent are not the card's own, bit for bit. On Linux the default
  device is often PipeWire's (or PulseAudio's) ALSA plug-in, which takes
  any rate and may convert from its own: only an ALSA `hw:` device is
  said to convert nothing; for any other the start line says a sound
  server may convert.
- `send --card` (and `receive --card`, at the stream's rate) makes a
  PipeWire card that asks the graph for the stream's rate (`node.rate`,
  not forced). PipeWire moves its graph only to a rate in
  `default.clock.allowed-rates` with nothing else playing; otherwise it
  resamples between the card and the graph. The status line says which
  ("native rate" or "resampled by PipeWire"), and once the reason and
  what would change it. When the graph changes rate while the card runs,
  the card's forced cycle (`node.force-quantum`, in the graph's frames)
  follows it. At 44.1 kHz in a 48 kHz graph the card's cycle is not a
  whole number of graph frames: a 5 ms `send --card` cycle (240 frames)
  is forced to the nearest, 261 graph frames, so a cycle (5 packets) is
  sent silent about every 6.3 s (computed from the plan, and counted on
  the status line; measured with PipeWire 1.6.12: 239.793 frames handed
  over a cycle, which agrees). A `receive
  --card` card hands PipeWire's converter exactly the frames it asks for,
  half a cycle behind the newest: at 44.1 kHz in a 48 kHz graph it drops
  a cycle of the stream about every 6.3 s (measured 720 frames in 20 s,
  759 planned); a 48 kHz card in a 44.1 kHz graph hands on a block of
  silence about every 2.2 s (measured: 4 blocks in 8.6 s, no lone silent
  frame). Both are counted. 0.1.0-beta.2 handed a whole cycle each time,
  and a program recording a 44.1 kHz stream from its card in a 48 kHz
  graph heard 51.5% silence (measured with its own command and PipeWire
  1.6.12); fixed. Details in
  [linux-sound-card.md](linux-sound-card.md).
- The card bridge (`anyway-card-bridge`) runs its card and every stream
  on it at one rate, 44.1 to 192 kHz, in 125, 250, 333 µs or 1 ms packets
  (`BridgeConfig::rate`, `packet_time_us`); it converts no rate: a card
  that will not run at the rate fails the start, and a stream at another
  rate is not heard (`Silence::Rate`, which names both rates). This is
  how 0.1.0-beta.2 already behaved: its bridge ran at 48 kHz and left a
  stream at another rate silent; its README said such a stream was
  resampled, which was wrong. On loopback over the test card,
  sends at 44.1, 96 and 192 kHz carry the card's outputs bit for bit, and
  streams at those rates land on its inputs bit for bit
  (`crates/anyway-card-bridge/tests/native_rates.rs`).
- The Mac card (`anyway card`) stays at 48 kHz and 1 ms, the plug-in's
  only rate.
- `receive --play` is unchanged: a stream at another rate than the
  output's is resampled to it.

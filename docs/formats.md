<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Sample rates, encodings and packet times

Moved here from the README on 2026-12-19, unchanged but for links. The sound cards' rates are in [sound-cards.md](sound-cards.md).

Sample rates, encodings and packet times. Tested on loopback only (one
machine sending to itself, `crates/anyway-stream/tests/rates.rs`); no device at
these rates has been tried: the bench's Dante adapters do 48 kHz AES67
only, so only 48 kHz L24 1 ms has been tried against hardware.

| | Receive | Send (`anyway send --rate --encoding --packet-time`) |
|---|---|---|
| 48 kHz, L24, 1 ms, up to 8 channels | tried against hardware | tried against hardware |
| 44.1, 48, 96 kHz, L16 or L24, 125, 250, 333 µs, 1 ms, 4 ms | loopback, bit for bit | loopback, bit for bit |
| 88.2, 176.4, 192 kHz, the same packet times | loopback, bit for bit | loopback, bit for bit (4 ms only where one channel fits 1,440 bytes) |
| L20 (RFC 3190, not AES67), the same rates and packet times | loopback, bit for bit (20-bit values); a packet whose odd sample count leaves the last byte half used is unit-tested only (Anyway Stream never sends one) | loopback, bit for bit; `--payload-type` 120 by default |
| F32, Anyway Stream's 32-bit float (`x.anyway-F32`): Anyway Stream to Anyway Stream only | loopback, bit for bit at 48, 96 and 192 kHz, 125 µs and 1 ms | loopback, bit for bit; payload type 122 by default |
| AM824 (SMPTE ST 2110-31, AES3), 44.1, 48, 96 kHz, 1 ms or 125 µs, whole AES3 signals | loopback, bit for bit (24-bit values) once each signal plays; muted while its channel status says it is not PCM (see below) | loopback; payload type 121 by default; other rates, packet times and odd channel counts refused |
| 125 µs, more than 8 channels (the formats of ST 2110-30 levels C, CX) | every count from 1 to 64 at 48 kHz and 1 to 32 at 96 kHz received bit for bit (with the 1 ms counts of Table 3: every combination of its rows); datagrams up to 8,952 bytes taken | the same counts, from 1,440 bytes of audio a packet at most; pacing measured by hand (an ignored test): lateness about 39 µs on average, up to 0.2 to 1.8 ms without real-time priority |
| 352.8, 384 kHz | taken, untested | refused |
| more than 1,440 bytes of audio a packet | taken up to 8,952 bytes of UDP payload, untested | refused (AES67 clause 6.3) |

Up to 8 channels at every packet time, and more only in packets shorter
than 1 ms, as far as 1,440 bytes of audio a packet allows (80 channels of
L24, 96 of L20 and 60 of F32 at 48 kHz in 125 µs packets); above 64 at
48 kHz and 32 at 96 kHz is untested. F32 takes 4 bytes a sample, so at
48 kHz in 1 ms packets it fits 7 channels, not 8, and fewer at higher
rates (3 at 96 kHz, 1 at 192 kHz). L20 packs two samples in 5 bytes
(RFC 3190 clause 4).

L20 and F32 are not AES67 encodings. AES67 and ST 2110-30 receivers may
refuse an L20 stream. **F32 is Anyway Stream's own and is not AES67**: its
name, `x.anyway-F32` (`x.paradiso-F32` before the rename, still read), is in the RFC 6838 `x.` tree, whose names cannot
be registered (RFC 6838 section 3.4), so other makers' gear will refuse it; send L24 to them.
`anyway send` and `receive` say so when used with either, and
`discover` labels them `[F32 (Anyway Stream only)]` and `[L20 (not AES67)]`.
A description of an encoding this build does not read is left out with
its name ("encoding \"L32\" is one this build cannot read").

**AM824** (SMPTE ST 2110-31) carries AES3 signals whole: each subframe
with its validity, user, channel-status and parity bits, two subframes a
signal. It is not AES67, and AES67 and ST 2110-30 receivers may refuse
it; `discover` labels such a stream `[AM824 n×AES3]`. Anyway Stream sends PCM
in it, each signal's channel status saying professional use, linear PCM,
24-bit words and the rate (AES3-2 5.5.0 to 5.5.4, with the CRCC of
5.5.11). A receiver starts each AES3 signal muted, plays it once both its
subframes have delivered a block saying linear PCM (or by the fallback
below), and mutes it, as silence, while anything says it carries data. Not tried against other makers' gear.

What the receiver reads of channel status (AES3-2 5.4 asks for it to be
stated): byte 0 bits 0 and 1 (professional use; linear PCM or not), the
sampling frequency in byte 0 and byte 4, and the byte 23 CRCC. The rest
of each block is kept as received (`anyway_stream::am824::StatusReader`) and
not interpreted; consumer-mode blocks are not interpreted past bit 1.
It also mutes a signal on 192 frames running with the validity bit set,
and on an SMPTE ST 337 data-burst preamble. A preamble of the 16-bit
class mutes only once confirmed (an extended sync, or a second match
within 4096 frames), so 16-bit data in a signal whose status says audio
can be heard for up to 4096 frames. A signal whose channel
status keeps saying non-audio stays muted even when its CRCC fails; one
whose status says audio is never held muted by CRCC errors alone. A
signal that never delivers a usable block plays after 576 frames
(3 blocks), and `receive` warns and names the reason. `receive` shows
each signal's state and channel status as they change, and the counts
on its status line.

Known limitation: muting is per AES3 signal, so when one subframe of a
signal carries data (ST 337 subframe mode) and the other PCM, the PCM is
muted too, for as long as that lasts (`receive` says "data in subframe
n"). A burst is detected on its third word (Pc), so with 125 µs packets
the two words before it may already have been played. The ST 337
preamble check's false-match rate has been measured only
on synthetic signals (none in 600 s of 16-bit and 24-bit material), not
on recordings.

A float stream carries every normal finite sample, and ±0.0, bit for bit
from sender to receiver ring, and into a float WAV recording (`receive
--wav`, which records an F32 stream as 32-bit float unless
`--record-format pcm24` is given). That includes values above full scale
(to about ±3.4 × 10^38). NaN, infinities and subnormals arrive as zero
and are counted: at the sender (`SendCounts`, on `send`'s status line)
and, for a sender that does not flush them, at the receiver
(`ReceiveCounts`, on `receive`'s). Not claimed: more dynamic range at a
converter. A 24-bit recording of a float stream is clipped at full scale
and rounded to 24 bits, as L24 is. `a=ptime` is written in microseconds ("1.088" for 48 frames at
44.1 kHz, where AES67's Table 4 example shows "1.09"; both are within half
a frame, as its clause 8.1 asks, and both are read).

At 44.1 kHz AES67's "1 ms" is 48 frames (about 1.088 ms), and its other
packet times likewise count the frames of the 48 kHz packet.

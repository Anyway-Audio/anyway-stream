# A Linux sound card: findings

Answers to the questions in "The Linux sound card driver" in
[hardware-testing.md](hardware-testing.md), written down as they are found.
Questions 1 to 3 are answered below, with the PipeWire cards built and
measured; no kernel driver has been started.

## 1. What a user-space-only card gives us today

### PipeWire: works with no new code (2026-12-12)

Fedora 44, kernel 7.3.8, PipeWire with pipewire-pulse, a laptop, everything
over loopback (127.0.0.1), sender free-running. The Anyway Stream binary was
main plus the playout and integer-sample changes (#14, #16).

Two PipeWire modules make a card any program can play to:

    pactl load-module module-null-sink sink_name=anyway_card \
        sink_properties=device.description=Anyway Stream rate=48000 channels=2
    pactl load-module module-remap-source master=paradiso_card.monitor \
        source_name=anyway_tap

    PIPEWIRE_NODE=anyway_tap anyway send --input-device pipewire ...

"Anyway Stream" then appears as an output in every program and in the desktop's
sound settings, and what is played to it goes out as an AES67 stream. The
second module is needed because the ALSA route Anyway Stream uses will not
capture from an output directly: pointed at `anyway_card` or
`paradiso_card.monitor` it silently captured the default microphone
instead. `pactl unload-module` with the two numbers printed removes them;
they do not survive a restart of PipeWire.

Measured, with `pw-play` as the program:

| | Result |
|---|---|
| 90 s of a 1 kHz tone at -20 dBFS, received by a second Anyway Stream into a file | 90,008 packets, none lost, late or reordered, no gaps |
| Level | -20.00 dBFS |
| THD+N | -113.2 dB |
| Frequency, each second | 999.997 to 1000.004 Hz |
| Sender | 0 resyncs, rate correction within 5 ppm, capture margin +2.9 to +3.2 ms at the default 25 ms |
| End to end: into the card, across the network, out of a second null sink played by `anyway receive --play` | 58.2 ms median (57.8 to 59.0 over 43 noise bursts), lined up by cross-correlation in one four-channel recording |

Where the 58 ms goes, from the settings in use: 25 ms is the sender's
capture delay (a sample is sent 25 ms after PipeWire says it was
captured), 22 ms is the receiver's link offset when there is no PTP clock
(one 512-frame block, the resampler's reach of 32 frames, and 10 ms for
the network; the reach is 48 frames after 0.1.0-beta.2, 0.33 ms more at
48 kHz),
and the rest, about 11 ms, is PipeWire at the far end. The split of that
last part was not measured separately.

What this does not show:

- **Clocking.** The null sink and the free-running sender both run from
  this machine's clock, so there was nothing to correct. Against a PTP
  grandmaster the card runs at PipeWire's rate, not the network's, and
  Anyway Stream resamples to the network's rate (the same loop that held a
  real card within about 15 ppm of a Dante device in the playback tests).
  Programs therefore do **not** see a card that runs at the network's
  rate, which "What is already settled" asks for. Not yet tried against a
  real grandmaster.
- **Latency.** The sender's 25 ms is set by PipeWire's delay to the
  capture callback (22 to 23 ms was measured on a real input, in blocks of
  512 frames). A smaller PipeWire quantum should lower it; not tried.
- **Recording from the network** (the card's input side): the mirror
  image, a null sink that `anyway receive --play` plays into and
  programs record from. The pieces were used in the latency test but not
  tried as a recording source in a program.
- **More than two channels, and more than one stream.**

### snd-aloop clocked by a timer a program ticks: works (2026-12-12)

The kernel's loopback card can take its clock from an ALSA timer, and
since 6.12 a program can make and tick such a timer (see "What the
kernel already has" below). Tried on Fedora 44's kernel 7.3.8, which has
both, with a trial program of forty lines of C (not in the repository)
standing in for Anyway Stream's clock.

Setup, the only steps that need root:

    sudo modprobe snd-aloop
    echo "-1.4.0" | sudo tee /proc/asound/Loopback/timer_source

`-1.4.0` is "no card, user-space timers, timer 0". The second line can be
given at any time, with no reload; an empty string puts the card back on
the system's clock. The trial then opens `/dev/snd/timer` as an ordinary
user, creates a timer with `SNDRV_TIMER_IOCTL_CREATE` (resolution
1,000,000 ns; it was given id 0) and calls `SNDRV_TIMER_IOCTL_TRIGGER` on
it from a timer set fast or slow against the system clock. `aplay` played
a 1 kHz tone at -20 dBFS into `hw:Loopback,0,0` and `arecord` recorded
`hw:Loopback,1,0`, both with a period of 48 frames.

| Timer ticked at | Frames the recorder took per system second (21 s) | The tone, in the samples recorded |
|---|---|---|
| +1000 ppm | 48,048.0 (+1000 ppm) | -20.00 dBFS, THD+N -129.4 dB |
| -1000 ppm | 47,952.0 (-1001 ppm) | the same |
| 0 | 48,000.0 | the same |

(The tone figures are from runs at +200 and -150 ppm and with a 10 ms
period; the rate figures from the runs in the table.) So programs on the
card run at the timer's rate with their samples untouched: a card at the
network's rate for programs that open ALSA directly, with no kernel code
of ours. The same card on the system's clock, before the timer was set,
gave the same tone figures.

What it costs:

- **One period for everyone.** Each tick is one period, and the driver
  checks that the timer's resolution is exactly the period the program
  asked for. `aplay` asking for 480 frames against a 1 ms timer underran
  without end, and `plughw:` with its defaults chose 6,000. A program
  must be told the period (48 frames for a timer ticked once a packet),
  or the card reached through something that sets it: an ALSA
  configuration entry, or PipeWire's settings for the card.
- **No timer, no card.** With the source set and nothing ticking, opening
  the card fails ("No such device"). The card is only there while
  Anyway Stream runs.
- **Root, twice**, as above, and the module is not loaded by default.
- The timer's number is the kernel's choice (the first free one), and the
  card must be told it, by root.

Not measured: latency through the loopback, the timing of ticks from a
real-time thread, anything with Anyway Stream's own clock or its sender, and
PipeWire using the card.

## What a kernel driver would have to do better

From the above, and to be checked against questions 2 and 3:

1. Be a card whose clock *is* the PTP media clock, so that programs are
   slaved to the network and nothing is resampled. This is the one thing
   the PipeWire route cannot give as it stands. (Whether PipeWire can give
   it without a driver is answered below: on paper, yes.)
2. Lower latency: a few milliseconds each way rather than 25.
3. Exist without a sound server, for programs that open ALSA directly.

If the answer to the question in 1 is yes, a PipeWire node may be the
product for most users, as the brief suggests, and the kernel driver is
for the rest.

## Can PipeWire run a card from the network's clock?

Read, not built (PipeWire 1.6.12: its shipped `pipewire-aes67.conf`, and
`doc/dox/internals/driver.dox` and `scheduling.dox`).

**PipeWire has an AES67 setup of its own.** `pipewire-aes67.conf` runs a
driver node (`support.node.driver`) from a kernel clock, RTP sink and
source modules, and SAP. The driver's clock is, in order of precedence, a
PTP hardware clock device (`clock.device = /dev/ptp0`), a network
interface whose hardware clock it looks up (`clock.interface`), or a
kernel clock id (`clock.id = tai`). It asks `ptp4l` (linuxptp) which
grandmaster it follows. So it needs a network card with a PTP hardware
clock, or the system clock disciplined to PTP, and linuxptp. The laptop
used here has neither a `/dev/ptp*` device nor linuxptp, and the bench's
USB adapter offers software timestamps only (`ethtool -T`), so it cannot
be tried on this bench. This belongs under question 2 (what already
exists) and has not been run or compared.

**It only takes kernel clocks.** Anyway Stream's PTP clock is a model held in
the program (network time as a function of the monotonic clock), so
PipeWire's driver node cannot follow it. Three ways across, none tried:

1. *Anyway Stream as the driver.* Any node with `node.driver = true` is a
   candidate to start the graph's cycles, the highest `priority.driver`
   wins, and a client that is driving "calls trigger_process() to start
   the graph". A driver may follow a clock other than the monotonic one by
   pacing a monotonic timer to it and reporting the rate difference; the
   documents describe exactly this. Anyway Stream's clock model is that
   mapping. Programs playing to such a node would run at the network's
   rate with nothing resampled on their path, and PipeWire's own adaptive
   resampler would match any real sound card in the same graph. It needs
   PipeWire's native interface (not ALSA through cpal), so a Linux-only
   dependency, best kept optional.
2. *Discipline a kernel clock.* Steer the system's TAI clock from
   Anyway Stream's follower and set `clock.id = tai`. Needs the privilege to
   set the clock and fights NTP (chrony runs here by default).
3. *A PTP hardware clock that software steers.* The kernel's mock PTP
   clock module is not built for Fedora's kernel (no `ptp_mock`), so this
   would itself be kernel work.

### Route 1 tried: it works (2026-12-12)

A trial program of about a hundred lines of C (not in the repository): a
PipeWire stream that is an `Audio/Sink` with `PW_STREAM_FLAG_DRIVER`,
`node.driver = true` and `priority.driver = 30000`, whose own thread
calls `pw_stream_trigger_process()` from a timer set deliberately fast or
slow against the system clock, standing in for a network clock. `pw-play`
played a 1 kHz tone at -20 dBFS into it; the program kept the samples it
was handed. PipeWire 1.6.12, pipewire-devel installed, no privileges.

| Pretend clock | Block | Frames taken per system second | The tone, in the samples received |
|---|---|---|---|
| +200 ppm | 512 | 48,009.6 (+200.1 ppm, over 18 s) | 1000.003 Hz, -20.00 dBFS, THD+N -129.4 dB |
| -150 ppm | 128 | 47,990.7 (-194 ppm, over 12.6 s) | 999.966 Hz, -20.00 dBFS, THD+N -126.3 dB |
| -150 ppm | 48 (1 ms) | 47,992.8 (-150.0 ppm, over 12.6 s) | 1000.005 Hz, -20.00 dBFS, THD+N -129.3 dB |

So the player was slaved to the pretend clock and its samples arrived
untouched: no resampling on the program's path, which is what a card at
the network's rate means. Every trigger produced a cycle of exactly the
block asked for, down to 1 ms. (The rate figures are from callback times
that jitter by under a millisecond, so over 12 s they are good to a few
tens of ppm; the -194 is that, not a fault.)

With the laptop's speakers joined to the same graph (a `pw-loopback` from
the trial sink's monitor to the ALSA sink, carrying silence), the trial
node stayed the driver: the ALSA sink, the loopback and the player all
reported it as theirs (`node.driver-id`), and the cycles went on
unchanged. PipeWire's adaptive resampler is then what keeps the real
card in step; how well it did was not measured (nothing audible was
played).

Not good yet, and not yet known:

- The trial's timer thread is an ordinary thread: cycles came 10.67 ms
  apart on average but anywhere from 9.8 to 11.8 ms, and at 1 ms from 0.3
  to 1.7 ms. A real one needs real-time priority, as Anyway Stream's sender
  already has.
- The trial does not tell the graph its rate: `rate_diff` in the graph's
  clock stayed 0. A stream driver may not be able to fill in the clock the
  way a native (SPA) driver node does; followers that match rates from
  that field, real cards among them, may need it. To be read up.
- Latency from a program to the wire, and the recording direction.
- Whether the speakers' audio is clean while following such a driver.
- What the desktop does when two drivers compete (the trial's priority
  was picked to win).

### Route 1 in Anyway Stream: `anyway send --card` (2026-12-12)

A first version, behind a build feature so that the default build gains
no dependency:

    sudo dnf install -y pipewire-devel clang-devel   # PipeWire 0.3.50 or later
    cargo build --release -p anyway-cli --features pipewire
    anyway send --card            # the card is named "Anyway Stream"
    anyway send --card "Studio"   # or as you like

(`clang-devel` is for the PipeWire binding, which reads PipeWire's C
headers when it is built. The builds measured here used a libclang from
elsewhere; the package itself was not installed or tried.)

"Anyway Stream" then appears as an output in every program. It is a PipeWire
stream that drives its graph (`PW_STREAM_FLAG_DRIVER`, `node.driver`,
`priority.driver = 30000`, a forced quantum). The sender's loop, which
already wakes when each packet is due by the network's clock, starts a
cycle every few packets; the cycle hands back that many packets' worth
of audio, which goes out a packet at a time, one cycle later, with
nothing resampled. If a cycle is later than that its packets are silence
and the late audio is passed over, so the audio never falls behind; both
are counted in the status line.

The cycle is 5 ms unless `--card-cycle-ms` says otherwise (1 to 20). The
first version ran a cycle for every packet, 1 ms, and the measurements
below were made that way. That leaves a program playing to the card
under a millisecond to produce its audio, and one late wake-up is a
millisecond of silence: with the laptop doing other things (a browser
playing audio, another stream being received), `pw-play` missed a cycle
once or twice a minute, shown by PipeWire's own error count for it and
by the recording. Two minutes at a time, a free-running sender (one
1 ms run followed PTP), the tone received into a file:

| Cycle | Silences in the recording | Errors PipeWire counted for the player | THD+N |
|---|---|---|---|
| 1 ms (five runs, one of them 1 minute) | 1 to 3 in each | 4 in each of the three runs where it was logged | -41 and -55 dB over the whole file, in the two runs where it was measured |
| 5 ms (two runs) | none | none | -129.4 dB |

The card's own count of packets without audio does not see these: the
cycle ran, and the player's part of it was silence. A longer cycle adds
its length, less a millisecond, to the delay.

Measured over loopback with a free-running sender, `pw-play` as the
program, the same laptop as above:

| | The card | The null sink and `--input-device` (above) |
|---|---|---|
| 1 kHz at -20 dBFS, 28 s received into a file | 1000.0000 Hz, -20.00 dBFS, THD+N -129.4 dB | -20.00 dBFS, THD+N -113.2 dB |
| Packets without audio in time, in 50 s | 0 | does not apply |
| Into the card, across the network, out of a second null sink | **34.4 ms** median (34.3 to 34.6, 43 bursts) | 58.2 ms (57.8 to 59.0) |
| Send lateness with the card running | 0.052 ms typical, 0.11 ms worst | not compared |

Of the 34 ms, 22 is the receiver's link offset and about 11 PipeWire at
the far end, as before; the card and the network between them come to
about 1 ms.

Found on the way: starting a cycle before PipeWire has finished setting
the stream up crashed inside PipeWire's converter (a null call in
`libspa-audioconvert`, 1.6.12; one start in about six). The card now
waits for the stream to report that it is running; 30 starts in a row
were then clean. Not reported to PipeWire yet, and a change of format
while running has not been tried.

**Timed by a real PTP grandmaster (2026-12-12).** The sender followed a
Dante AVIO adapter as grandmaster over wired Ethernet (software
timestamps; this network card has no hardware clock), and so the card
ran at the AVIO's rate, not the laptop's. `pw-play` played a 1 kHz tone
at -20 dBFS into the card, and `anyway receive` on the same machine
wrote the stream to a file. Two runs:

| | 90 s | 60 s |
|---|---|---|
| Packets received | 90,003, none lost, late or reordered | 60,007, none lost, late or reordered |
| Packets the card had no audio for in time | 0 | 0 |
| Blocks passed over | 0 | 0 |
| Clock offset from the laptop, once settled | -13.3 to -1.4 ppm | about -7 to -13 ppm |
| Tone received | -20.00 dBFS, THD+N -129.4 dB | 1000.00000 Hz, -20.00 dBFS, THD+N -129.5 dB |
| Send lateness once settled | 0.002 to 0.03 ms typical, 0.18 ms worst | 0.002 to 0.03 ms typical, 0.45 ms worst |

So a program's audio reaches the wire sample for sample while the card
is paced by a clock that is not the computer's: the tone's frequency,
counted in the stream's own samples, is unchanged, and nothing was
dropped or repeated to make up the rate difference. The 90 s run's
frequency reading was limited by the measurement to within 0.006 Hz;
the 60 s run used a finer one.

What this does not show:

- The rate difference here was small, about 10 ppm. The larger offsets
  (150 to 200 ppm) were only tried in the trial above.
- The receiver was Anyway Stream on the same machine. (A Dante device
  playing the card's stream: see below.)
- In these runs, for stretches of some seconds, packets left up to
  0.7 ms late (up to about 200 of each second's 1000 over 0.25 ms). The
  sender does the same with its test tone and no card, so it is not the
  card: a processor core asleep between packets is slow to wake. Fixed
  in #24; with that fix a third run of 60 s had no late packets
  (worst 0.22 ms) and the same tone figures. Nothing was lost by the
  receiver in any run.

**Played by a Dante device (2026-12-12).** The same arrangement, with
the stream sent to the address the AVIO was subscribed to and the AVIO's
USB side recorded, so the path is program, card, wire, Dante device.
The sender had real-time permission and followed the AVIO's clock
(jitter 5 to 11 µs). The laptop was on battery, booted with the
display's power saving off (`amdgpu.dcdebugmask=0xc10`; see "Known
problems" in hardware-testing.md).

| Program | Time | What the AVIO played | Sender |
|---|---|---|---|
| `pw-play`, a file | 118 s | 1000.0000 Hz, -20.00 dBFS, THD+N -129.4 dB on both channels; no silences or steps | worst packet 0.20 ms late; 0 packets without audio in time, 0 blocks passed over |
| `pw-cat` reading a pipe | 300 s, checked second by second | the same in 299 of the seconds; one silence of 5 ms, on both channels | worst packet 0.38 ms late; 0 and 0 as above |

The one silence is the length of one cycle, and neither the sender nor
the card counted anything: a cycle ran and the program's part of it was
empty, as in the 1 ms runs above. Whether the program feeding the pipe
was late or something in PipeWire was, is not known; PipeWire's error
count for the player was not logged. The same night, free-running and
received on the same machine, `pw-play` ran 10 minutes into the card
with nothing lost and no silence (600,009 packets; THD+N -129.4 dB).

No packet left more than 0.6 ms late in about 18 minutes of sending
that night, where the 2 ms hold-ups had come about twice a second in
bad stretches. That is encouraging for the display option, not proof:
one earlier 7-minute stretch without it had a single late second. An
hour has still not been run.

Not done or not known:

- More than one card at once.
- Real sound cards in the same graph: whether their audio is clean while
  following the card, and the graph's `rate_diff`, which is still not
  filled in.
- The 5 ms cycle was tried for four minutes with one player. Heavier
  programs, a loaded machine and other cycle lengths are untried, and
  the delay it adds was not measured again.
- More than two channels are placed as AUX0 upward; untried.
- macOS has its own card, a Core Audio plug-in; see
  [../macos-driver/docs/sound-card.md](../macos-driver/docs/sound-card.md).

### The recording direction: `anyway receive --card` (2026-12-12)

`anyway receive <stream> --card` makes a second kind of card, one
programs record from. It appears in PipeWire as an input called
"Anyway Stream in" (or the name given), and a program recording from it gets
the samples that were sent, at the network's rate, with nothing
resampled.

How it works: the receive loop reads one cycle of the stream (5 ms by
default, `--card-cycle-ms`) each time that much is due by the stream's
clock, hands it to the card, and starts the card's cycle. Each cycle
the card gives programs the newest block it was handed. The clock is
PTP, or with `--stream-clock` the stream's own packets, which is the
one for Wi-Fi.

The card reads a fixed time behind the stream: 10 ms on PTP, 60 ms
with `--stream-clock`, or what `--link-offset-ms` says. With
`--stream-clock` and no figure given, the delay grows when packets run
later than it allows, to how late they ran plus 5 ms, up to half a
second. It never shrinks, since a change of delay is a break in the
sound.

What programs record is guarded on the way: samples are clamped to
-1.0..=1.0 and samples that are not numbers made silence, both counted
on the status line (`N samples clamped, M non-finite`) when they happen.
`--card-headroom` lets samples beyond full scale through (the card is
float).

Tried on one machine. The first two rows ran without real-time
permission, the last two on the wire, the last of them with it:

| Stream | Clock | Time | Result |
|---|---|---|---|
| Anyway Stream's 1 kHz tone, same machine | stream's packets | 34 s recorded from the card with `pw-record` | 1000.0000 Hz, -20.00 dBFS, THD+N -129.5 dB on both channels; no silences or steps; 0 cycles with nothing new |
| A Dante device's stream, received over Wi-Fi | stream's packets | 66 s | 0 lost, no gaps, 0 cycles with nothing new; the delay was raised once, from 60 to 65 ms |
| A Dante device's stream on the wire, a 1 kHz tone played into the device | stream's packets | 45 s recorded from the card | 1000.0000 Hz, -30.19 dBFS, THD+N -108.7 dB; no silences or steps; 0 lost; 0 cycles with nothing new |
| The same | PTP (jitter 3 to 4 µs), 10 ms behind | 62 s recorded from the card | 1000.0000 Hz, -30.19 dBFS, THD+N -108.7 dB; no silences or steps; 0 lost; packets 1.04 to 1.23 ms in transit; 0 cycles with nothing new |

Before the delay could grow, the same Wi-Fi run had 1.7 s of gaps in
48 s: packets arrived up to 100 ms late in the first seconds and the
fixed 60 ms did not cover them.

What this does not show:

- Over Wi-Fi the Dante device's stream was silence at the time, so
  that run measured arrival and gaps, not sound.
- The tone in the device's stream went through PipeWire and the
  device's USB side on its way in. Its lower level and higher noise
  floor are taken to come from there, not from the card, which adds
  nothing to Anyway Stream's own tone (first row); that was not checked
  separately.
- The longest run is three and a half minutes: the Dante device's
  stream on PTP, 214,971 packets with none lost or late and no cycle
  with nothing new, 181 s of it recorded from the card with
  `pw-record` as an unbroken 1000.0000 Hz tone.
- How long the whole path takes, from the stream's timestamp to the
  recording program, was not measured. It is the delay above plus at
  least one cycle.
- A raise of the delay repeats a few milliseconds of sound.
- `--card` cannot be used with `--play` or `--device`.

### Rates other than 48 kHz (2026-12-17)

Both cards run at the stream's rate (`send --card --rate`, and the
received stream's rate for `receive --card`) and ask PipeWire's graph for
it (`node.rate`, not forced). PipeWire moves its graph only to a rate in
`default.clock.allowed-rates`, with nothing else playing; otherwise its
converter resamples between the card and the graph. The card reads the
graph's rate in its callback and forces its cycle (`node.force-quantum`)
in the graph's frames, the nearest to its own cycle, again whenever the
graph's rate changes. The status line ends "native rate" or "resampled by
PipeWire", and says once why and what would change it.

Measured with PipeWire 1.6.12 on one machine (allowed rates 48 and
96 kHz; the ignored tests in `tools/anyway-cli/src/card.rs`):

| Card | Graph | Forced cycle | What was measured |
|---|---|---|---|
| 48 kHz, 5 ms | 48 kHz | 240 | recording: no gap |
| 96 kHz, 5 ms | 96 kHz (moved) | 480 | playing: 480.000 frames a cycle; recording: no gap |
| 44.1 kHz, 240 frames | 48 kHz | 261 (`pw-top`: QUANT 261) | playing: 239.793 frames a cycle, so a cycle (5 packets) sent silent about every 6.3 s (computed from that); recording: no gap, a cycle dropped about every 6.3 s (720 frames in 20 s, 759 planned) |
| 192 kHz, 5 ms | 96 kHz | 480 | recording: no gap |
| 48 kHz, 5 ms | 44.1 kHz (allowed rates set to `[ 44100 ]` for the run) | 221 | recording: a block of silence (247 frames recorded) about every 2.2 s, 4 in 8.6 s, as planned; no lone silent frame |

"No gap" and "no lone silent frame" are judged on a steady 0.5 written to
the card and recorded by `pw-record`: no run of frames off it by more
than 0.02, runs a few frames apart taken as one.

A recording card must hand PipeWire's converter exactly what it asks
for (`pw_buffer.requested`), not a whole cycle. Handing it a cycle left a
few frames in PipeWire's buffer; PipeWire then skipped the card's next
callback and played that cycle from the few frames left, so a program
recording a card whose rate the graph did not run at heard about half of
the time as silence. Measured with PipeWire 1.6.12:

- 0.1.0-beta.2's own command (built from the tag), `receive --card` of a
  44.1 kHz stream sent on loopback, the graph at 48 kHz, recorded 8 to
  14 s in: 51.5% silent, in 526 runs of 217 to 231 frames in about 5.1 s.
  The same with this branch's command: 0.2%, 2 blocks of 195 frames and
  nothing else. Its cycle of 221 frames (48-frame packets) is forced to
  241 graph frames, so the converter takes 83.4 frames a second more than
  is written: a block of silence about every 2.6 s, as its start line
  said; its status line counted 1,332 frames (about 6 blocks of 221) in 16 s.
- The development code before the fix, on the test card: 54% at 44.1 kHz
  in a 48 kHz graph, 53% at 192 kHz in a 96 kHz graph; none at 48 or
  96 kHz, where the graph ran at the card's rate.

0.1.0-beta.2 also forced the card's cycle in the graph's frames and asked
the graph for no rate, so a 96 kHz stream in a 48 kHz graph ran 10 ms
graph cycles for each 5 ms of stream (inferred from the code, not
measured).

The card now hands on what is asked, from where the last cycle ended,
half a cycle behind the newest frame. When the stream gives more than
is taken, a cycle is dropped now and then; when it gives less, the
half-cycle cushion runs out now and then and one whole block of silence
builds it again. Never a lone silent frame. The status line counts frames
dropped and handed on as silence (late cycles or rate conversion), and
frames asked for beyond the card's buffer.

### `--rate-mismatch match`: moving PipeWire's graph (bench in part, 2026-12-17)

`receive --card` and `send --card` take `--rate-mismatch <keep|match>`
(default `keep`, all of the above) and `--force-shared-rate`
(resampler-design rev 4, §5). `receive --play` and `send --input` take
neither: `this command resamples (its card runs on its own clock);
--rate-mismatch is for the card commands.`

Under `match`, before the card is made, Anyway Stream surveys the whole
PipeWire server: it binds every node and the `settings` metadata, and
judges after a second round trip. It writes nothing to the server. It
leaves the graph alone, PipeWire converting as under `keep`, with the
reason said once, when:

- a stream (`Stream/*`), a node of no or unknown class, or a node whose
  state never came is running (devices, `Audio/Sink`, `Audio/Source` and
  `Audio/Duplex`, run because a stream does, and are not counted alone);
  `--force-shared-rate` overrides this, naming them at start;
- any other node carries `node.force-rate` (another Anyway Card, say),
  in any state, with any value, 0 included; `--force-shared-rate`
  overrides this too;
- the `settings` metadata's `clock.force-rate` is not 0: the user's own
  setting wins over `--force-shared-rate`;
- the `settings` metadata could not be read, or its `clock.force-rate`
  is not a number;
- PipeWire could not be surveyed within 2 s.

This process's own nodes (by `application.process.id`), and driver-only
nodes (`support.node.driver`, `Dummy-Driver`, `Freewheel-Driver`), are
left out. A node is never left out for its name: another Anyway Card
of the same name (the default names are shared) counts.

Otherwise the node is made with `node.force-rate = <rate>` beside its
`node.rate` (never 0, and never `clock.force-rate`), and probed. If the node has not streamed within 5 s of its creation, it
is made again without the force (`PipeWire did not start the card within
5 s, so the force was not taken; ...`): a forced node that has not run
must not move the graph later, with no survey. If the graph is not at
the card's rate within 2 s of its first cycles, the card is made again
without the force (`PipeWire did not move to 44100 Hz
within 2 s; the card was made again without the force (a short gap).`),
counted on the status line and at the end, and PipeWire converts. A
graph moved away later (another program's force, or the user's) is said
(`match lost: PipeWire's graph moved to 48000 Hz (another program forced
it); PipeWire converts.`), and so is its return (`match regained`); the
card is not stopped. The status line says `matched`, `match lost`, or
`not driving`, the last after 50 cycles in a row on which the card,
streaming, did not drive the graph (`pw_stream_is_driving`): another
device's clock then times it, and its drift shows as dropped and padded
blocks; it is counted at the end. A card that cannot be made again ends
the command with why. At the end, after a match: `PipeWire may return to its own rate
once nothing is playing.`

The probe, the loss and the not-driving count are read once a second,
with the status line, so the 2 s probe ends 2 to 3 s after the first
cycle. Measured on PipeWire 1.6.12 (one machine): `node.force-rate` is taken
even when the rate is outside the allowed rates, so they do not keep the
graph where it was. What the bench set was `clock.allowed-rates` in the
`settings` metadata (`pw-metadata -n settings 0`), not the configuration
key `default.clock.allowed-rates`; that the two act alike here is
**UNVERIFIED**. A `clock.force-rate`
in the `settings` metadata wins over the node's force: set after a
match, the graph moves to it (`match lost`), and cleared, it comes back
(`match regained`). So "the graph stayed" (`GraphStayed`, the remake
without the force) follows only a force the graph does not take: on
1.6.12, a `clock.force-rate` set after the survey read the `settings`
metadata (one set before makes the survey refuse) and before the forced
node's first reading of the graph's rate. That span holds the rest of the
survey (up to 2 s), the bridge's pass (50 ms), the time its answer is
used again (up to 5 s) and the move (the real-time thread stopped, the
streams made, the first cycle): a hundred milliseconds or more, up to
several seconds. Or a PipeWire that refuses the force (none known;
**UNVERIFIED** for versions before 1.6.12). A card
that does not start within 5 s (`NotStarted`) takes the same remake. The
code path stays for those and for releases that change the rule: it
costs a probe already needed for `match lost`, and its remake is the one
the bench drives on demand (B4 below).

### The bridge on PipeWire: `PwCard` (bench in part, 2026-12-17)

`anyway-card-bridge` has a Linux host for the bridge, `pipewire::PwCard`
(feature `pipewire`), beside the Mac's card. It is the bridge's own card,
not `receive --card` or `send --card`: one card with inputs and outputs,
whose feeds and sends the bridge runs (no command uses it yet;
`examples/linux_bridge.rs` runs it for the bench).

How it is made:

- two PipeWire streams on a thread of their own, in one `node.group`:
  the card's **inputs** are an `Audio/Source` (programs record what the
  bridge's feeds put there), the node that drives the group
  (`node.driver`, `priority.driver` 30000); its **outputs** are an
  `Audio/Sink` (programs play to it, and the bridge's sends send it);
- 32-bit float, 64 channels a side at most, 2 in and 2 out by default,
  named "Anyway Card" (" inputs" and " outputs" in the nodes' names);
- the card's frame count is the line the bridge publishes, and the
  bridge's real-time thread starts each PipeWire cycle (`tick`) when that
  count reaches it: 5 packets of a millisecond a cycle (240 frames at 48
  kHz), up to one pass late, never early; the inputs are written, and the
  outputs read, a cycle and two packets from the present frame (336
  frames at 48 kHz);
- a feed is read at least that lead, a packet and 2 ms behind its
  timestamps (480 frames at 48 kHz, 473 at 44.1 kHz), the packet being
  the card's 1 ms or, when longer, the feed's own (a 4 ms feed: 624
  frames at 48 kHz), so that every feed has 2 ms after a packet's last
  frame to be late by. A packet stored after the card took its frames is
  counted in the feed's `late` (`FeedState::Receiving`), except between a
  restart of the stream and the feed's next description, when the
  bridge reads by the old stream's positions and the count stays put;
- the cycle is forced (`node.force-quantum`) in the graph's frames, kept
  in step every 20 ms when the graph runs at another rate, as on `receive
  --card`;
- each card's two nodes have a `node.group` of their own
  (`paradiso-bridge-<pid>-<n>`), so no two cards share a driver.

When the bridge is off the card (its real-time thread stopped for a move,
parked for a remake, attaching the card again, stopped by itself, or not
started yet), nothing ticks. The card's thread then starts the cycles
itself (`PwCard::fallback_cycles` counts them), woken by a timer every half
cycle but paced by the line: the time and frame of the real-time thread's
last cycle, run on at the card's rate. Each wake starts the next cycle once
the line has reached it, so the fallback's cycles come one a cycle on
average and keep the line's frames whatever its timer's lateness (more
than two cycles behind, it starts the cycle the line is in). All of its
times are the bridge's clock (`CLOCK_MONOTONIC_RAW`), the line's; the
timer, on `CLOCK_MONOTONIC`, only wakes it. The line is run on at the
nominal rate, without the line's last correction, so over a long time off
it drifts by the clock's error (100 ppm is 24 frames in 5 s at 48 kHz,
under a tenth of a cycle). The bridge says when it goes off (`CardIo::off_card`, at a park, a
reattach and the end of its run), so the fallback takes over at its next
timer; it is on again from its next tick. A stall of the real-time thread
that says nothing (more than two cycles, 10 ms, without a tick) also hands
over to the fallback, and back at the next tick.

Only one of the two starts a cycle at a time: each takes a claim with a
compare-exchange and skips its cycle when the other holds it (the
real-time side keeps its cycle due; it never waits). Neither starts one
within a cycle of the other's last (two of the fallback's are at least
half a cycle apart), and the side taking over goes on from the frame after
the other's last cycle. Each publishes its cycle's first frame before it
triggers. The real-time thread's first start after the bridge starts
rejoins its own line once (the fallback's cycles before it counted from
0). A move drops the line kept at the old rate, so the fallback during the
move goes on from the last cycle at the new rate without a jump; the
real-time thread's first start after the move may still rejoin once, its
new line not being the fallback's (a move disconnects the card's programs
anyway). Otherwise, a handover back after a time off goes on without a jump,
the fallback's last cycle being within two cycles of the line (tested
under a timer late or early by up to 40 % of a cycle, over 250 cycles
off). So while its driving stream streams, the group (and any
device PipeWire put under it, since this card's driver priority is the
highest) is never without cycles for more than about two cycles, plus the
card's thread's own lateness (it is not a real-time thread). The
fallback's cycles hand the programs recording silence (counted as missing
input) and drop what programs play. The other way, stopping being the
driver while the bridge is off, was not taken: a stream's driving is set
when it connects, so it would mean making the node again, which
disconnects its programs. The streams are absent only while the card's
thread makes them again (a move, a remake, a resize), when their programs
are disconnected anyway. **UNVERIFIED**: that `pw_stream_trigger_process`
may be called from the card's thread at one moment and the bridge's
real-time thread at another (never both at once, by the claim).

A reattach waits up to 1 s for the card's thread; if it is slower, the
next reattach waits for the same answer rather than asking again, so one
slow answer does not give the card up.

When the card's thread does not answer an ask of the card's owner within
5 s (making the card, making it again, resizing it before start), the card
is given up: the thread is asked
to stop, which takes down anything it made, and the card's trouble says
why from then on; every later ask fails at once. `PwCard::new` that gives
up (no answer, or PipeWire could not make the card) stops the thread the
same way, so nothing of the card stays in PipeWire, and it waits up to 2 s
for the thread to end before leaving it to end on its own.

Under `--rate-mismatch match`:

- the card offers every rate a stream is sent at; whether PipeWire takes
  one is probed after the move;
- at a move the bridge asks the host's survey of PipeWire (the same rules
  as above; with `PwCardConfig::force_shared_rate`, as
  `--force-shared-rate`). It runs on a thread of its own, and the bridge
  asks again each pass until it answers (up to 2 s): its passes never
  wait. A program recording from or playing to the card is a running
  stream, so the survey refuses whenever the card is in use, unless
  forced. Forced, what was running is told after the move
  (`Told::SharedGraphOverridden`; `anyway-stream` says `--force-shared-rate:
  PipeWire's graph was moved to 44100 Hz although other programs were
  using it (mpv).`);
- the move itself stops the bridge's real-time thread, makes the streams
  again at the new rate with `node.force-rate`, and starts it again: **every
  program recording from or playing to the card is disconnected**. A
  host program says so at its start under match, in these words
  (`pipewire::MATCH_DISCONNECTS`): `Under --rate-mismatch match the card
  may move once, to the first stream's rate: PipeWire's node is then made
  again, and every program recording from or playing to the card is
  disconnected.` The move is said `The card moved from 48000 Hz to 44100
  Hz to match "Stage". Programs using the card were disconnected.`;
- the force is probed as on `receive --card`: 2 s from the graph's first
  reading, and 5 s for the card to start. Read every 50 ms (the bridge's
  pass), not once a second. A force not taken asks for the card to be
  made again without it, which the bridge does with its real-time thread
  **parked** (it stops calling the card, keeps its sends and feeds, and
  goes on after it: to them it is a stall, as long as making the streams
  again takes, up to 5 s, after which the card is given up; receivers of
  the sends see that gap too). If the real-time thread cannot park within
  200 ms (it is attaching the card again), the remake is asked again a
  second later. The card keeps the new rate,
  and PipeWire converts between it and the graph: `The card moved from
  48000 Hz to 44100 Hz to match "Stage", but PipeWire's graph stayed at
  48000 Hz: PipeWire converts between them. The card was made again
  without the force (a short gap).`;
- a match lost and regained, and the card not driving its graph, are
  told by the bridge (`Told::MatchLost`, `MatchRegained`, `NotDriving`);
- a move that fails (the streams could not be made at the rate: they are
  made again at the old one) says why: `could not be matched: the card
  could not be moved (...)`; a survey that could not be made likewise.

Taking a stream down (a move, a remake, a resize, the end) is done on the
card's thread in this order: the two timers; then the real-time side's
pointer to the driving stream is cleared and the thread waits until that
side is out of any use of it; then each stream is disconnected, its
listener dropped, and the stream dropped.

What it does not do yet: show channel names (PipeWire names a stream's
ports by position; the names given are kept), come back after PipeWire
restarts (its trouble says what PipeWire said), or write PipeWire's driver
clock (`spa_io_clock`), so a device following it sees the trigger's time
and a `rate_diff` of 1. One driver in a `node.group` does run a sink in
the same group that nothing is linked to (bench step L2, PipeWire
1.6.12: the outputs node cycled under the inputs before any program was
linked).

Bench steps (each uses the real PipeWire graph; L1, L2, B7 and L3 run
on PipeWire 1.6.12 by 2026-12-17, L3b, L4 and B4 owed):

- **L1**: `cargo test -p anyway-card-bridge --features pipewire --lib
  -- --ignored the_card_is_made_and_taken_down`. `pw-dump` while it runs
  shows the two nodes; none is left after.
- **L2**: `linux_bridge --interface <bench address> --domain <private>
  --feed <a 48 kHz stream> --send Loop` with a program recording from the
  card and one playing to it: the feed is heard by the recording program,
  the playing program is heard in "Loop", both cycle at 5 ms (`pw-top`),
  and the card drives (`pw-top`'s driver column).
- **B7**: the same under `--match` with a 44.1 kHz stream, nothing else
  using PipeWire: the move is told with the disconnect words, `pw-top`
  shows 44.1 kHz; with a program connected first, `SharedGraph` names it;
  with `pw-metadata -n settings 0 clock.force-rate 48000` set before the
  start, the survey refuses (`clock.force-rate` not 0) and the card stays
  at 48 kHz, PipeWire converting. (Run 2026-12-17 on PipeWire 1.6.12: the
  move and `SharedGraph` pass; `clock.allowed-rates = [ 48000 ]` in the
  `settings` metadata does not stop the move, since 1.6.12 takes `node.force-rate` outside the
  allowed rates, so that is no way to make the graph stay.)
- **L3**, the probe's reading: under `--match`, once the card has moved
  to 44.1 kHz and is matched, `pw-metadata -n settings 0 clock.force-rate
  48000`, then `... clock.force-rate 0` a few seconds later. **Pass**:
  the bridge tells `MatchLost` (graph 48000 Hz) within about a second of
  the first, while `pw-top` shows 48 kHz, and `MatchRegained` after the
  second: the rate the card reads (`pw_time.rate` in the driving stream's
  `process`) is the graph's, not the node's own. **Fail**: nothing told,
  or a rate that is not `pw-top`'s. (Run 2026-12-17 on 1.6.12: pass.)
  **L3b**, `GraphStayed` (not run yet): the same, with `clock.force-rate
  48000` set while the survey is pending, between the feed being
  described and the move. **Pass**: `GraphStayed` (graph 48000 Hz) 2 to
  3 s after the move, one remake, the feed still heard. Set too early, the
  survey refuses (`clock.force-rate` not 0); too late, `MatchLost` as in
  L3: either is a miss, to be run again, not a fail.
- **L4**, the bridge off the card (`linux_bridge` is built with
  `--features pipewire,test-support`): `linux_bridge ... --remake-at 10
  --resize-at 20 4 4 --seconds 30` with a program playing to the card
  and, linked into the card's group, a hardware sink. Both the remake
  (10 s) and the resize (20 s) make the streams again, which disconnects
  the program (reconnect it, or let the session manager); what L4 watches
  is the time around them, the bridge parked or attaching the card again
  while the streams exist: `pw-top` keeps showing cycles on the card's
  group, and the hardware sink does not stall for more than about 10 ms
  (`pw-top`'s ERR column does not climb). The status line's `fallback` count goes up
  at each and stays put between them; `input missing` goes up only around
  them. **Pass** also needs no xrun in PipeWire's log at the handovers.
  Two of the fallback's starts may come as little as half a cycle apart
  (a late wake followed by one on time), by design: that must not show as
  an xrun either.
- **B4 on the host**, the remake while a send runs: `linux_bridge ...
  --send Loop --remake-at 10 --seconds 30`, without `--match` (under
  match a running send blocks every move, so no forced remake follows
  one; `--remake-at` asks the host for the same remake directly through
  `PwCardHooks::ask_remake`, which makes the card again without a force,
  as a remake after a force not taken does). **Pass**: `remakes 1` on the status line,
  "Loop" received elsewhere stalls for the remake and goes on with the
  same session (no withdrawal, no new SAP announcement), and the bridge
  is not stopped.

## 2 and 3. What exists, and what the maintainers would take

Read on 2026-12-12 from mirrors of the kernel mailing lists (marc.info,
lkml.iu.edu; lore.kernel.org would not serve an automated reader). Two
items were read a second time directly: the reply of 2026-12-10 and the
utimer document. The rest is one reading and should be checked before it
is relied on.

**A driver with RTP and PTP inside it has no realistic way in.**

- Merging's `ravenna-alsa-lkm` is such a driver: RTP, a PTP follower and
  the ALSA card in a kernel module, configuration in a daemon. It has
  been out of tree since 2017 and is still maintained. No submission to
  the kernel lists was found. `aes67-linux-daemon` (GPL-3.0) replaces
  Merging's closed daemon and carries a patched copy of the module.
- The nearest thing ever posted, Henrik Austad's TSN driver with an ALSA
  shim (2016), was turned down on its architecture by the PTP maintainer
  ("leave all of the format and encoding task to the userland") and not
  merged.
- AVTP audio went in instead as a user-space alsa-lib plugin (the AAF
  plugin, alsa-plugins, 2018).

**A thin kernel card fed from user space was turned down two days before
this was written.** To an RFC for a PCM front end to a user-space audio
engine, Takashi Iwai (the sound maintainer) replied on 2026-12-10 that a
thin module bridging ALSA's kernel interface to a user-space daemon is
"nothing for upstream", and pointed to alsa-lib's plugins or CUSE. That
is one message, not a long argument, but it is the default answer.

**What the kernel already has for this:** `snd-aloop`, the loopback
card, can be clocked by an ALSA timer (`timer_source`, since 5.5), and
since 6.12 a program can create and tick such a timer itself
(`CONFIG_SND_UTIMER`: `SNDRV_TIMER_IOCTL_CREATE` and
`SNDRV_TIMER_IOCTL_TRIGGER` on `/dev/snd/timer`). The kernel's own
document gives PTP clocks and a network program feeding `snd-aloop` as
what it is for. Fedora 44's kernel (7.3.8) has both
(`CONFIG_SND_UTIMER=y`, `CONFIG_SND_ALOOP=m`). So a card that programs
open through ALSA directly, running at the network's rate, needs no new
kernel code: Anyway Stream would tick the timer from its clock and take the
audio from the loopback's other side. Tried with a stand-in clock: see
question 1 above.

**Rust in the kernel's sound tree:** nothing merged; abstractions were
posted as an RFC in October 2026 and the maintainer has an unsubmitted
branch. A Rust driver would wait on those.

### What this means for the plan

1. The PipeWire card (above) is the product for a desktop, and needs no
   one's acceptance.
2. For programs that bypass PipeWire, `snd-aloop` with a timer Anyway Stream
   ticks: the kernel's own answer to this problem, and shown to work
   above. What it would take in Anyway Stream is the timer (two ioctls) and
   reading the loopback's other side.
3. A kernel driver of our own is not worth designing unless 2 falls
   short in a way that can be shown, and then the likely contribution is
   a small improvement to `snd-aloop` or the timers, not a new driver.

Sources: Merging's README
(bitbucket.org/MergingTechnologies/ravenna-alsa-lkm);
github.com/bondagit/aes67-linux-daemon; the TSN threads
(lkml.iu.edu/hypermail/linux/kernel/1606.1/04384.html and
1612.2/00780.html); the AAF plugin
(github.com/alsa-project/alsa-plugins, doc/aaf.txt); the reply of
2026-12-10 (marc.info/?l=linux-sound&m=179690811390000); utimers
(docs.kernel.org/sound/utimers.html); the Rust RFC
(marc.info/?l=linux-sound&m=179172365215630).

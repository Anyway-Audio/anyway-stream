# A Linux sound card: findings

Answers to the questions in "The Linux sound card driver" in
[hardware-testing.md](hardware-testing.md), written down as they are found.
So far: the first half of question 1.

## 1. What a user-space-only card gives us today

### PipeWire: works with no new code (2026-12-12)

Fedora 44, kernel 7.3.8, PipeWire with pipewire-pulse, a laptop, everything
over loopback (127.0.0.1), sender free-running. The Paradiso binary was
main plus the playout and integer-sample changes (#14, #16).

Two PipeWire modules make a card any program can play to:

    pactl load-module module-null-sink sink_name=paradiso_card \
        sink_properties=device.description=Paradiso rate=48000 channels=2
    pactl load-module module-remap-source master=paradiso_card.monitor \
        source_name=paradiso_tap

    PIPEWIRE_NODE=paradiso_tap paradiso send --input-device pipewire ...

"Paradiso" then appears as an output in every program and in the desktop's
sound settings, and what is played to it goes out as an AES67 stream. The
second module is needed because the ALSA route Paradiso uses will not
capture from an output directly: pointed at `paradiso_card` or
`paradiso_card.monitor` it silently captured the default microphone
instead. `pactl unload-module` with the two numbers printed removes them;
they do not survive a restart of PipeWire.

Measured, with `pw-play` as the program:

| | Result |
|---|---|
| 90 s of a 1 kHz tone at -20 dBFS, received by a second Paradiso into a file | 90,008 packets, none lost, late or reordered, no gaps |
| Level | -20.00 dBFS |
| THD+N | -113.2 dB |
| Frequency, each second | 999.997 to 1000.004 Hz |
| Sender | 0 resyncs, rate correction within 5 ppm, capture margin +2.9 to +3.2 ms at the default 25 ms |
| End to end: into the card, across the network, out of a second null sink played by `paradiso receive --play` | 58.2 ms median (57.8 to 59.0 over 43 noise bursts), lined up by cross-correlation in one four-channel recording |

Where the 58 ms goes, from the settings in use: 25 ms is the sender's
capture delay (a sample is sent 25 ms after PipeWire says it was
captured), 22 ms is the receiver's link offset when there is no PTP clock
(one 512-frame block, the resampler's reach, and 10 ms for the network),
and the rest, about 11 ms, is PipeWire at the far end. The split of that
last part was not measured separately.

What this does not show:

- **Clocking.** The null sink and the free-running sender both run from
  this machine's clock, so there was nothing to correct. Against a PTP
  grandmaster the card runs at PipeWire's rate, not the network's, and
  Paradiso resamples to the network's rate (the same loop that held a
  real card within about 15 ppm of a Dante device in the playback tests).
  Programs therefore do **not** see a card that runs at the network's
  rate, which "What is already settled" asks for. Not yet tried against a
  real grandmaster.
- **Latency.** The sender's 25 ms is set by PipeWire's delay to the
  capture callback (22 to 23 ms was measured on a real input, in blocks of
  512 frames). A smaller PipeWire quantum should lower it; not tried.
- **Recording from the network** (the card's input side): the mirror
  image, a null sink that `paradiso receive --play` plays into and
  programs record from. The pieces were used in the latency test but not
  tried as a recording source in a program.
- **More than two channels, and more than one stream.**

### snd-aloop: not yet tried

Needs `sudo modprobe snd-aloop`.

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

**It only takes kernel clocks.** Paradiso's PTP clock is a model held in
the program (network time as a function of the monotonic clock), so
PipeWire's driver node cannot follow it. Three ways across, none tried:

1. *Paradiso as the driver.* Any node with `node.driver = true` is a
   candidate to start the graph's cycles, the highest `priority.driver`
   wins, and a client that is driving "calls trigger_process() to start
   the graph". A driver may follow a clock other than the monotonic one by
   pacing a monotonic timer to it and reporting the rate difference; the
   documents describe exactly this. Paradiso's clock model is that
   mapping. Programs playing to such a node would run at the network's
   rate with nothing resampled on their path, and PipeWire's own adaptive
   resampler would match any real sound card in the same graph. It needs
   PipeWire's native interface (not ALSA through cpal), so a Linux-only
   dependency, best kept optional.
2. *Discipline a kernel clock.* Steer the system's TAI clock from
   Paradiso's follower and set `clock.id = tai`. Needs the privilege to
   set the clock and fights NTP (chrony runs here by default).
3. *A PTP hardware clock that software steers.* The kernel's mock PTP
   clock module is not built for Fedora's kernel (no `ptp_mock`), so this
   would itself be kernel work.

Open, for route 1: how steadily a program can start cycles (it is the
graph's timing), the latency at a small quantum, and what happens when a
program plays to the network card and the speakers at once (which driver
wins, and where the resampling then happens).

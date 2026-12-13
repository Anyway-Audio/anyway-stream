# The Paradiso sound card for macOS: findings

A Core Audio plug-in that shows every Mac program a sound card named
"Paradiso", whose audio and clock come from another program (the owner)
through shared memory. This page has what the throwaway trial showed, how to
build, install and use the card, and what the bench measured on the installed
card on 2026-12-12. Design: the local spec
`.superpowers/specs/2026-12-12-mac-sound-card-design.md`.

## The trial (2026-12-12)

A throwaway plug-in and probe were installed and run on this Mac before the
card was designed. They have been deleted; their findings:

| Question | Result |
|---|---|
| Does a plug-in built in Rust (a cdylib in a .driver bundle, ad-hoc signed) load? | Yes. "Paradiso Spike" appeared with 2 in, 2 out, in its own process "Core Audio Driver (ParadisoSpike.driver)". |
| Can the plug-in share memory with an ordinary program? | Yes, every way tried: POSIX shared memory made by the plug-in and opened by the program; made by the program and opened by the plug-in; a file in /tmp; a descriptor passed over a Unix socket. Counts written by the audio thread were read live by the program through each. Local UDP also worked both ways. Only a file in the plug-in's own temporary folder was closed to the program. |
| Can a program steer the card's clock? | Yes. Set through a custom property to +1000 ppm, a program playing to the card was asked for 48,047.93 frames/s (+998.6 ppm) and Core Audio's own timestamps ran at +1000.6 ppm; at 0 ppm, +0.0 ppm. |
| Can a program send the plug-in settings? | Yes, custom properties carrying text, both set and read. |

The trial did not try a Mach service, recording through Core Audio, more than
2 channels, changing the channel count, latency or load. The bench below
covers all of those but the Mach service.

## Build, install, use

From `macos-driver/` (its own Cargo workspace):

    ./build.sh                          # builds and ad-hoc signs build/Paradiso.driver
    sudo "$PWD/install.sh"              # copies it to /Library/Audio/Plug-Ins/HAL, restarts Core Audio
    sudo "$PWD/uninstall.sh"            # removes it, restarts Core Audio

Installing and removing restart Core Audio, which stops all sound on the Mac
for a moment. The card then shows as "Paradiso", 2 in and 2 out at 48 kHz, in
every program and in `system_profiler SPAudioDataType`. It is there whether
or not an owner runs; without one it records silence and discards what is
played.

The bench tool, built with `cargo build --release -p paradiso-card-tool`:

    target/release/paradiso-card status            # counts, owner, ring heads, input frames missing, rate
    target/release/paradiso-card channels 64 64    # 2 to 256 each way; kept across Core Audio restarts (not yet checked, below)
    target/release/paradiso-card tone --level -80 --channel 64   # owns the card, feeds a sine into its inputs
    target/release/paradiso-card meter             # read-only beside any owner (or none): peak of each output
    target/release/paradiso-card loop              # owns the card, output n comes back as input n
    target/release/paradiso-card clock 500         # owns the card, runs it 500 ppm fast (within ±1000)

One program owns the card at a time; a second one is told which process owns
it and exits with status 1. The owning commands (`tone`, `loop`, `clock`)
run their loop as a real-time thread (see "What failed" for why). `meter`
only watches: it claims nothing and publishes no clock, so it runs with no
owner or beside one (checked beside `tone`, which it leaves owning the card,
and beside `loop` with the bench playing at -80 dBFS, where it read -80.0 on
both outputs). It runs on the ordinary policy: a late pass can only delay or
drop peaks from its own reading.

The bench client is an example in the card crate, a Core Audio program that
opens only the device whose UID is `ParadisoCard_UID` and changes no default
device. It plays a pseudo-random signal at -80 dBFS (each sample a
pseudo-random 24-bit value, never 0) and, in `loop` mode, checks every recorded
frame bit for bit against what was played:

    cargo build --release -p paradiso-card --example bench
    target/release/examples/bench play   [--seconds n] [--buffer frames] [--every n]
    target/release/examples/bench loop   [--seconds n] [--buffer frames] [--every n]
    target/release/examples/bench record [--seconds n]     # peak of each input channel
    target/release/examples/bench who                      # is the card a default device; who uses it

Each report line gives callbacks, the longest gap between them, the card's
rate by Core Audio's timestamps, frames recorded exact, zero or wrong, the
round trip, and what the shared memory says (owner, input frames missing, the
owner's lead).

## Channel names

Each channel can be given a name, which Core Audio's own element-name
property ('lchn', per channel in the input and output scopes) then answers,
so programs and Audio MIDI Setup show it. A channel with no name answers
"Paradiso N" as before.

    target/release/paradiso-card names                 # print the names
    target/release/paradiso-card names i1=L o2=Sub     # i = input, o = output, channels from 1
    target/release/paradiso-card names i1=             # an empty name clears that channel
    target/release/paradiso-card names clear           # clears every name

In the plug-in this is one more custom device property, `pdNm` (CFString,
settable): lines `i<N>=<name>` and `o<N>=<name>` separated by a line break,
or the single word `clear`. Names are trimmed and at most 63 bytes of UTF-8
with no control character inside; a line that does not parse (the channel
number is digits only, 1 to 256), a longer name, more than 512 lines, a
blank line (so a trailing line break), the empty value, or a CFString over
65,536 UTF-16 units (refused before it is read) refuses the whole value and
changes nothing. One parser and validator (`layout/src/names.rs`) serves the
plug-in, the control module and the bench tool. They apply at once (no configuration change,
no pause in the audio), are kept in Core Audio's storage under `names` for
the next start, and Core Audio is told that 'lchn' and `pdNm` changed. Names
for channels above the current count are kept and show when the count grows.
Reading `pdNm` gives all of them, inputs then outputs. Names are only touched
from property calls and Initialize, never from the audio callbacks. A card
installed before this build has no `pdNm`: `names` then prints Core Audio's
error and exits 1.

## Measured (2026-12-12)

This Mac: MacBook Neo (Apple silicon, 6 cores, 8 GB), macOS 27.2.1. Other
sessions were running builds and tests on it throughout: the load average was
2 to 14. Unless said otherwise the bench used Core Audio's default buffer of
512 frames, and the tool ran as a real-time thread (commit bf525fd).

### Clock

    target/release/examples/bench play --seconds 40 &
    sleep 5; target/release/paradiso-card clock 500 &     # stopped with SIGINT 20 s later
    target/release/paradiso-card status                   # every 0.3 s throughout (its rate line)

These numbers were taken on the earlier build, before the slew limit (see
"This build" below): the rate steps they show are that build's.

Two rates were measured at once (run of 2026-12-12, after the fix wave):

- **The plug-in's own rate**, from `paradiso-card status`: the rate of the
  latest zero timestamp the plug-in published, one rate per zero period of
  16,384 frames (0.34 s).
- **Core Audio's rate**, from the bench: the rate of the host timestamps Core
  Audio gave the bench's IOProc, over 1 s windows. Core Audio makes these
  from the plug-in's zero timestamps with its own follower.

| Seconds from the bench's start | Plug-in's own rate (ppm) | Core Audio's rate (ppm, the second ending then) |
|---|---|---|
| 0 to 4.9 (no owner) | +0.0 | +0.0 |
| 5.0 | `clock 500` starts | |
| 5.17 | +494.8 | |
| 5.49 to 24.78 | +500.0 in every sample | 6: +374.8, 7: +548.4, 8: +443.8, 9: +550.3, 10: +533.4, 12: +516.7, 14: +508.3, 16: +504.0, 19: +501.3, 21 to 25: +499.3 to +500.7 |
| 25.03 | SIGINT; the target goes stale 0.5 s later | |
| 25.43 to 28.05 | +450, +400, +350, +300, +250, +200, +150, +100, +50 (one step per sample) | 26: +480.2, 27: +324.0, 28: +156.0 |
| 28.38 to 40.1 | +0.0 in every sample, never below 0 | 29: -8.9, 30: -45.9, 31: -32.2, 32: -22.6, 34: -10.8, 36: -4.7, 37: +5.8, 38: -5.1, 40: -2.7 |

The plug-in did what its code says: on the owner's +500 ppm line it went to
+500 within one zero period (the first period at +494.8 carried a small phase
correction) and stayed exactly there; with the owner gone it eased back
50 ppm per period, reaching 0 in 3.3 s, with no undershoot. The overshoot
(+550 ppm peak, about 11 s to come within 5 ppm of +500) and the undershoot
(-46 ppm, about 11 s to come within 5 ppm of 0) are Core Audio's: its follower
reacting to a step and to a ramp in the zero timestamps. The earlier write-up
put them on the plug-in's clock because it had only the bench's figure
(+597 peak, -50 low in that run, and +577, -53 with the ordinary-priority
tool). The card's frames are numbered by the plug-in, so what Core Audio's
follower moves is the host time stamped on those frames, not which frame is
which.

The program never stalled: 3,752 callbacks in 40 s, the longest gap 12.08 ms
(a 512-frame buffer is 10.67 ms). Raw samples: the fix-wave report
(`.superpowers/sdd/2026-12-12-mac-sound-card/final-fix-report.md`).

### Sample-exact both ways, and the round trip

    target/release/paradiso-card loop &
    target/release/examples/bench loop --seconds 20 --buffer 64     # and 128, 512

| Buffer | Frames exact | Wrong | Zero (all at the start) | Round trip in card frames | Callback that played a frame to the callback that recorded it |
|---|---|---|---|---|---|
| 64 | 960,640 | 0 | 320 | 192 | 64 + 192 + 64 = 320 frames, 6.7 ms |
| 128 | 960,064 | 0 | 448 | 192 | 128 + 192 + 128 = 448 frames, 9.3 ms |
| 512 | 959,296 | 0 | 1,216 | 192 | 512 + 192 + 512 = 1,216 frames, 25.3 ms |

Every frame that came back was the frame played, bit for bit, at a fixed
delay. The card's own share is the 192 frames (4.0 ms both ways together):
the owner's input lead (144) and output lag (48), the library's defaults.
The rest is the program's buffer, once each way: the card reports a safety
offset and latency of 0 both ways, and Core Audio gave output 512 frames
ahead of "now" and input 512 behind at a 512 buffer (64 and 128 likewise).
Callbacks started 0.01 to 1.6 ms after their "now" timestamp. Input frames
missing stayed unchanged in all three runs.

### Owner killed

    target/release/paradiso-card loop &       # then, 10 s into the bench:
    kill -9 <its pid>; sleep 1; target/release/paradiso-card loop &
    target/release/examples/bench loop --seconds 30

- The program kept getting callbacks: 2,815 in 30 s, the longest gap 10.84 ms.
- Recording turned to exact zeros at the frame after the last one the dead
  owner had written, in the buffer stamped the same millisecond as the kill
  (its lead was 3 ms).
- Nothing repeated: no wrong frame in 1.39 million, and the round trip stayed
  192 frames before and after.
- The new loop started 1.05 s after the kill; the first exact frame came 27 ms
  after it started (51 ms in an earlier run). Its claim took over from the
  dead process at once.
- Until the new owner claimed the card, `status` still named the dead process
  as owner: a dead owner is only noticed when someone asks to own the card.

### Channel counts

    target/release/paradiso-card channels 64 64      # then 256 256, then 2 2
    system_profiler SPAudioDataType                  # Input Channels: 64 / Output Channels: 64, and 256 / 256
    target/release/examples/bench loop --seconds 20  # with paradiso-card loop running
    target/release/examples/bench record --seconds 3 # with paradiso-card tone --level -80 --channel N

| Channels each way | Loop, 20 s | Tone on the last input only | CPU, plug-in process | CPU, paradiso-card loop | CPU, bench |
|---|---|---|---|---|---|
| 2 | 958,784 frames exact, 0 wrong | | 0.20 % | 1.7 % | 0.5 % |
| 64 | 959,296 exact, 0 wrong | channel 64 at -80.00 dBFS, every other channel exactly 0 | 0.90 % | 3.0 % | 2.3 % |
| 256 | 958,784 exact, 0 wrong | channel 256 at -80.00 dBFS, every other channel exactly 0 | 3.1 % | 13.2 % | 9.6 % |

CPU is of one core, from `ps -o time=` over 10 s while the loop and the bench
ran; the plug-in process is "Core Audio Driver (Paradiso.driver)". (With the
ordinary-priority tool, at a load of 9 to 14: 0.30, 0.70, 3.2 % for the
plug-in and 1.3, 2.1, 16 % for the tool.) Every channel was checked, the
last included. At 256 channels the plug-in wrote output later in its cycle:
its output head ran 390 to 970 frames ahead of the card's frame, against 475
to 1,020 at 2 and 64, which still leaves the owner's 48-frame lag ample room.

**Changing the count while a program has the card open** (bench loop and
paradiso-card loop running, `channels 64 64` at 8 s, `channels 2 2` at 18 s):

- 0.47 s after the command the program was told the card's own property
  `pdCh` changed (the stream configuration still read the old counts);
  0.08 s later it was told the stream configuration (`slay`) of input and of
  output changed and that the device changed (`diff`), and the configuration
  then read the new counts. It was not told of new streams or a rate change.
- Its IOProc stopped for 0.54 to 0.56 s, then carried on by itself, with no
  stop and start by the program, with buffers of the new count. Core Audio's
  sample time jumped forward by 25,500 to 26,400 frames, the length of the
  pause: the card's frame count carried on.
- The first 1,216 frames after it were zeros (the rings are emptied and the
  round trip starts again), then every frame was exact at the same 192-frame
  round trip. paradiso-card loop re-attached by itself. Input frames missing:
  0 at the end.

### Five minutes

    target/release/paradiso-card loop &
    target/release/examples/bench loop --seconds 300 --every 10

28,125 callbacks, the longest gap 10.97 ms; 14,398,784 frames exact, 0 wrong,
1,216 zero (the first round trip); input frames missing 0 at 1 s and 0 at
the end; the owner's input lead never below 91 frames.

**One hour: not run yet** (set aside by Chase on 2026-12-12). Command: as for
five minutes with `--seconds 3600 --every 60`.

## What failed

- **The tool's loop fell behind on a busy Mac** (fixed in bf525fd). As an
  ordinary-priority thread, `paradiso-card loop` fell up to 1,804 frames (38 ms)
  behind the card while other sessions loaded the Mac (load average 3 to 14).
  Its input lead is 144 frames, so the frames it wrote after a stall landed
  behind the plug-in's read position and were never heard: the recording had
  bursts of zeros at the end of buffers and input frames missing grew by
  43,409 in five minutes (0.30 % of frames). The samples that did arrive were
  all exact. `tone` did not show it, since it writes ahead of the card's clock
  rather than behind what programs played. Run as a Mach time-constraint
  thread (1 ms period, 0.25 ms computation) the loop never fell below a lead
  of 60 frames and nothing went missing, in every run since. The engine that
  will own the card needs the same.
- **A rate change reaches Core Audio as a step, and Core Audio's follower
  rings on it** (plug-in, not changed here). Measured above: the plug-in's own
  rate went from 0 to +500 ppm in one zero period and back down at 50 ppm a
  period, without overshoot; the rate in Core Audio's timestamps peaked at
  +550 ppm, undershot to -46 ppm on the way back, and took about 11 s each way
  to settle within 5 ppm. The plan asked for +500 within 5 ppm (met: the
  plug-in's rate is +500.0, and Core Audio's +499.3 to +500.7 once settled)
  and a return to 0 within 5 s (the plug-in's rate is at 0 in 3.3 s; Core
  Audio's passes 0 in 4 s but settles in about 11 s). The real gap: the design
  says the card follows a change of rate smoothly, but the plug-in applies a
  change of target of any size (up to 1000 ppm) in one step, and only the
  release has an easing. The remedy, a slew limit in the plug-in so that
  Core Audio sees a gentle ramp, is in the next build (see "This build"),
  not yet measured live. How much it matters depends on how quickly a real
  network rate moves; a network clock normally drifts by far less than
  500 ppm at once.
- **Other programs mix into the card's output.** For part of the bench the
  card was the Mac's default output device: Chase had chosen it in Sound
  settings for a moment (macOS did not choose it by itself, and the bench never
  sets a default device). Then whatever another program played was mixed with the bench's
  signal and looped back: 189,137 and 815,789 frames were wrong in two runs.
  Not a card fault, but it means a check of exactness needs the card not to be
  the default. Those runs were repeated with the card not the default.

## This build (after the 2026-12-12 measurements)

Built on branch `mac-card-fixes` and installed late on 2026-12-12.
Everything measured above this section was measured on the earlier build. What changed:

- **The plug-in no longer trusts the shared header after Initialize.** It
  keeps the region it made for its whole life, without checking the mark
  or version again, and hands Core Audio a zero-timestamp seed of its own,
  changed only when Core Audio performs a channel change. Wiping the mark
  and version or changing the generation in the shared memory no longer
  moves the timeline (a test does exactly that between IO calls). The only
  shared value that steers the timeline is the owner's clock target, still
  clamped to ±1000 ppm. Ring calls still check the counts on every call.
- **Slew limit.** The plug-in's rate moves at most 20 ppm per zero period
  (about 59 ppm a second), toward a target and back home without one (this
  replaces the 50 ppm ease). The correction toward the owner's line is at
  most 100 ppm off the line's ratio, and brakes in time: it never runs
  faster than the slew limit can take back before the error reaches zero.
  In simulation: an owner re-drawing its line through the card's frame
  (as `paradiso-card clock 500` does) gets a ramp to +500 ppm in 25 periods
  (8.5 s) with no overshoot; an owner holding one fixed +500 ppm line gets
  the same ramp, a run at up to +600 ppm to work off the 106 frames lost on
  the way up, then under 1 frame and 1 ppm from about 40 s on, with no
  ringing; with the owner gone, the rate falls 20 ppm a period to exactly
  0 (25 periods from +500), never below. The plug-in runs only when Core
  Audio asks for a zero timestamp; each ask steps every period since the
  last one by itself, each at its own rate, so for gaps of up to 64 periods
  the card's timeline is identical, period for period, to one asked every
  period (a test checks this against random gaps), whatever the cadence:
  steady, alternating 1 and 50 periods, or random. A longer gap runs its
  oldest periods at the rate in force, and the loop settles again after it.
  The cost of stepping after the fact: what Core Audio extrapolated between
  asks can be off the new zero timestamp by up to 0.16 k(k - 1) frames after
  a gap of k periods while the rate is moving (none for k = 1, the case
  while IO runs, since Core Audio then asks many times a period).
- **A heartbeat stamped in the future is stale.** Both checks (the
  plug-in's on the clock target, and a claim's on a silent owner) now treat
  a heartbeat more than 1 ms ahead of the reader's clock as stale, instead
  of fresh until the clock reaches it.
- **install.sh** copies the new bundle in as
  `/Library/Audio/Plug-Ins/HAL/.Paradiso.driver.new`, sets its owner, and
  only then removes the old driver and renames the new one into place, so a
  failed copy leaves the old driver installed. It refuses a bundle that is
  a symbolic link, and removes the temporary copy and stops if it came out
  as one. Both scripts call their
  tools by full path and print their own full path when not run as root.

### Clock on this build

Measured after the reinstall late on 2026-12-12 (the card at 16 in, 16 out):

    target/release/examples/bench play --seconds 60 --every 1 &
    sleep 5; target/release/paradiso-card clock 500 &      # stopped with SIGINT 35 s later
    target/release/paradiso-card status                    # every 0.3 s throughout

| | Plug-in's own rate (`status`) | Core Audio's rate (IOProc timestamps, 1 s windows) |
|---|---|---|
| Before the clock command | +0.0 ppm | +0.0 |
| Seconds 1 to 8 after it started | +20 at once, then +20 more each 0.34 s (+100 at 1.4 s, +200 at 3.3 s, +300 at 5.1 s, +400 at 6.7 s) | +22.5, +57.8, +140.5, +207.4, +269.2, +331.4, +392.4, +452.9 |
| 8.3 s after | +500.0, and every sample from there | +512.8, then a peak of +527.6 at 10 s |
| 11 to 15 s after | +500.0 | +517.9, +512.5, +508.7, +506.6, +504.2 |
| 20 to 35 s after | +500.0 | +501.4 falling to +500.0 (within 0.1 from 27 s) |
| Seconds 1 to 8 after the stop | +480 falling 20 each 0.34 s to +20 | +492.1, +429.6, +363.7, +305.4, +245.2, +182.6, +118.5, +59.9 |
| 8.4 s after | +0.0, and every sample from there | -1.0 |
| 10 to 20 s after | +0.0 | +66.5 (one second), -30.2, -22.8, -19.0, -15.8, -14.5, -10.8, -9.0, -8.3, -6.1, -5.0 |

The plug-in's rate now ramps at exactly 20 ppm per period in both
directions, reaches +500.0 with no overshoot and comes back to exactly 0,
never below. Core Audio's follower still overshoots what it is given, but
less: a peak of +527.6 (it was +550 to +600 against the one-step change),
within 5 ppm of +500 about 7 s after the plug-in arrived there; on the way
home a low of -30 and within 5 ppm of 0 about 12 s after the plug-in
arrived. The program never stalled: 5,627 callbacks in 60 s, the longest gap
10.83 ms.

Also checked on this build:

- **Counts across a Core Audio restart:** set to 16 in, 16 out before the
  reinstall (which restarts Core Audio); still 16 and 16 after it, in
  `status` and `system_profiler`.
- **Names:** `paradiso-card names i1=L i2=R o1=Left o16=Sub`, then
  `paradiso-card names` reads the four back.
- **Exact at 16 channels:** `paradiso-card loop` with
  `bench loop --seconds 60`: 2,879,296 frames exact, 0 wrong, 1,216 zero
  (the first round trip), round trip 192, input frames missing 0, the
  owner's lead never below 90 frames.

## Known gaps

- **The latency margins are constants.** The owner's input lead (144 frames)
  and output lag (48) are not settings, and `status` does not show them.
- **uninstall.sh leaves the shared memory object** `/paradiso-card` until
  the Mac restarts.
- **Any header change must bump the layout version.** Before the plug-in was
  installed the header could gain fields freely; now an owner built against
  another layout must be refused, so every change to it raises
  `LAYOUT_VERSION`.
- **The one-hour run:** not done (see "Five minutes").

## Not tried

- The one-hour run (above).
- Any other sample rate; a clock from a real network; two owners; a Mach
  service.
- Programs other than the bench.

## For Chase to try by hand

- Sound settings: Paradiso listed for input and output; choosing it and
  choosing something else again.
- QuickTime Player: a new audio recording from Paradiso with
  `paradiso-card tone --level -20` running (expect a clean 1 kHz at -20 dBFS).
- A DAW (Logic or Reaper): Paradiso as input and output at 64 channels with
  `paradiso-card loop`, record what it plays; change the count while it is open.
- Smaart: Paradiso as the measurement and reference input with
  `paradiso-card loop` and Smaart's generator playing to it: the transfer function
  should be flat with a fixed delay of 192 frames (4.0 ms) plus Smaart's own
  buffering.

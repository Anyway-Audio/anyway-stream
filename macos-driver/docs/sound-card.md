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
    target/release/paradiso-card meter             # owns the card, prints the peak of each output
    target/release/paradiso-card loop              # owns the card, output n comes back as input n
    target/release/paradiso-card clock 500         # owns the card, runs it 500 ppm fast (within ±1000)

One program owns the card at a time; a second one is told which process owns
it and exits with status 1. The owning commands run their loop as a
real-time thread (see "What failed" for why).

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

## Measured (2026-12-12)

This Mac: MacBook Neo (Apple silicon, 6 cores, 8 GB), macOS 27.2.1. Other
sessions were running builds and tests on it throughout: the load average was
2 to 14. Unless said otherwise the bench used Core Audio's default buffer of
512 frames, and the tool ran as a real-time thread (commit bf525fd).

### Clock

    target/release/examples/bench play --seconds 50 &
    sleep 5; target/release/paradiso-card clock 500 &     # stopped with SIGINT 30 s later

| | Rate by Core Audio's timestamps |
|---|---|
| Before the clock command | +0.0 ppm |
| Seconds 1, 2, 3 after it started | +0.0, +597, +569 |
| 10 s and 11 s after | +506, +504 (1 s windows) |
| 20 s to 30 s after | +500.08 (10 s window), +500.03 (last 5 s) |
| Seconds 1 to 4 after the stop | +480, +324, +150, -9 |
| Seconds 5 to 11 after | -50, -35, -26, -17, -9, -6, -4.5 |
| 11 to 15 s after | -0.4 (4 s window) |

The program never stalled: 4,689 callbacks in 50 s, the longest gap 10.86 ms
(a 512-frame buffer is 10.67 ms). The rate first moves within 2 s of the command, overshoots to about +600 ppm and
takes about 11 s to come within 5 ppm of +500; after the owner stops it passes
0 within 4 s, undershoots to -50 ppm and takes about 11 s to come within
5 ppm of 0. An earlier run with the ordinary-priority tool gave the same
shape (peak +577, low -53). See "What failed".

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

**One hour (the controller's run, to be filled in):** `____` callbacks, longest
gap `____` ms; frames exact `____`, wrong `____`, zero `____`; input frames missing at
1 s `____` and at the end `____`. Command: as for five minutes with
`--seconds 3600 --every 60`.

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
- **The clock overshoots** (plug-in, not changed here). Following a
  +500 ppm target it peaks near +600 ppm and is within 5 ppm only after about
  11 s; back to the Mac's clock it undershoots to -50 ppm and settles within
  5 ppm after about 11 s. The plan asked for +500 within 5 ppm (met once
  settled: +500.08 over 10 s) and a return to 0 within 5 s (it passes 0 in
  4 s but is not settled there). How much this matters depends on how
  quickly a real network rate moves; the plug-in's easing is the place to
  change it.
- **Other programs mix into the card's output.** For part of the bench the
  card was the Mac's default output device (`system_profiler` said so; the bench
  never sets a default device, and later in the session it was no longer the
  default). Then whatever another program played was mixed with the bench's
  signal and looped back: 189,137 and 815,789 frames were wrong in two runs.
  Not a card fault, but it means a check of exactness needs the card not to be
  the default, and Chase should check whether macOS made it the default by
  itself at install, which the design forbids.

## Not tried

- **Counts surviving a Core Audio restart.** Needs a restart of Core Audio
  (sudo); not done. To check: `paradiso-card channels 64 64`, then
  `sudo killall coreaudiod`, then `paradiso-card status` and `system_profiler`; then
  return to 2 2.
- The one-hour run (above, by the controller).
- Any other sample rate; a clock from a real network; two owners; a Mach
  service.
- Programs other than the bench.

## For Chase to try by hand

- Sound settings: Paradiso listed for input and output; choosing it and
  choosing something else again; whether it was made the default without
  anyone choosing it.
- QuickTime Player: a new audio recording from Paradiso with
  `paradiso-card tone --level -20` running (expect a clean 1 kHz at -20 dBFS).
- A DAW (Logic or Reaper): Paradiso as input and output at 64 channels with
  `paradiso-card loop`, record what it plays; change the count while it is open.
- Smaart: Paradiso as the measurement and reference input with
  `paradiso-card loop` and Smaart's generator playing to it: the transfer function
  should be flat with a fixed delay of 192 frames (4.0 ms) plus Smaart's own
  buffering.

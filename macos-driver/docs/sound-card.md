# The Anyway Card for macOS: findings

A Core Audio plug-in that shows every Mac program a sound card named
"Anyway Card", whose audio and clock come from another program (the owner)
through shared memory. This page has what the throwaway trial showed, how to
build, install and use the card, and what the bench measured on the installed
card on 2026-12-12, and how `anyway card` did with it on 2026-12-13
("With the anyway command"). Design: the local spec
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

    ./build.sh                          # builds and ad-hoc signs build/Anyway.driver
    sudo "$PWD/install.sh"              # checks it, saves the installed driver, copies it to /Library/Audio/Plug-Ins/HAL, restarts Core Audio
    sudo "$PWD/uninstall.sh"            # removes it, restarts Core Audio

`build.sh` builds the plug-in into `target/bundle`, a target directory nothing else uses (so a test build, which has the plug-in's test hooks, cannot replace the library before it is copied), and refuses the bundle, removing the whole of `build/Anyway.driver`, if its binary carries test-hook text ("a ticker panic for a test", "refused for a test") or exports anything but `AnywayCard_Create`; `./build.sh --check FILE` runs that check alone. It prints the binary's SHA-256 at the end. What `install.sh` checks before it touches anything, where it saves the driver it replaces, every path the two scripts can remove or write, and how to go back: "Before installing, and how to go back" below.

Installing and removing restart Core Audio, which stops all sound on the Mac
for a moment. The card then shows as "Anyway Card", 2 in and 2 out at 48 kHz, in
every program and in `system_profiler SPAudioDataType`. It is there whether
or not an owner runs; without one it records silence and discards what is
played.

The bench tool, built with `cargo build --release -p anyway-card-tool`:

    target/release/anyway-card status            # counts, owner, ring heads, input frames missing, rate
    target/release/anyway-card channels 64 64    # 2 to 256 each way; kept across Core Audio restarts (not yet checked, below)
    target/release/anyway-card tone --level -80 --channel 64   # owns the card, feeds a sine into its inputs
    target/release/anyway-card meter             # read-only beside any owner (or none): peak of each output
    target/release/anyway-card loop              # owns the card, output n comes back as input n (clamped to full scale)
    target/release/anyway-card clock 500         # owns the card, runs it 500 ppm fast (within ±1000)

One program owns the card at a time; a second one is told which process owns
it and exits with status 1. The owning commands (`tone`, `loop`, `clock`)
run their loop as a real-time thread (see "What failed" for why). `meter`
only watches: it claims nothing and publishes no clock, so it runs with no
owner or beside one (checked beside `tone`, which it leaves owning the card,
and beside `loop` with the bench playing at -80 dBFS, where it read -80.0 on
both outputs). It runs on the ordinary policy: a late pass can only delay or
drop peaks from its own reading.

The bench client is an example in the card crate, a Core Audio program that
opens only the device whose UID is `ParadisoCard_UID` (the device UID kept from before the rename) and changes no default
device. It plays a pseudo-random signal at -80 dBFS (each sample a
pseudo-random 24-bit value, never 0) and, in `loop` mode, checks every recorded
frame bit for bit against what was played:

    cargo build --release -p anyway-card --example bench
    target/release/examples/bench play   [--seconds n] [--buffer frames] [--every n]
    target/release/examples/bench loop   [--seconds n] [--buffer frames] [--every n]
    target/release/examples/bench loop --steps24 --play 1-4 --expect 1-2:9-10 --expect 3-4:13-14
                                                           # a network loop: whole 24-bit steps, routed channels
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
"Anyway Card N" as before.

    target/release/anyway-card names                 # print the names
    target/release/anyway-card names i1=L o2=Sub     # i = input, o = output, channels from 1
    target/release/anyway-card names i1=             # an empty name clears that channel
    target/release/anyway-card names clear           # clears every name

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

## The plug-in's version

The device has a read-only text property `pdVr` (global scope, element 0), listed with the other custom properties. Its text is the plug-in's crate version and the lowest and highest layout of the shared memory it serves, for example `0.1.0 layout 1-1`. Both layout numbers come from the layout crate's version constant, so today they are equal. `anyway_card::control::plugin_version()` reads it (`Ok(None)` for a card whose plug-in does not have the property) and `anyway-card status` prints it as `plug-in version: <version>, layouts <lowest> to <highest>`. The builds of 2026-12-12 and 2026-12-13 do not have the property; against them `status` prints `plug-in version: not given (a build before the version property)`.

## Who can open the card's memory (layout 3)

The card's memory goes to the engine of the user at the Mac's screen, and
to nobody else. The design and its reasons are in
`docs/design/card-access.md`; in short:

- Only the shared memory is gated: the card is still an ordinary Core
  Audio device, so any user's program can play into it, and record its
  input with microphone permission, as with any device. The channel
  counts (`pdCh`) and names (`pdNm`) take changes only from the console
  user's programs (others get `'!hog'`, `ControlError::NotConsoleUser`).
- The plug-in makes the memory under a new secret name each time it starts
  (`/anyway-card.` and 96 random bits), creates it exclusively and checks
  it. Nothing is shared under the old fixed name `/anyway-card`; memory an
  earlier plug-in left there is withdrawn and removed, and the name is
  then held by a one-page object of the plug-in's, mode 0600, so nobody can
  make it for an older engine.
- The name is given only through the device's read-only property
  `pdAc` (global scope, element 0), and only to a process whose user is
  the console user. Each request carries 32 fresh random bytes as its
  qualifier (a CFData), and the answer is the name padded with them (XOR),
  so an answer is worth nothing to anyone but the request that asked.
  Anyone else, the login window, root and a request with no such nonce
  get an empty answer, and the plug-in logs one line (`Anyway Card: refused the card's
  memory to process N: ...`). The name is in no log line, status text or
  error.
- How the engine attaches: `Card::watch` and `Card::own` read `pdAc`
  through Core Audio with a new nonce, unpad the answer and check it is a
  well-formed name (else ask again with a new nonce, up to three times,
  then `AttachError::AnswerNotForUs`: Core Audio answered with a value
  meant for another request), open that name, and map it only if it belongs to
  `_coreaudiod` and holds a layout 3 region. An empty answer is
  `AttachError::NotConsoleUser` ("Another user is at the Mac's screen;
  the card goes to that user's Anyway."). `Card::reattach` asks again.
- With nobody at the screen (a headless Mac, or the login window), nobody
  can attach or configure the card, over ssh or as root either.
- One console user at a time: when another user comes to the screen (fast
  user switching, or a log out and in), the plug-in makes new memory under
  a new name and withdraws the old as soon as configd's notification or
  the next ticker wake (about 85 ms) sees the change. However late those
  come, the audio path stops moving audio to and from the old memory 30 s
  after the last look that confirmed its user (the lease, a backstop that
  fails closed, for when no look at all comes: the rightful user is held
  only if no look succeeds for 30 s; a look that sees the user gone closes
  at once); until then the first user's engine still hears what is
  played to the card. The first user's engine sees
  `Reconfigured` from its next ring call and `NotConsoleUser` from
  `reattach`; once the memory is withdrawn no audio played reaches it,
  and nothing it writes is played. The new user's engine attaches as usual.
- What stops the card for the user at the screen, and what does not:
  choosing "Login Window..." in the menu bar's user menu stops it at once
  (the login window, uid 0, is another user at the screen: the memory is
  withdrawn and the engine gets `NotConsoleUser` until that user is
  back); locking the screen (or the screen saver, or the display sleeping)
  does not, as the user stays the console user, and the card plays on.
  An unknown answer from configd is no news: it stops nothing, and only
  the 30 s lease bounds it.
- When Core Audio restarts (a crash, or `killall coreaudiod`) under a
  running engine: the plug-in records the name of the memory it shares
  in its one-page object before the name is given out, and its next
  start withdraws that memory and removes its name. The engine sees
  `Reconfigured`, asks again (`reattach`) and carries on with the new
  memory, with no restart; and the old memory (about 17 MB) does not stay
  until the Mac restarts. `uninstall.sh` removes what the plug-in left
  after its Core Audio restart with the system's `python3` and code inline
  in the script, run as `_coreaudiod` (the memory's user) from `/`: it
  reads the record in `/anyway-card` (only if that is `_coreaudiod`'s,
  mode 0600), removes the memory it names (only a name of the plug-in's
  form) and `/anyway-card`. Nothing from the checkout is run or opened.
  Without `python3` (no developer folder chosen) it says a restart of the
  Mac frees the memory. `tests/forget_memory.sh` runs that code on fake
  objects. `anyway-card forget-memory` (as `_coreaudiod` or root) does the
  same from the library. A package's uninstaller needs the same step.
- An engine of layout 2 cannot open the card's memory with this plug-in
  (the old name is held, mode 0600). This
  engine with a plug-in of layout 2 gets `AttachError::Version`.

### Tone run on the lease build (2026-12-22)

The build: package 0.1.0-cardtest.4 (Anyway Route 8458580e and this
repository's `mac/card-lease` at 12bc29ba; the driver binary's SHA-256
`6f397617262ffbb5a39b9f53c63e612f835740e610e2cf0f865a1514191b1917`).
It has the 30 s lease and the IO cycle waking the ticker. macOS 27.3, an
Apple silicon laptop with 8 GB.

The set-up: one user at the screen, with a second account still logged in
behind it, which makes the run stricter. The postinstall restarted the
second account's agent. The default output was the Anyway Card. A 1 kHz
sine at about -40 dBFS was looped with `afplay`. The user's Route engine
had the card open (2 inputs) and was sending and receiving.

The install: the postinstall said "Core Audio restarted (killall). Anyway
Card driver: 0.1.0 layout 3-3: the one this program is built for", within
the script's run. The driver's host process started after the payload
went in.

What happened (local time):

- 20:09: the tone started.
- 20:29:06 to 20:50:37: CPU load. Workspace tests in debug and release,
  clippy and a fresh release build ran at normal priority with
  `CARGO_BUILD_JOBS=4`. Load averages were 13 to 35.
- The screen was locked, then the Mac slept at 20:49:14 (lid closed).
  DarkWake came at 20:49:18 and FullWake at 20:49:39.
- The tone carried on after the wake.

Result: PASS.

- From the host's start to 20:50 the driver logged no held-call line and
  no late-look line. Its only line was at 20:49:40, just after the wake:
  "the strict timer did not wake the ticker; its own wait did, after
  346 ms".
- The driver host's priorities: when idle (no IO, on an earlier build),
  every thread was at PRI 4T. While playing, the process was at PRI 97,
  with threads at 31T and 37T and one at 97R; this was read at 1 minute
  and at about 40 minutes.
- The engine: no "at the Mac's screen" line during the run.
  - Before the sleep: 2,417,700 packets over 2,420 s, with 0 lost, 0 late
    and 0 reordered.
  - Across the sleep: one 2.00 s receive dropout as the network went. It
    was receiving again after 4 s and sending again after about 7 s.

Not covered: the exact minute of the lock (it is not in our own logs),
and a full hour (the lock and sleep came at about minute 40).

For comparison, the same night on ab468d9d (6 s lease, no wake from the
IO cycle): the ticker woke up to 12.3 s late (asked for 85 ms), and the
strict timer often did not fire.

## Measured (2026-12-12)

This Mac: MacBook Neo (Apple silicon, 6 cores, 8 GB), macOS 27.2.1. Other
sessions were running builds and tests on it throughout: the load average was
2 to 14. Unless said otherwise the bench used Core Audio's default buffer of
512 frames, and the tool ran as a real-time thread (built on 2026-12-12 at 22:17).

### Clock

    target/release/examples/bench play --seconds 40 &
    sleep 5; target/release/anyway-card clock 500 &     # stopped with SIGINT 20 s later
    target/release/anyway-card status                   # every 0.3 s throughout (its rate line)

These numbers were taken on the earlier build, before the slew limit (see
"This build" below): the rate steps they show are that build's.

Two rates were measured at once (run of 2026-12-12, after the fix wave):

- **The plug-in's own rate**, from `anyway-card status`: the rate of the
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

    target/release/anyway-card loop &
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

    target/release/anyway-card loop &       # then, 10 s into the bench:
    kill -9 <its pid>; sleep 1; target/release/anyway-card loop &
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

    target/release/anyway-card channels 64 64      # then 256 256, then 2 2
    system_profiler SPAudioDataType                  # Input Channels: 64 / Output Channels: 64, and 256 / 256
    target/release/examples/bench loop --seconds 20  # with anyway-card loop running
    target/release/examples/bench record --seconds 3 # with anyway-card tone --level -80 --channel N

| Channels each way | Loop, 20 s | Tone on the last input only | CPU, plug-in process | CPU, anyway-card loop | CPU, bench |
|---|---|---|---|---|---|
| 2 | 958,784 frames exact, 0 wrong | | 0.20 % | 1.7 % | 0.5 % |
| 64 | 959,296 exact, 0 wrong | channel 64 at -80.00 dBFS, every other channel exactly 0 | 0.90 % | 3.0 % | 2.3 % |
| 256 | 958,784 exact, 0 wrong | channel 256 at -80.00 dBFS, every other channel exactly 0 | 3.1 % | 13.2 % | 9.6 % |

CPU is of one core, from `ps -o time=` over 10 s while the loop and the bench
ran; the plug-in process is "Core Audio Driver (Anyway.driver)". (With the
ordinary-priority tool, at a load of 9 to 14: 0.30, 0.70, 3.2 % for the
plug-in and 1.3, 2.1, 16 % for the tool.) Every channel was checked, the
last included. At 256 channels the plug-in wrote output later in its cycle:
its output head ran 390 to 970 frames ahead of the card's frame, against 475
to 1,020 at 2 and 64, which still leaves the owner's 48-frame lag ample room.

**Changing the count while a program has the card open** (bench loop and
anyway-card loop running, `channels 64 64` at 8 s, `channels 2 2` at 18 s):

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
  round trip. anyway-card loop re-attached by itself. Input frames missing:
  0 at the end.

### Five minutes

    target/release/anyway-card loop &
    target/release/examples/bench loop --seconds 300 --every 10

28,125 callbacks, the longest gap 10.97 ms; 14,398,784 frames exact, 0 wrong,
1,216 zero (the first round trip); input frames missing 0 at 1 s and 0 at
the end; the owner's input lead never below 91 frames.

**One hour:** run on 2026-12-13 with `anyway card` as the owner rather
than `anyway-card loop`; see "One hour" under "With the anyway-stream
command".

## What failed

- **The tool's loop fell behind on a busy Mac** (fixed on 2026-12-12: the loop now runs as a real-time thread). As an
  ordinary-priority thread, `anyway-card loop` fell up to 1,804 frames (38 ms)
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
  (as `anyway-card clock 500` does) gets a ramp to +500 ppm in 25 periods
  (8.5 s) with no overshoot; an owner holding one fixed +500 ppm line gets
  the same ramp, a run at up to +600 ppm to work off the 106 frames lost on
  the way up, then under 1 frame and 1 ppm from about 40 s on, with no
  ringing; with the owner gone, the rate falls 20 ppm a period to exactly
  0 (25 periods from +500), never below. This build's plug-in runs only when Core
  Audio asks for a zero timestamp (the build of 2026-12-13, "The clock with
  no program" below, also steps it with no IO); each ask steps every period since the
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
- **install.sh** (as it was then; the current one is in "Before
  installing, and how to go back" below) copies the new bundle in as
  `/Library/Audio/Plug-Ins/HAL/.Anyway.driver.new`, sets its owner, and
  only then removes the old driver and renames the new one into place, so a
  failed copy leaves the old driver installed. It refuses a bundle that is
  a symbolic link, and removes the temporary copy and stops if it came out
  as one. Both scripts call their
  tools by full path and print their own full path when not run as root.

### Clock on this build

Measured after the reinstall late on 2026-12-12 (the card at 16 in, 16 out):

    target/release/examples/bench play --seconds 60 --every 1 &
    sleep 5; target/release/anyway-card clock 500 &      # stopped with SIGINT 35 s later
    target/release/anyway-card status                    # every 0.3 s throughout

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
- **Names:** `anyway-card names i1=L i2=R o1=Left o16=Sub`, then
  `anyway-card names` reads the four back.
- **Exact at 16 channels:** `anyway-card loop` with
  `bench loop --seconds 60`: 2,879,296 frames exact, 0 wrong, 1,216 zero
  (the first round trip), round trip 192, input frames missing 0, the
  owner's lead never below 90 frames.

## With the anyway command (2026-12-13)

`anyway card` (in the root workspace, `tools/anyway-cli`) owns the card
and puts AES67 streams on it: each receive onto a range of input channels,
each send from a range of output channels, with the card's clock following
the network's PTP clock. Flags or a TOML file say which stream goes where;
[atmos-resolve.toml](atmos-resolve.toml) is an example (16 inputs from two
8-channel streams with 9.1.6 names, 8 outputs sent as one stream).

    cargo build --release -p anyway-cli              # from the repository root
    target/release/anyway --interface <wired address> card --send "Anyway Mac@1-2" --receive "<AVIO name> : 2@3-4"
    target/release/anyway --interface <wired address> card --file macos-driver/docs/atmos-resolve.toml
    target/release/anyway --interface <wired address> --grandmaster --domain 100 --priority1 1 card ...   # this Mac as the clock

**A stream at another rate.** The card runs at 48 kHz only, and the
command converts no rate. A received stream at another rate (44.1 kHz,
say) is silent, and says both rates: `"Stage" is silent on inputs 1-2:
the stream runs at 44100 Hz; the card at 48000 Hz.` That is
`--rate-mismatch keep`, the default. Under `--rate-mismatch match` (or
`rate_mismatch = "match"` in the mapping file) the bridge would move the
card to the first such stream's rate, if nothing were sending; this
card offers no rate but 48000 Hz (`CardHost::offers` and
`CardHost::set_rate`, their defaults), so the stream stays silent and
says why: `"Stage": silent: the stream runs at 44100 Hz; the card at
48000 Hz, and could not be matched: the card does not offer 44100 Hz.` With a send running it says
instead that the card is sending, naming the sends, since match never
moves a card that is sending. The bridge's re-rate (the card's
real-time thread stopped, the rate asked of the card, the thread started
again at the new rate) is tested on the fake card only; on this card it
never runs: the refusal is known before asking, so the real-time thread
is not stopped. `--force-shared-rate` is refused: there is no shared graph on
this card.

Global options (`--interface`, `--domain`, `--grandmaster`,
`--priority1`) go before the word `card` or after it. Once a second it
prints one status line: the clock, resyncs, the card's input frames missing
and the owner's lead, and for each stream its packets a second, lost and
late packets and peak, or why it is silent.

**The command locks only once a program uses the card** (true of the
plug-in installed for these runs, the build of 2026-12-12). That plug-in's
clock moves only while some program plays or records through the card (Core Audio
asks it for timestamps only then), so the command cannot settle the card on
the network's clock before that: it prints "settling on PTP", and after 10 s
"waiting for a program to use the card". Start the program, then judge. In
the runs below the line locked 1.8 to 8.2 s after the bench began IO. In two
runs started about 4 s after the previous bench had stopped, the line had
locked before the new bench began; why was not looked into. The likely
cause, from reading the code and not from a run: the card's frame is
extrapolated from its last zero timestamp without limit while the card is
idle, and that plug-in's rate does not decay without IO, so a few seconds
after a previous run the idle card still reads as running at the network's
rate and the line measures as settled. A plug-in that
moves its clock without IO would remove the wait: it is now built ("The
clock with no program" below) and, installed on 2026-12-13, it locked 5 s
after the command started with no program open ("Measured after the
install").

What was run, on this Mac (the one in "Measured", macOS 27.2.1), on the
wired USB 2.5 Gb adapter en3 (`--interface <wired address>`) on the same
switch as a Dante AVIO USB-C. The card was at 16 in, 16 out. The bench was
`target/release/examples/bench loop --steps24` (below) at Core Audio's
512-frame buffer. Every sample played was at or below -80 dBFS, and the
tones sent by `anyway send` at -90 dBFS. Release builds of 2026-12-13 00:28 (with the
bench's network loop check) and, for the late-PTP rerun and everything
after it, of 00:39 (with the settle count fix in "Late PTP").

### The bench's network loop check

A network loop goes through L24, so the bench's old signal (any float within
-80 dBFS) comes back rounded, and the old check wanted every output back on
the input of the same number. Two things were added to the bench (2026-12-13):

- `--steps24` plays whole 24-bit steps: k / 2^23 with 1 <= |k| <= 838, so
  at most 9.99e-5 (-80.0 dBFS). The library's L24 encoder multiplies by 2^23
  and rounds, its decoder divides by 2^23, both exact for these values, so
  they come back bit for bit (a test in `mac_card.rs` runs every one of the
  1,676 values through the library's encoder and decoder). The bench
  compares bits, not rounded values.
- `--play 1-2` plays only those outputs (the rest play 0.0), and
  `--expect 3-4:5-6` says outputs 3-4 must come back on inputs 5-6
  (repeatable; `--expect 1-2` means the same inputs; with `--play` alone,
  the played ranges on the same inputs). Each route finds its own round
  trip. A frame counts exact only when every route matches and every input
  no route names is exactly 0.0; a non-zero sample on any other input
  counts the frame wrong and stray. A new round trip must hold for 16
  frames, since one frame of the 1,676-value signal can match by chance
  somewhere in the 24,000 frames searched.

### Loops on one Mac

`card --send "NAME@R" --receive "NAME@R'"` and `bench loop --steps24
--seconds 60`, the command started 4 s before the bench. Domain 100 runs
had `--grandmaster --domain 100 --priority1 1` (this Mac the clock, the
AVIO's domain 0 untouched); domain 0 runs followed the AVIO (PTP master
xx-xx-xx-FF-FE-xx-xx-xx).

| Run | Bench flags | Exact | Zero (before the lock) | Wrong | Stray | Round trip |
|---|---|---|---|---|---|---|
| 2 channels, domain 100: `"Anyway Loop@1-2"` both ways | `--play 1-2` | 2,793,511 | 87,001 | 0 | 0 | 480 |
| 8 channels, domain 100: `"Anyway Loop8@1-8"` both ways | `--play 1-8` | 2,879,520 | 1,504 | 0 | 0 | 480 |
| Two sends, two receives, domain 100: send A from outputs 1-2, B from 3-4; receive A on inputs 9-10, B on 13-14 | `--play 1-4 --expect 1-2:9-10 --expect 3-4:13-14` | 2,879,008 | 1,504 | 0 | 0 | 480 and 480 |
| The same, 10 s, the bench told only of A (a check of the check) | `--play 1-4 --expect 1-2:9-10` | 0 | 1,504 | 478,752 | 478,752 | 480 |
| 2 channels, domain 0, the AVIO's clock | `--play 1-2` | 2,558,336 | 322,176 | 0 | 0 | 480 |

- Every frame after the lock was the frame played, bit for bit, on the
  channels named and nowhere else: in the crossed run inputs 1-8, 11-12 and
  15-16 were exactly 0.0 throughout, and the check of the check shows the
  bench does see B's channels when it is not told of them.
- The round trip is 480 card frames (10.0 ms) every time, which is the
  default `--link-offset-ms` of 10; to it add the program's own buffer once
  each way (512 frames each at the default buffer, as in "Sample-exact both
  ways").
- A status line once locked (2 channels, domain 100):
  `PTP grandmaster (this machine) xx-xx-xx-FF-FE-xx-xx-xx | resyncs 0 | card: input frames missing 1464792, lead 85 frames | "Anyway Loop" in 1-2: 1016 pkt/s  lost 0 late 0 in all  peak -80.0 dBFS | "Anyway Loop" out 1-2: 1018 pkt/s  peak -80.0 dBFS  4942 sent without the card's audio`.
  The last count is the packets sent before the line locked (silence); it
  stays fixed once locked. Input frames missing grew only while settling
  and stayed fixed from the lock to the end in every run. Resyncs 0, lost 0,
  late 0 in every run. The owner's lead was 77 to 96 frames.
- The rate in Core Audio's timestamps (the bench, 1 s windows): within
  -3.3 to +0.1 ppm on domain 100; -34.3 to +20.9 ppm on domain 0, where the
  AVIO's clock read 32 to 69 µs jitter and -4.5 to -9.7 ppm drift against
  this Mac. The card follows the AVIO's line and Core Audio's follower
  follows the card; the samples stay exact.
- Callbacks: the longest gap 10.92 to 11.00 ms (the buffer is 10.67 ms).

### Names

With [atmos-resolve.toml](atmos-resolve.toml) (on domain 0; its receives
were not on the network, so they stayed silent, which is what the status
line said: "not on the network yet"):

- The command printed "Sizing the card to 16 in, 8 out (from 16 in, 16
  out)..." and `anyway-card status` then read 16 in, 8 out.
- `anyway-card names` read `i1=L` ... `i16=Rtr` and `o1=L` ... `o8=Rrs`,
  as in the file.
- Core Audio's 'lchn', read for each element by a small Swift program that
  opens no device: inputs 1 to 16 `L R C LFE Lss Rss Lrs Rrs Lw Rw Ltf Rtf Ltm
  Rtm Ltr Rtr`, outputs 1 to 8 `L R C LFE Ls Rs Lrs Rrs`.
- `system_profiler SPAudioDataType` shows the counts (Input Channels: 16,
  Output Channels: 8) but no channel names at all, for any device.
- The names stay on the card after the command stops. A mapping with no
  names gives each channel the stream's name and its number ("Anyway
  Loop 1"); the command clears the card's names and sets its own at start.

### Late PTP

On domain 101, with nothing else on it. Two ways:

1. A stream with no PTP behind it, then a master. `anyway --domain 101
   send --name "Anyway Late" --free-run --level -90` (no master is needed
   with `--free-run`: the stream is timed by this Mac's clock and its
   description names a local clock, not PTP), then `card --domain 101
   --receive "Anyway Late@1-2"` with no `--grandmaster`, `bench record`
   for IO, and 30 s into the bench `anyway --grandmaster --domain 101
   --priority1 1 ptp`. The command printed "No PTP lock: the card follows
   the first stream's own clock until PTP locks.", found the stream 11 s
   later (its first SAP announcement), followed its clock ("stream-timed by
   "Anyway Late"", -90.0 dBFS in, lost 0), and when the master came:
   "The clock is now PTP (grandmaster xx-xx-xx-FF-FE-xx-xx-xx); the card
   settles on it and the streams are joined again.", resyncs 0 to 1, locked
   to PTP 9 s later and stayed locked, resyncs 1, to the end. The stream
   itself then went silent, saying why: "it would be timed by its own
   packets (the stream names no PTP clock) while the card follows PTP; that
   needs resampling". That is the design (no resampling in this plan), so
   this way shows the clock change and the one resync but cannot show audio
   carrying on: a stream that names PTP needs a master to be stamped by.
2. The card first, then a master that sends. `card --domain 101 --receive
   "Anyway Late2@1-2"` (no master: "no clock yet"), `bench record`, and
   10 s in `anyway --grandmaster --domain 101 --priority1 1 send --name
   "Anyway Late2" --level -90`. The command took PTP as soon as the master
   appeared (no resync: it had no clock to leave), joined the stream, locked
   9 s later, and received -90.0 dBFS with lost 0, late 0 for the remaining
   45 s.

After a master that had just started appeared, the line took 9 to 10 s to
lock. For comparison, with the AVIO's long-running master it locked 6.7 and
8.2 s after the bench began IO, and with this Mac's grandmaster started with
the command 1.8 s after.

**Failed, and fixed** (in the build of 2026-12-13 00:39): in the first run of way 1, the settle count
was not started again when PTP took over from the stream's clock, and 8 s
after the takeover the line read "settling on PTP for 10 s: the clock is too
unsteady to follow (PTP jitter 0.0 ms; a wired network gives well under
1 ms)". The count now starts again at a change of clock, and a long settle
with PTP jitter under the 1 ms threshold says "the card has not settled on
it yet, though PTP jitter is low" instead (two tests). Rerun: as described
in way 1 above, no such line.

### Faults

- **An 8-channel stream on a 2-channel range** (`--send "Anyway Loop8@1-8"
  --receive "Anyway Loop8@1-2"`, domain 100, `bench loop --play 1-8`,
  15 s): reported once and on every status line: ""Anyway Loop8" ... is
  silent on inputs 1-2: the stream has 8 channels, its range 2; it is not
  squeezed in or cut." The bench recorded 720,384 frames, every one exactly
  0.0 on all 16 inputs (stray 0), while the send carried -80.0 dBFS.
- **The sender stopped and started again** (card `--grandmaster --domain 100
  --priority1 1 --receive "Anyway Tone@1-2"`, a separate `anyway --domain
  100 send --name "Anyway Tone" --level -90`, stopped with SIGINT after
  25 s and started again 15 s later): 0 pkt/s for 4 s, then "is silent on
  inputs 1-2: its packets stopped; it is joined again when it returns.",
  then within about 2 s of the new sender starting "packets are arriving
  again." and -90.0 dBFS, lost 0, late 0, resyncs 0 to the end.
- **The card resized under the command** (a mapping with a receive on
  inputs 15-16; `anyway-card channels 2 2` 12 s into the bench): the
  command stopped with status 1 and "error: The Anyway Card was
  resized under this command to 2 in, 2 out; the mapping needs at least 16
  in, 2 out. Stopped.", after "Stopped: sends withdrawn, streams left, card
  released.". The bench saw the change (IO paused 0.50 s, sample time
  jumped 23,556 frames, then 2-channel buffers of zeros). Then
  `anyway-card channels 16 16`.
- **`kill -9` of the command** 10 s into a 2-channel loop on domain 100: the
  recording turned to exact zeros at once (no wrong frame); `status` still
  named the dead process as owner, as before; a new `anyway card` started
  1 s later took the card at once and the recording was exact again 5 s
  after it started (the line settling), at the same 480-frame round trip;
  1,618,821 frames exact, 0 wrong in 40 s. (The bench's "owner input lead
  at least -47961" in that run is its reading of the dead owner's last
  input head, taken just after the kill.)

### Ten minutes

`card --send "Anyway Loop@1-2" --receive "Anyway Loop@1-2" --receive
"<AVIO name> : 2@3-4"` on domain 0, following the AVIO, and `bench loop
--steps24 --play 1-2 --seconds 600`:

- 600.1 s, 56,253 callbacks, the longest gap 11.06 ms; callbacks started
  0.02 to 2.61 ms after their now stamp.
- 28,407,990 frames exact, 0 wrong, 0 stray, 393,546 zero, all before the
  lock 8.2 s after the bench began; round trip 480 throughout.
- Input frames missing 693,355 at the lock and at the end; resyncs 0; both
  receives lost 0, late 0.
- The AVIO's stream was found 17 s after the start and received on inputs
  3-4 at 1000 packets a second. It carries silence (nothing plays into the
  AVIO), and inputs 3-4 were exactly 0.0 throughout, as were inputs 5-16.
- PTP jitter 15 to 57 µs, drift up to -12.4 ppm; the owner's lead 73 to 96
  frames; Core Audio's rate -25.3 to +22.2 ppm a second, -7.14 ppm over the
  run.

### One hour

Run on 2026-12-13 from 02:43:05 to 03:43:49, on battery (49 % at the start,
35 % at the end), with nothing else building or running on the Mac. The
plug-in was the one installed on 2026-12-12 ("This build", before the
change in "The clock with no program"); `anyway-stream` and the bench were built
on 2026-12-13 at 02:39, with the review follow-ups (superseded sends,
the bench's verification). Wired network, following the AVIO's PTP clock on
domain 0 (jitter 25 to 60 µs):

    target/release/anyway --interface <wired address> card --send "Anyway Loop@1-2" --receive "Anyway Loop@1-2" --receive "<AVIO name> : 2@3-4" --seconds 3640
    target/release/examples/bench loop --steps24 --play 1-2 --expect 1-2 --seconds 3600 --every 300    # 20 s later

The bench:

- 3600.1 s, 337,501 callbacks, the longest gap 11.01 ms; callbacks started
  +0.02 to +2.22 ms from their now stamp.
- The round trip locked at 480 frames 1.7 s after the bench started and
  never changed.
- 172,720,067 frames exact, 0 wrong, 0 stray, 80,445 zero, all before the
  lock. Inputs 3-16 stayed exactly zero: the AVIO's stream carried silence.
- Core Audio's rate over the run -8.38 ppm.
- The owner's input lead never below 76 frames.
- Card input frames missing 11,599,988 at 1 s and 11,630,577 at the end,
  unchanged from the lock on: the difference, 30,589, is the settle.

The command:

- 3,640 status lines, every one "resyncs 0".
- Both receives "lost 0 late 0 in all" throughout, at about 1000 packets a
  second.
- The lowest lead shown 77 frames.
- 18,698 packets sent without the card's audio, all before the lock.
- It ended "Stopped: sends withdrawn, streams left, card released", exit 0.

Not shown by this run: audio content on the AVIO's stream (it was silent),
a program other than the bench, mains power.

### Checked by hand (2026-12-13)

By Chase ("that's working. I also see the 16 receives in garageband"),
with `anyway card --send "Anyway Mac@1-2"` running on the wired
interface:

- Dante Controller listed the stream as an AES67 transmitter.
- GarageBand showed the card's 16 inputs.

Not yet done: Dante Controller routing that stream to the AVIO and the AVIO
playing it; channel names seen in a DAW.

### On Wi-Fi

Run by the controller before these (Mac on Wi-Fi en0 only, domain 0, the
AVIO's master heard with 13 to 17 ms of jitter): the line never settled, the
card's rate swung by about ±110 ppm, every send stayed silent for the whole
run, and the receive was refused with its reason. With a lock that noisy the
card cannot follow PTP. `--stream-clock` (receives timed by their own
packets, PTP off) is the mode meant for Wi-Fi; the command was not tried with
it on Wi-Fi. It is for receive-only use: with any send the card is on PTP
or this Mac's clock, and every receive is then silent (timed by its own
packets while the card is not, which would need resampling).

A PTP lock heard after the start now takes the card's clock only once it
has been steady enough to follow (jitter not above 1 ms, the threshold the
library uses for receives) for 3 s; while it is noisy the card stays on the
clock it has and the command says once that a master was heard but its lock
is too unsteady to follow, with the jitter. (In the Wi-Fi run above, made
before this rule, the noisy lock took the clock and the sends went silent.)

### The real-time thread

The engine's own work allocates nothing and takes no lock, but it drives the
library's send sessions, which are less strict, on the same thread (module
comment of `tools/anyway-cli/src/mac_card.rs`): `SendSession::send_next`
takes the PTP service's lock about once a second, to follow a change of
grandmaster, and allocates each SAP announcement it sends. A review found
two more allocations there: the first packet of a session, and the stream
description rebuilt when the grandmaster changes. The final review found two
more exceptions: the card's frame and status are read with the bounded
65,536-try seqlock read rather than the layout's real-time variant, and an
item handed back when the hand-back queue is full is dropped on that thread
(a dropped send session then withdraws its announcement there). The module
comment lists them all. None showed in these runs
(the longest callback gap was 11.06 ms, and lost and late stayed 0), but on
a loaded Mac they are where a stall would come from.

### Not tried with the command

- A program other than the bench playing or recording through the card
  (GarageBand has shown its 16 inputs, "Checked by hand" above; Resolve, a
  DAW recording, Smaart untried).
- The AVIO playing a stream of ours (Dante Controller lists it, but it has
  not been routed to the AVIO), or carrying audio into its stream: both
  need Dante Controller.
- Wi-Fi with `--stream-clock`; any device other than the AVIO; a RAVENNA
  device; more than 16 channels each way on the card; runs longer than an
  hour; `--free-run` with sends; `--dns-domain`.

### For Chase to try by hand (the command)

- Resolve or a DAW: run `anyway card --file macos-driver/docs/atmos-resolve.toml`
  and check the Anyway Card device's channels show the 9.1.6 names (inputs) and
  the 7.1 names (outputs 1-8).
- The AVIO both ways on the wired network: in Dante Controller (which
  lists the stream, "Checked by hand" above) route a stream the command sends (for instance `--send "Anyway Mac@1-2"`) to the
  AVIO's outputs, and put audio into the AVIO's own stream, received with
  `--receive "<AVIO name> : 2@1-2"`.
- A Wi-Fi receive: `anyway --interface <Wi-Fi address> card --stream-clock
  --receive "NAME@1-2"` with a program recording from the card.

## The clock with no program (built and installed 2026-12-13)

Built on branch `card-overnight` on 2026-12-13 and installed that morning.
What was measured on it live is under "Measured after the install" below;
everything else measured in this document was measured on the 2026-12-12
build ("This build" above) or an earlier one.

What changed:

- **The clock runs with no program using the card.** A thread of the
  plug-in's own ("anyway-card-clock"), started at Initialize, wakes every
  quarter of a zero period (85 ms) and steps the clock when no program runs
  IO, as GetZeroTimeStamp does during IO: the published card time is never
  more than about 1.25 periods (0.43 s) old while no program has IO
  started, and up to about 2.25 periods (0.77 s) while one has IO started
  but Core Audio is not asking (the thread steps in only once the latest
  zero timestamp is two periods old); the rate follows the owner's
  target at 20 ppm a period (correction cap 100 ppm) and comes home at the
  same slew when the owner goes, all with no program open. When a program
  starts IO, Core Audio's zero timestamps carry on along the same timeline:
  the frame and host-time pairs it gets after an idle stretch are the ones a
  card asked every period would have given (a test checks this against a
  reference clock); no step and no new seed.
- **Who steps the clock.** One claim (an atomic flag): its holder alone
  steps the clock, publishes the card time and records the zero timestamp.
  GetZeroTimeStamp and the thread only ever try for it with a
  compare-exchange and never wait; a GetZeroTimeStamp that loses returns
  the last zero timestamp recorded, the thread that loses tries again at its
  next wake. The thread does not try while a program has IO started, unless
  the latest zero timestamp is more than two periods old (Core Audio stopped
  asking). A channel change takes the claim while it changes the generation
  and the seed. The clock steps exactly the periods that ended since its
  latest zero timestamp, so no order of these calls steps a period twice or
  skips one (a stress test with IO starting and stopping under a busy
  thread checks it, and fails against a claim released by a loser). The
  rule is written out in `plugin/src/io.rs`.
- **A long gap.** The host clock (`mach_absolute_time`) does not count
  while the Mac sleeps, so sleep is no gap. A thread held off for longer
  than 64 periods (22 s) gets the existing rule: the oldest periods at the
  rate in force, the last 64 one at a time (bringing the rate home if the
  owner is gone meanwhile); the frame count stays whole periods and never
  goes back. Tested at ten hours.
- **Idle cost:** one wake every 85 ms, a few atomic loads, and once a period
  one step of the clock: microseconds. While an engine holds the card's
  memory, each wake also asks configd who is at the screen (about 20 µs
  measured on this Mac, so about 0.25 ms a second). Nothing in the shared memory can make
  it loop or spin: its waits are its own and the clock's step is bounded.
- **If the thread cannot be made**, or later stops on a panic, the card
  works as earlier builds did (the clock moves only during IO; the plug-in
  starts the thread again at the next request, and until a look succeeds
  the card is silent once its 30 s lease runs out: see
  `docs/design/card-access.md`), and its
  status says so: "the clock moves only during IO: no ticker thread" or
  "...: the ticker thread stopped" (both tested).
- **Test hooks are not in the bundle.** The injected host clock, the
  thread's wake and counters, and the refused spawn exist only with the
  plug-in's `test-hooks` cargo feature. Its in-process tests turn it on
  (a dev-dependency of the package on itself); `build.sh` does not.
  GetZeroTimeStamp in the bundle reads the host clock directly.
- **A UID lookup** ('uidd') whose qualifier is not a CFString now finds
  nothing; before, it aborted the plug-in's process.
- **`anyway card`** has no change of logic. Its "waiting for a program to
  use the card" reason (shown when the card time is more than 1 s old) stays
  right against the 2026-12-12 plug-in, and cannot show against this one
  while it runs, since its card time is never more than about 0.77 s old
  (0.43 s with no IO started).
  The one live run made for this item was against the installed old
  plug-in, not this build, and with a `anyway-stream` binary built before the change
  of 2026-12-13 01:48 that says which card's clock stands still (the same
  logic, the older wording): 14 s of `anyway card
  --free-run --receive` on a stream that does not exist (nothing played or
  sent) owned the card and released it as before.

Built with `macos-driver/build.sh` at 2026-12-13 03:51 EST from the source of
that time (the plug-in's behaviour as of 02:34: later changes touched only
doc comments in its source, and the scripts; the bundles of 01:49 and 02:34
are replaced, and the binary is the same, byte for byte, as the one built
at 02:42, the first build made apart that refuses a bundle with test hooks): `macos-driver/build/Anyway.driver`, ready for
`install.sh`. The binary's SHA-256 is
e232cedb7e33514f886a4fe97bdde8b63fb089a3c8636a96a143ab3e8eaea94e; build.sh
checked it carries no test hooks and exports only `AnywayCard_Create`.
Installing it restarts Core Audio.

### Before installing, and how to go back

`install.sh` saves the driver it replaces. Before it touches anything it
says what it will do and waits 10 s (Ctrl-C then stops it with nothing
changed): it reminds you to stop `anyway card` and the bench and to quit
programs using the card, and says whether the installed driver will be
saved. If the installed driver is the same as the new one, file for file
(the same SHA-256 of the whole bundle: a repeat install of the same build),
it is not saved; a driver that differs even only in `Info.plist` is saved, and the saved copy is
left as it is. Otherwise, once the new bundle's root-owned copy has passed
its checks (so a bundle refused there leaves the saved copy as it was), it
is copied to
`/Library/Audio/Plug-Ins/Anyway.driver.previous`, replacing the copy an earlier install
saved there: the copy is made whole under a temporary name (with
`cp -RX`, then cleared and checked like the new copy, below), the earlier one
renamed aside to `.Anyway.driver.previous.old`, the new one renamed in, and
the one set aside removed only once the new driver is in place; when there is one, the script first prints that copy's binary
SHA-256 and date, so you can stop and move it elsewhere. At the end it
prints the saved copy's path and SHA-256 and the command that puts it
back:

    sudo /bin/sh /Library/Audio/Plug-Ins/Anyway.driver.put-back.sh

That file is written by the installer beside the saved copy (owned by root,
mode 644, in a folder only root can write) and holds the whole command, so
it can be read before it is run. It runs nothing from the checkout. If the
file could not be written, the installer prints the whole command as one
line instead; it is this:

    sudo /bin/sh -c 'if ! { [ -d /Library/Audio/Plug-Ins/Anyway.driver.previous ] && [ ! -L /Library/Audio/Plug-Ins/Anyway.driver.previous ] && [ -f /Library/Audio/Plug-Ins/Anyway.driver.previous/Contents/Info.plist ] && [ -f /Library/Audio/Plug-Ins/Anyway.driver.previous/Contents/MacOS/Anyway ] && [ -f /Library/Audio/Plug-Ins/Anyway.driver.previous/Contents/_CodeSignature/CodeResources ] && /usr/bin/codesign --verify /Library/Audio/Plug-Ins/Anyway.driver.previous; }; then echo "put-back refused: /Library/Audio/Plug-Ins/Anyway.driver.previous is not a whole bundle (it needs Contents/Info.plist, Contents/MacOS/Anyway and Contents/_CodeSignature/CodeResources, and must pass codesign --verify); nothing changed" >&2; exit 1; fi; if [ -e /Library/Audio/Plug-Ins/.Anyway.driver.old ] || [ -L /Library/Audio/Plug-Ins/.Anyway.driver.old ]; then if [ -e /Library/Audio/Plug-Ins/HAL/Anyway.driver ]; then echo "put-back refused: /Library/Audio/Plug-Ins/.Anyway.driver.old is there (left by an install or a put-back that stopped part-way) beside the driver in place; once that driver works, remove the leftover with sudo /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.old and run this again; nothing changed" >&2; else echo "put-back refused: no driver is in place and /Library/Audio/Plug-Ins/.Anyway.driver.old is there (left by an install or a put-back that stopped between its renames); to put that one back: sudo /bin/mv /Library/Audio/Plug-Ins/.Anyway.driver.old /Library/Audio/Plug-Ins/HAL/Anyway.driver && sudo /usr/bin/killall coreaudiod; or remove it with sudo /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.old and run this again" >&2; fi; exit 1; fi; if ! { /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.putback && /bin/cp -RX /Library/Audio/Plug-Ins/Anyway.driver.previous /Library/Audio/Plug-Ins/.Anyway.driver.putback && /usr/sbin/chown -R root:wheel /Library/Audio/Plug-Ins/.Anyway.driver.putback && /bin/chmod -R -N /Library/Audio/Plug-Ins/.Anyway.driver.putback && /bin/chmod -R go-w,a-st /Library/Audio/Plug-Ins/.Anyway.driver.putback; }; then echo "put-back failed: could not copy /Library/Audio/Plug-Ins/Anyway.driver.previous to /Library/Audio/Plug-Ins/.Anyway.driver.putback and clean it; the installed driver is untouched; run this again, or remove the half-made copy with sudo /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.putback" >&2; exit 1; fi; PB_BAD="$(/usr/bin/find /Library/Audio/Plug-Ins/.Anyway.driver.putback \( -acl -o -perm -4000 -o -perm -2000 -o -perm -1000 -o -perm -0020 -o -perm -0002 -o ! -user 0 \) -print)" || PB_BAD=unreadable; if [ -n "$PB_BAD" ]; then echo "put-back refused: the copy /Library/Audio/Plug-Ins/.Anyway.driver.putback still has an ACL, a special mode bit, group or other write or another owner than root ($PB_BAD); the installed driver is untouched" >&2; exit 1; fi; trap "" INT TERM HUP PIPE; if [ -e /Library/Audio/Plug-Ins/HAL/Anyway.driver ] && ! /bin/mv /Library/Audio/Plug-Ins/HAL/Anyway.driver /Library/Audio/Plug-Ins/.Anyway.driver.old; then echo "put-back failed: could not rename /Library/Audio/Plug-Ins/HAL/Anyway.driver aside; it is untouched" >&2; exit 1; fi; if ! /bin/mv /Library/Audio/Plug-Ins/.Anyway.driver.putback /Library/Audio/Plug-Ins/HAL/Anyway.driver; then if [ -e /Library/Audio/Plug-Ins/.Anyway.driver.old ] && /bin/mv /Library/Audio/Plug-Ins/.Anyway.driver.old /Library/Audio/Plug-Ins/HAL/Anyway.driver; then echo "put-back failed: could not rename /Library/Audio/Plug-Ins/.Anyway.driver.putback into place; the driver it was to replace is back in place" >&2; else echo "put-back failed: could not rename /Library/Audio/Plug-Ins/.Anyway.driver.putback into place, and no driver is in place; the driver it was to replace, if there was one, is /Library/Audio/Plug-Ins/.Anyway.driver.old: put it back with sudo /bin/mv /Library/Audio/Plug-Ins/.Anyway.driver.old /Library/Audio/Plug-Ins/HAL/Anyway.driver" >&2; fi; exit 1; fi; /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.old || echo "put-back: the saved copy is in place as /Library/Audio/Plug-Ins/HAL/Anyway.driver, but /Library/Audio/Plug-Ins/.Anyway.driver.old (the driver it replaced) could not be removed; remove it with sudo /bin/rm -rf /Library/Audio/Plug-Ins/.Anyway.driver.old" >&2; /usr/bin/killall coreaudiod || echo "put-back: the saved copy is in place as /Library/Audio/Plug-Ins/HAL/Anyway.driver, but Core Audio was not restarted; run sudo /usr/bin/killall coreaudiod" >&2; echo "put-back: /Library/Audio/Plug-Ins/Anyway.driver.previous is in place as /Library/Audio/Plug-Ins/HAL/Anyway.driver" || true'

It checks first that the saved copy is a whole bundle: a folder, not a
symbolic link, holding `Contents/Info.plist`, the binary and
`Contents/_CodeSignature/CodeResources`, and passing `codesign --verify`;
and that no `.Anyway.driver.old` is there (if one is, it says whether a
driver is in place and gives the command for each case). It then copies the
saved copy to `/Library/Audio/Plug-Ins/.Anyway.driver.putback` (with
`cp -RX`, owned by root, cleared of ACLs and of special and group or other
write bits) and checks that nothing in it has an ACL, a special mode bit,
group or other write or another owner than root, and only then, ignoring
Ctrl-C and a lost terminal from here on so that neither can stop it between
the two renames, renames the
installed driver aside to `.Anyway.driver.old`, the copy into place,
removes the one set aside and restarts Core Audio. Every refusal and every
failure prints what it found and what to run: a copy that fails leaves the
installed driver where it is; a stop between the two renames leaves it
whole as `.Anyway.driver.old`, and running the command again then says
so and prints the command that puts it back; a set-aside driver that cannot
be removed, or a restart that fails, is reported with the command to run.

Why there: Core Audio loads drivers from the bundles in
`/Library/Audio/Plug-Ins/HAL`; the folder above it is root-owned like HAL, on the
same disk (so a copy is renamed into place in one step), and the saved
copy's name does not end in `.driver`. A name inside HAL that does not end
in `.driver` might still be looked at, and a folder under `/var/db` would be
hard to find. That Core Audio looks nowhere but HAL is from where drivers are
meant to go, not checked on this Mac. The new copy and the old driver are
staged beside it for the same reasons. `uninstall.sh` leaves the saved copy
alone and says so.

A later install of a different build replaces that saved copy, so before
installing a new build keep a copy of your own as well (no sudo needed),
and note its binary's SHA-256. If `~/Anyway.driver.before` already
exists, move it away first: `cp -R` would otherwise put the new copy inside
it.

    cp -R /Library/Audio/Plug-Ins/HAL/Anyway.driver ~/Anyway.driver.before
    shasum -a 256 ~/Anyway.driver.before/Contents/MacOS/Anyway

To go back to that copy, from `macos-driver/`: first check that
`shasum -a 256 ~/Anyway.driver.before/Contents/MacOS/Anyway` still gives
the value you noted (the copy is in your home folder, where any program you
run could change it), then:

    sudo "$PWD/uninstall.sh"
    sudo cp -R ~/Anyway.driver.before /Library/Audio/Plug-Ins/HAL/Anyway.driver
    sudo chown -R root:wheel /Library/Audio/Plug-Ins/HAL/Anyway.driver
    sudo killall coreaudiod

After either way back (the saved copy or your own), check that
`ps -axo pid,lstart,command | grep '[C]ore Audio Driver (Anyway.driver)'`
shows exactly one process, with a new start time, and that
`target/release/anyway-card status` says "plug-in says: ready". If
`killall coreaudiod` leaves the old helper running (the same pid and start
time), run `sudo killall -9 coreaudiod`.

A bad plug-in takes down only its own helper process ("Core Audio Driver
(Anyway.driver)"), not Core Audio or the Mac's other devices.
`uninstall.sh` needs no build, and the restart of Core Audio it makes brings
the Mac's other sound back without the card.

**What install.sh checks.** Before the root check, and before anything is
touched, it refuses unless `build/Anyway.driver` is a folder (not a
symbolic link) holding no symbolic link, its binary
`Contents/MacOS/Anyway` is a regular file, `/usr/bin/codesign --verify`
passes on the bundle and the check of `build.sh --check` passes on the
binary (`install.sh` holds the same text as `build.sh` for it, between the
"shared check" lines, so that root runs no other script;
`tests/install_sandbox.sh` fails if the two copies differ), and the bundle
holds nothing but folders and regular files; then it prints the binary's
SHA-256 and keeps the SHA-256 of the whole bundle (every folder's path,
every file's path and contents). When it runs as root through `sudo`,
these reads are made as the user who ran `sudo` (`SUDO_UID`, through
`/usr/bin/sudo -u`, which runs `install.sh --early-checks`), so that root
reads nothing in your folder before its own copy but `install.sh` itself; in a root shell with no
`SUDO_UID` they are made as root. As root it also refuses unless
`install.sh`, its folder, the `build` folder and the bundle are owned by the
user who ran `sudo` (in a root shell: by the owner of the script's folder)
or by root, cannot be written by group or other, have no access list and
are not symbolic links; unless nothing inside the bundle has an access
list, group or other write or another owner; and unless every folder above
them, up to `/`, is owned by that user or by root and is either not writable
by group or other or sticky.
Otherwise another user could change or swap what gets installed between
those checks and root's copy. (It reads the owner, mode and access list as
macOS reports them: keep the checkout on an ordinary volume, not one
mounted to ignore ownership.) As root it refuses if any path below, or
`/Library/Audio/Plug-Ins` itself, is a symbolic link; if `/Library/Audio/Plug-Ins`
or its `HAL` folder is not owned by root, is writable by group or other, or
has an access list (an ACL, which can let other users add or remove what
is in it whatever the mode bits say; it prints the owner and mode found, or
says to look at the list with `ls -led`: another user could otherwise swap
the checked copy before it is renamed in); or if a `.Anyway.driver.old` or a
`/Library/Audio/Plug-Ins/.Anyway.driver.previous.old` exists (an install
stopped part-way: it says whether the driver, or the saved copy, is in
place and gives the one command for each case). The bundle is then copied into
the root-owned staging name with `cp -RX` (which carries no extended
attribute), owned by root, cleared of ACLs (`chmod -R -N`), of setuid,
setgid and sticky bits and of group and other write, and every check that
matters is made again on those bytes, which are the ones installed: the
same SHA-256 of the whole tree (so no file added, removed or changed, and
no symbolic link); nothing with an ACL, a special mode bit, group or other
write, or another owner than root (found with `find -acl`, `find -perm`
and `find -user`), any of which would let another user change the
installed files. Extended attributes are removed as
far as possible (`xattr -rc`); one still there, such as one macOS adds and
will not let root remove, does not let another user change a file, so it
is named in one `note:` line and the install goes on; `codesign --verify`; and the check of the
binary. The saved copy is made and checked the same way. What no script can close: `install.sh` is in a folder
you can write, and root runs whatever is there; run it only from a
checkout you trust.

**Every path the scripts can remove or write**, all fixed:

| Path | install.sh | uninstall.sh |
|---|---|---|
| `/Library/Audio/Plug-Ins/HAL` | made if missing | refuses if a symbolic link |
| `/Library/Audio/Plug-Ins/HAL/Anyway.driver` | replaced (renamed aside, then the new one renamed in) | removed |
| `/Library/Audio/Plug-Ins/HAL/ParadisoSpike.driver` | removed (the trial's plug-in) | |
| `/Library/Audio/Plug-Ins/HAL/Paradiso.driver` | the first generation, before the rename to Anyway Card: removed once the new driver is in place (with `.Paradiso.driver.new` in HAL and in Plug-Ins); a leftover `.Paradiso.driver.old` makes the install refuse | removed (with the same staging names) |
| `/Library/Audio/Plug-Ins/Paradiso.driver.previous`, `Paradiso.driver.put-back.sh` | the first generation's saved copy and put-back file: never touched | left alone, and said |
| `/Library/Audio/Plug-Ins/HAL/.Anyway.driver.new` | removed (the staging name of earlier versions) | removed |
| `/Library/Audio/Plug-Ins/HAL/.Anyway.driver.old` | refuses if it exists (an earlier version's) | removed |
| `/Library/Audio/Plug-Ins/.Anyway.driver.new` | the new copy while it is checked; removed or renamed in | removed |
| `/Library/Audio/Plug-Ins/.Anyway.driver.old` | the old driver between the two renames; removed after | removed |
| `/Library/Audio/Plug-Ins/Anyway.driver.previous` | the saved copy, replaced (not when the build is the same) | left alone |
| `/Library/Audio/Plug-Ins/.Anyway.driver.previous.new` | the saved copy while it is made | removed |
| `/Library/Audio/Plug-Ins/.Anyway.driver.previous.old` | the copy it replaces, between the two renames and until the new driver is in place; refuses if it exists | left alone, and says what to do with it |
| `/Library/Audio/Plug-Ins/.Anyway.driver.putback` | written only by the put-back command (the saved copy, before it is renamed into HAL) | removed |
| `/Library/Audio/Plug-Ins/Anyway.driver.put-back.sh` | the put-back command as a file, written whenever a saved copy is there at the end and removed when none is; refuses if a symbolic link | left alone; says how to run it, or, with no saved copy left, how to remove it |
| `/Library/Audio/Plug-Ins/.Anyway.driver.put-back.sh.new` | that file while it is made; refuses if a symbolic link | removed |

`build.sh`, run as the user, removes and remakes `macos-driver/build` and
writes `macos-driver/target/bundle`; on a refusal it removes
`build/Anyway.driver`. All three scripts set `CDPATH=` so that a relative
call finds their own folder.

**A failure part-way** leaves the old driver or the new one installed.
From the first change on, a trap on a failed command, INT, TERM, HUP or
PIPE (its output going to a program that has gone) acts on the stage the
script had reached; it ignores those signals from its first line, so a
second Ctrl-C cannot stop it part-way. Before the new driver is in place it
removes the half-made new copy, renames the old driver back if it had been
renamed aside, and puts the saved copy back as it was (renaming the
earlier one back in and removing the one being made), so a failed or
stopped install leaves both the installed driver and the saved copy as
they were. Once the new driver is in place it says so, removes what is
left over (`.Anyway.driver.old`, `.Anyway.driver.previous.old`) and
prints the command that restarts Core Audio, which it has not done. Only
if the script is killed with SIGKILL between the two renames of the swap,
or the renaming back fails, is HAL left without `Anyway.driver`: the old
driver is then whole as
`/Library/Audio/Plug-Ins/.Anyway.driver.old` (and as the saved copy, unless it was the same
build as the new one), and the next run of `install.sh` refuses and prints
the command that renames it back. SIGKILL between the two renames of the
save likewise leaves the earlier saved copy whole as
`.Anyway.driver.previous.old`, and the next run refuses and prints the
command for it. After the new driver is in place, a failed removal of the
old one or a failed restart of Core Audio is reported with what to run,
and the script carries on.

`tests/install_sandbox.sh` checks this logic by hand, against fake bundles
in a folder it makes, through `install.sh --sandbox DIR` (a test seam that
refuses root and any folder under `/Library`, and skips the root check,
`chown` and the restart of Core Audio; see the top of `install.sh`).

### To measure after the install

In this order, with no program using the card unless said. Commands run
from `macos-driver/`. Build the tools first: `cargo build --release -p
anyway-card-tool` and `cargo build --release -p anyway-card --example
bench` there (`target/release/anyway-card`, `target/release/examples/bench`),
and `cargo build --release -p anyway-cli` at the repository root for
`anyway card`.

0. **Stop, save and confirm.** Stop `anyway card` and the bench, and
   quit audio programs (a DAW; Dante Controller can stay open). Keep your
   own copy of the installed driver (above; `install.sh` also saves one).
   Confirm that `shasum -a 256 build/Anyway.driver/Contents/MacOS/Anyway`
   gives the value recorded above (`install.sh` prints the same before it
   copies). Note, as the baseline for step 3, the output of
   `ps -axo pid,lstart,command | grep '[C]ore Audio Driver (Anyway.driver)'`
   and the listings of `/Library/Logs/DiagnosticReports` and
   `~/Library/Logs/DiagnosticReports`.
1. **A status watch before installing**, kept running through the install
   and for at least 10 s after it, written outside the repository:
   `while :; do date +%T; target/release/anyway-card status; sleep 0.5; done > "$TMPDIR/status-watch.txt"`.
   The install restarts Core Audio, and for a moment the old and the new
   helper can both be up on the one shared memory: the memory must be set up
   afresh once (heads back to 0, generation 2) and `frame now` then move on
   steadily from the new plug-in's start, never jumping back and forth (two
   writers).
2. **Install:** `sudo "$PWD/install.sh"`. Read what it says it will do with
   the saved copy during its 10 s pause.
3. **Smoke check, straight after:** exactly one "Core Audio Driver
   (Anyway.driver)" process, with a new pid and start time against the
   step-0 baseline
   (`ps -axo pid,lstart,command | grep '[C]ore Audio Driver (Anyway.driver)'`);
   `anyway-card status` says "plug-in says: ready", with no "the clock
   moves only during IO"; no "Core Audio Driver" crash report beyond the
   step-0 listings in
   `/Library/Logs/DiagnosticReports` or `~/Library/Logs/DiagnosticReports`;
   ordinary system sound plays. If any of these fails, go back (above).
4. **Lock time of `anyway card` with no program open:** start it as in
   "Loops on one Mac" (domain 100, this Mac the clock, and domain 0 on the
   AVIO's clock) and time from the start to the first status line that is
   no longer "settling". Expected: a few seconds after PTP locks, and never
   "waiting for a program to use the card".
5. **The +500 ppm ramp with no program open:** `anyway-card clock 500`,
   `anyway-card status` every 0.3 s, no bench: +20 ppm each 0.34 s to
   +500.0 in about 8.5 s, and after SIGINT down 20 a period to exactly 0.0,
   never below; `frame now` advancing throughout.
6. **A loop exact from the first callback:** with `anyway card --send
   "NAME@R" --receive "NAME@R'"` already locked, start `bench loop --steps24
   --seconds 60`. Expected: zero frames only for the first round trip (480
   card frames plus the bench's own buffer each way), then every frame
   exact, against the 1,504 to 322,176 zero frames before the lock in "Loops
   on one Mac".
7. **Idle CPU of the driver helper:** with no program and no owner,
   `ps -o time=` of "Core Audio Driver (Anyway.driver)" over 60 s (as in
   the channel-count table above). Expected: indistinguishable from 0 %.
   Also check `anyway-card status` shows `frame now` moving and the rate
   at +0.0.
8. **The idle wake cost:** the helper's wakeups with no program, from
   `top -stats pid,command,cpu,idlew -l 3` (or Activity Monitor's "Idle
   Wake Ups"): expected about 12 a second more than the old build (one
   every 85 ms), and no other change.
9. **Repeated starts of a program under CPU load:** with the Mac loaded (a
   build running), start and stop the bench on the card twenty times, and
   watch `log stream --predicate 'subsystem == "com.apple.audio"'` (and the
   bench's own output) for overload or "skipping cycle" messages and for a
   jump in the zero timestamps at each start.
10. **Sleep and wake:** with no program, `anyway-card status` every 0.5 s
    through a sleep and a wake of the Mac: afterwards `frame now` moves on
    steadily (no jump back, no stall).
11. **A channel change with no program open:** `anyway-card channels 2 2`,
    then `channels 16 16`, with `anyway-card status` every 0.5 s: the new
    counts and generation show, and `frame now` carries on moving.
12. **Bit-exact at 2, 64 and 256 channels again:** `anyway-card loop` with
    `bench loop --seconds 20` at each count, as in "Channel counts".
13. **On battery or in Low Power Mode:** the ticker is an ordinary-priority
    thread and its wakes may be coalesced, so watch the card time's age with
    no program open. `anyway-card status` does not print that age; a
    `anyway card` left running prints "waiting for a program to use the
    card" if the card time is more than 1 s old, and in a status watch (as
    in step 1) `frame now` should advance 48,000 a second by the `date`
    stamps, with no stall.

### Measured after the install (2026-12-13)

The build above (binary SHA-256 ending `a94e`, as `install.sh` printed)
was installed on 2026-12-13 at 09:50, the Mac on mains power, the wired
network unplugged (Wi-Fi only). Steps 3 to 9, 11 and 12 of the list above
were run, about three to ten minutes after the install; the bench was the
only program on the card.

- **Smoke check:** one "Core Audio Driver (Anyway.driver)" process,
  started at the install; `status` said "plug-in says: ready" with no "the
  clock moves only during IO"; no new crash report; the counts (16 and 16)
  survived. The step-0 baseline and the status watch through the install
  (steps 0 and 1) were not taken, so the hand-over between the old and the
  new helper was not observed.
- **The clock moves with no program:** `frame now` advanced in every
  status sample with no owner and no program, at +0.0 ppm.
- **Lock with no program open (step 4, domain 100, this Mac the clock, over
  Wi-Fi):** `card --grandmaster --domain 100 --priority1 1 --send
  "Anyway Loop@1-2" --receive "Anyway Loop@1-2"` printed "PTP
  grandmaster (this machine)" 3.1 s after its start, one "settling on PTP"
  line at 4.1 s and the locked line at 5.1 s, with no program using the
  card and never "waiting for a program to use the card". Input frames
  missing stayed 0 for the whole run (it grew to 1,464,792 while settling
  on the 2026-12-12 plug-in), and 2,003 packets were sent before the lock.
  Domain 0 on the AVIO's clock is not yet measured on this build.
- **A loop exact from the first callback (step 6):** `bench loop --steps24
  --play 1-2 --expect 1-2 --seconds 60`, started 15 s after the command:
  2,879,008 frames exact, 1,504 zero, 0 wrong, 0 stray, round trip 480,
  longest gap 11.01 ms, 85 status lines all "resyncs 0", lost 0, late 0.
  The 1,504 zero frames are the first round trip alone (480 + 512 + 512);
  the same run on the old plug-in had 87,001.
- **The +500 ppm ramp with no program (step 5):** `clock 500` with
  `status` every 0.4 s and no bench: +20.0 ppm 0.4 s after the owner
  appeared, then 20 ppm a period (40 where a sample spanned two) to +499.2
  and +500.0 at 8.5 s, +500.0 in every sample after; after SIGINT down 20
  ppm a period to +0.0 in 8.5 s and +0.0 in every one of the 37 samples
  after, never below. `frame now` advanced throughout.
- **Idle cost (steps 7 and 8):** over 45 s with no owner and no program the
  helper used 0.02 s of CPU (`ps -o time=`: 0:00.26 to 0:00.28; 0.0 % in
  `top`). `top`'s idle-wake column for the helper rose by 42 in those
  45 s, about one a second and not the twelve a second the ticker's 85 ms
  period would give; why that column counts fewer is not known, and no
  figure from the old build was taken to compare.
- **A channel change with no program (step 11):** `channels 2 2` then
  `channels 16 16`, `status` every 0.6 s: the new counts showed in the
  next sample each time (generation 2 to 4 to 6) and `frame now` carried
  on at 48,000 a second across both, with no jump back.
- **Bit-exact at 2, 64 and 256 channels (step 12):** `anyway-card loop`
  with `bench loop --seconds 20`:

  | Channels | Frames exact | Wrong | Zero (at the start) | Round trip | Longest gap |
  |---|---|---|---|---|---|
  | 2 | 959,808 | 0 | 1,216 | 192 | 12.32 ms |
  | 64 | 958,784 | 0 | 1,216 | 192 | 10.94 ms |
  | 256 | 958,784 | 0 | 1,216 | 192 | 11.04 ms |

- **Twenty starts under load (step 9):** with four busy loops running
  (load average 6.8) and `anyway-card loop` owning the card, `bench loop
  --seconds 3` twenty times: every run 0 wrong, 1,216 zero (the first round
  trip), round trip 192, longest gap 10.70 to 10.78 ms, rate within
  +0.04 ppm. Core Audio's log for those 65 s had no overload or
  skipped-cycle message, and each stop read "stopping with error 0".

- **Sleep and wake with no program (step 10):** `status` every 0.6 s, on
  mains power. A lid close of 15 s (asleep under a second, then a dark
  wake) and a real sleep of 88 s: no jump back, no stall after the wake,
  +0.0 ppm and "ready" throughout, the same helper process. `frame now`
  moved 33,511 frames across the 88 s: the clock follows the Mac's running
  clock, which stops in sleep. Not tried: sleep while `anyway card` owns
  the card on a network clock, where the card wakes behind the network.
- **Low Power Mode (step 13), on mains power:** with no program `frame
  now` advanced 48,000 a second over 25 s with no stall. The domain 100
  loop of step 6 again: locked 5.1 s after the start, never "waiting for a
  program to use the card", 30 s of `bench loop --steps24`: 1,439,776
  exact, 1,504 zero, 0 wrong, 0 stray, round trip 480, resyncs 0.

- **Domain 0, the AVIO's clock over the wire, on battery (steps 4, 6 and
  13), measured later that day:** `card --send "Anyway Loop@1-2" --receive
  "Anyway Loop@1-2"` with no program open printed "PTP locked" 2.1 s after
  its start, nine "settling on PTP" lines, and the locked line at 12.1 s
  (the lock's drift estimate moved from 0 to -15 ppm in those seconds;
  jitter 27 to 54 µs), never "waiting for a program to use the card".
  `bench loop --steps24 --play 1-2 --expect 1-2 --seconds 60`, started 20 s
  after the command: 2,879,520 frames exact, 1,504 zero (the first round
  trip alone; 322,176 on the old plug-in), 0 wrong, 0 stray, round trip 480,
  longest gap 11.02 ms, 95 status lines all "resyncs 0", lost 0, late 0,
  input frames missing 0. The Mac was on battery (90 %). The command was
  the build of branch `card-bridge` after its second commit (the same
  real-time code, moved into a library).

Not yet measured on this build: sleep with the command running, and a long
run.

**From now on, at every install and every uninstall:** check that exactly
one "Core Audio Driver (Anyway.driver)" process runs afterwards (none
after an uninstall), with a new pid. With the idle ticker, a helper that
survived would be a second writer of the card time.

## The bridge library (2026-12-13)

**What moved.** The bridge between the card and the network left the
`anyway card` command and became a library, `crates/anyway-card-bridge`
(`anyway_card_bridge::Bridge`; on the Mac `MacBridge`). It holds the real-time thread (one
pass a millisecond: the line that keeps the network's media clock a whole
number of frames from the card's frame count, the card's inputs written, its
outputs read, the sends cut), the main thread (each receive looked after, the
clock decisions, the late PTP takeover, the card attached again after a
change) and the rules behind them. The real-time path was moved, not
rewritten. The command keeps what is its own: the mapping, the card's size and
names, the browser that finds the streams, the words and the status line.

**The interface a host uses.**

- The card comes through a trait, `CardHost` (owning it, its size and
  names, its heartbeat, and handing its real-time side, a `CardIo`, to the
  engine at start), so that another system's card (PipeWire on Linux) runs
  on the same `Bridge<H: CardHost>`. The Mac's card is `MacCard`, and a
  Mac host writes no generic: `MacBridge` is `Bridge<MacCard>` and
  `MacOwned` is `Owned<MacCard>`. Once started, the bridge's main thread
  holds the `MacCard` (resizes and renames go through it, to Core Audio)
  and the real-time thread the card itself; on stop the sends are withdrawn
  and the card released by the real-time side, then the `MacCard` goes.
  The most channels a side (256 on the Mac) is the card's
  (`most_channels`): a size past it is refused (`TooManyChannels`) before
  the card is asked.
- `MacBridge::own()` owns the card; the `MacOwned` it gives can be sized
  (`set_channels`) and named before the bridge starts, and `beat()` keeps
  its claim up through a pause.
- `Owned::start(config)` (or `start_watching(config, watch)`, which can give
  up the wait for a PTP lock) starts the bridge. The config names the
  interface, the PTP domain, the clock policy (`Ptp`, `PtpOrStream`,
  `PtpOrMac`, `Mac`, `StreamClock`) and the room for feeds and sends.
- `add_feed(FeedSpec)` puts a stream on chosen inputs, given its
  description at once or later (`describe_feed`, `remember_description`);
  `remove_feed` takes it off. `add_send(SendSpec)` sends chosen card
  outputs, in any order, as a stream; `remove_send` withdraws it. A card too
  small for what is added grows first. A send is checked before the card
  grows for it: its outputs, its name (not empty, at most 255 bytes, no
  control characters), port (not 0), session id (1 to 2^32 - 1) and
  destination (multicast), and that it is not the same stream as a send the
  bridge has (the same name, group and port, or session id, as asked or by
  default); `SendSpec::check` and `FeedSpec::check` make the checks that
  need no bridge, so a host can refuse a bad mapping before it owns the
  card. The card never shrinks by itself: a send whose open fails after
  the card grew for it leaves the card grown, and with those checks made
  first only the network or a PTP lock lost meanwhile can refuse such an
  open. A removed send's stream is free again at once, but a send of the
  same stream is not opened until the removed one's withdrawal has gone
  out (its state's error says it waits), so receivers do not take that
  withdrawal for the new stream's.
- `set_channels` and `set_names` on a running bridge are carried out by
  its main thread, one request after another with the adds, so a resize
  cannot slip between an add's check and its grow.
- `state()` is the bridge now (`BridgeState`: the clock, resyncs, each
  feed's packets, lost, late or why it is silent, each send's packets);
  `events()` is what happened since last asked, in order.
- `stop()` withdraws the sends, leaves the streams and releases the card.

**The command's loops, unchanged.** `anyway card` now runs on the
library. Its two loops on one Mac over Wi-Fi, on domain 100 with this Mac as
the grandmaster (each 85 s, the bench 60 s from 15 s in), read the same as
before the move, frame for frame:

| Run | Exact | Zero | Wrong | Stray | Round trip |
|---|---|---|---|---|---|
| 2 channels, `"Anyway Loop@1-2"` both ways | 2,879,520 | 1,504 | 0 | 0 | 480 |
| Send A from outputs 1-2, B from 3-4; receive A on 9-10, B on 13-14 | 2,878,496 | 1,504 | 0 | 0 | 480 and 480 |

Resyncs 0, lost 0 and late 0 on every status line; each run ended
"Stopped: sends withdrawn, streams left, card released." with exit 0.

**How the command differs from before the move** (each small):

- "Sizing the card to ..." is printed just before the resize is asked, not
  just after.
- A send waiting to reopen after a takeover reads 0 packets and no "sent
  without the card's audio" count for those few seconds.
- Sends that fail to reopen are told one by one, and those that opened stay
  up; before, all or none.
- The status line's counts and the PTP line at the start can be up to 50 ms
  old; the settle timer is read every 50 ms, the refused real-time note once
  a second.
- A stream the browser finds can be joined up to 50 ms later.
- A card owned by Anyway Route (the Cielo engine before the rename) adds "It is the Anyway Route engine: stop the
  Anyway Stream service first."
- Without `--grandmaster` the PTP service gets priority1 255 (no effect: it
  cannot be master).
- Under the default policy with no sends, a PTP service that cannot start is
  reported after the bridge has briefly started.

**Adding and removing while audio runs.** The example
`crates/anyway-card-bridge/examples/live_patch.rs`:

    cargo build --release -p anyway-card-bridge --example live_patch
    target/release/examples/live_patch --interface <Wi-Fi address> --domain 100 --seconds 85 --grow-at 72

It owns the card, starts a `MacBridge` (`PtpOrMac`, this Mac as grandmaster
with priority1 1), adds send A from outputs 1-2 and feed A, A's own stream,
onto inputs 1-2. At 15, 30 and 45 s it adds send B (outputs 3-4) and feed B
(B's stream onto inputs 3-4), removes feed B 5 s later and send B 5 s after
that; at 60 s it adds send D of outputs 2 and 1 (a swapped pair, fed nowhere)
and removes it at 65 s; at `--grow-at` it adds send C from outputs 9-10.
Each action is printed with the time, and a plain status line once a second.

Run on Wi-Fi, domain 100, the card at 4 in, 4 out, with
`bench loop --steps24 --play 1-4 --expect 1-2:1-2 --seconds 60` started
10 s in. The first run found a hole at every send added (below); this is
the run after the fix:

- PTP took the card from this Mac's clock 6 s in (one resync, before the
  bench); feed A was given A's new description and received from 6.1 s.
  From then to the grow, resyncs stayed 1 and feed A read lost 0, late 0.
- The bench: `frames exact 2166172 zero 1504 wrong 713348 (stray 713348),
  round trip 480`, owner input lead at least 89 frames, card input frames
  missing 0 at the end. The 1,504 zero frames are all before the first lock,
  as in every run; after it there was none. Every wrong frame was a stray
  one, and all of them fall between an "added feed B" line and the next
  "removed feed B" (B's own audio arriving on inputs 3-4, which the bench
  was not told of); outside those three 5 s spans there were 0 wrong. Adding
  and removing send B three times, feed B three times and send D once did
  not disturb inputs 1-2.
- Send D sent 4,981 packets in its 5 s (from outputs 2 and 1, in that
  order).

**Fixed: a send added made a 3 ms hole.** In the first run each of the
four sends added while the bench ran (B three times, D once) cost the
card's input about 155 frames ("input frames missing" 0, 156, 310, 465,
621; 621 zero frames on inputs 1-2 after the lock; once the owner's lead
read -26 frames). The cause: the real-time loop sends what is due and then
ticks the card, the first send of a pass waiting for its packet's time. A
send's first packet is the one from the packet boundary after the moment it
is first asked for, sent when that packet's last frame is due. Handed to
the loop just after a tick at T, the running send waited to T+1 ms, and the
new one was then asked for its first packet, due at T+3 ms: the next tick
came 3 ms (144 frames, the card's whole input lead) after the last, plus
the new send's first announcement and the pass's own work, about 3.2 ms in
all. A pass that finds the card past what it had written begins again a
lead ahead, so the whole stall, about 155 frames, was never written (the
lead of -26: the card 170 frames, 3.5 ms, past the owner's last write when
the bench looked). Now each send is primed on the bridge's main thread
before it is handed over: its first packet (silent) and first announcement
are sent there, so its next packet is due within a packet, by the time the
running sends' is, and the loop never waits for it. Tests with a fake card
and sends timed as the library times them show the 3 ms pass and the
144-frame hole for a send handed over unprimed, and none (every tick 1 ms
apart, every frame written once) for a primed send added, a send removed,
and the first send taking the pace from the loop's own millisecond.

**A send taken a pass late, and the primed packet's stamp.** A primed send
that the real-time thread takes a pass or more after its prime, in a slot
after a running send, would have stayed that many packets behind it (one
packet a pass each) until the library's 100 ms resync. Now a send whose
packet left a whole packet late or more sends its next ones in the same
pass, as they are already due, up to four more a pass: it is back on the
running sends' packet times within a pass or two, and no packet leaves
before its time (tests with the hand-over one, two and five passes after
the prime, in a slot above and below the running send). The primed packet
was stamped with its own frame while the packets after it carry the card's
output from 144 frames back, so the RTP timestamp stepped back 96 frames at
every send's start and reopen; it is stamped as they are now (a test on
loopback with a real session: one packet, then the next a sequence number
and 48 frames on). `live_patch` now also prints, for each send but A, how
much later than A's packet of the same RTP timestamp its packets were
heard, on sockets of its own. A third run as above: the bench exact
2,166,183, zero 1,504 (all in its first 21 ms), wrong = stray 713,337, all
within feed B's three spans, input frames missing 0, the owner's lead at
least 91 frames; B (three times), D and C read a median of +7 to +35 µs
after A in every second (a send a packet behind would read about
+1,000 µs), and no packet failed to match one of A's. The largest single
readings, up to 60 ms either way, come from the listening threads' own
scheduling.

**The card's grow.** At 72 s, after the bench had ended, with send A and
feed A running, the example added send C on outputs 9-10 to the card of 4
outputs. The card was attached again with 10 outputs 225 ms after the
request (227 ms in the first run), and `add_send` returned at 228 ms. The
card's memory, read afresh every 10 ms (146 reads, the longest gap between
them 13 ms), named this process as the owner at every read: the claim was
kept well inside the 2 s after which an owner's claim goes stale, so no
keep-alive during the grow is needed. The bridge told "card changed" then
"attached again: 4 in, 10 out"; the line settled again (resyncs 2) and was
locked about 3 s after the request; feed A read lost 0, late 0 through it,
and send C sent 4,755 packets before it was removed.

**A grow while a program plays and records.** A second, short run grew the
card the same way (10 s in) while `bench loop --steps24 --play 1-2` ran:
the bench kept its device. Core Audio announced the new stream layout, the
bench's output buffer became 10 channels, one callback came 351 ms late
and the card's sample time jumped 16,322 frames (340 ms). Inputs 1-2 read
zero for 1.7 s (the rebuild, then the line settling again on PTP) and were
exact again from then to the end, with 0 wrong. The grow took 238 ms, the
claim again kept at every read. The card was then set back to 16 in, 16
out, with no owner.

**Giving up the lock wait.** `anyway --interface <Wi-Fi address> --domain
100 card --receive "Nobody Here@1-2"` (the default policy: no
`--grandmaster`, no `--free-run`) on a domain with no master printed

    Owning the Anyway Card: 16 in, 16 out.
    PTP: waiting up to 15 s for a lock...

and, sent SIGINT 5 s after it started, exited 0.16 s later with status 0
and nothing more printed. `anyway-card status` then read owner none.

**Not yet measured with the bridge:** the hardware clock over the wire (the
AVIO's PTP clock on domain 0, 2 and 8 channels, ten minutes); sleep while it
runs; the newer plug-in build with the version property (built, not
installed: the installed plug-in reports no version).

## Known gaps

- **A program started over ssh gets silent input.** Reading the card's
  inputs is microphone access to macOS (TCC). A program started over ssh is
  attributed to `sshd`, which has no Microphone permission and cannot be
  asked: the system's log (`tccd`) showed the request as not determined, not
  allowed, and the recording read all zero (seen 2026-12-18 with the
  `bench` program). Start anything that records from the card, `bench`
  included, in Terminal at the Mac's own screen (or over Screen Sharing),
  and Allow Microphone when it asks; System Settings, Privacy & Security,
  Microphone shows the answer. Playing to the card is not affected: the
  meter read the output over ssh. Whether a Terminal run then records
  exact frames was the test set for that day; the result is not in this
  file.
- **The latency margins are constants.** The owner's input lead (144 frames)
  and output lag (48) are not settings, and `status` does not show them.
- **uninstall.sh leaves the shared memory object** `/anyway-card` until
  the Mac restarts.
- **Any header change must bump the layout version.** Before the plug-in was
  installed the header could gain fields freely; now an owner built against
  another layout must be refused, so every change to it raises
  `LAYOUT_VERSION`.
- **The one-hour run** ("One hour" under "With the anyway command") was
  on battery, with the bench as the only program and the AVIO's stream
  silent: mains power, audio on the AVIO's stream and other programs are not
  covered by it, and it was on the 2026-12-12 plug-in.
- **The clock that runs with no program is measured only so far** for
  minutes ("Measured
  after the install"), on a private PTP domain over Wi-Fi and on the AVIO's
  clock over the wire. Sleep with the command running and a long run are
  still to do on it.
- **A stream timed by its own packets goes silent when PTP takes the card**
  (it would need resampling, not built).
- **The card's memory goes to the console user's engine only** (from
  layout 3; see "Who can open the card's memory"). Before layout 3 it was
  open to every local account. Not yet checked inside Core Audio: that
  the HAL hands the plug-in the asking client's own pid, and that a second
  account is refused on a real Mac (the hand check is in
  `docs/design/card-access.md`).
- **Publishing order at the next release:** `anyway-card-layout`, then
  `anyway-card`, then the library crates, then `anyway-cli`:
  `cargo publish` of `anyway-cli` fails until `anyway-card` of the same
  version is on crates.io. Both card crates carry docs.rs metadata naming
  the macOS targets, so docs.rs can build them.

## Not tried

- Any other sample rate; two owners; a Mach service. (A clock from a real
  network: done with `anyway card`, above.)
- Programs other than the bench (GarageBand has only shown the card's
  inputs).

## For Chase to try by hand

- Sound settings: Anyway Card listed for input and output; choosing it and
  choosing something else again.
- QuickTime Player: a new audio recording from Anyway Card with
  `anyway-card tone --level -20` running (expect a clean 1 kHz at -20 dBFS).
- A DAW (Logic or Reaper): Anyway Card as input and output at 64 channels with
  `anyway-card loop`, record what it plays; change the count while it is open.
- Smaart: Anyway Card as the measurement and reference input with
  `anyway-card loop` and Smaart's generator playing to it: the transfer function
  should be flat with a fixed delay of 192 frames (4.0 ms) plus Smaart's own
  buffering.

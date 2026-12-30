# Status across Anyway Stream, Primo Mobile and Cielo

Kept by the project manager session (the Linux laptop). Every session
working on any of the three repositories reads this first and says here,
through a pull request, what it has in flight. Last updated 2026-12-22
(at main 7570a2c, after #174, for the 0.1.0-beta.9 release;
0.1.0-beta.8 was tagged and never released).

## Who owns what

| Area | Owner |
|---|---|
| `macos-driver/` in Anyway Stream (the Core Audio plug-in, its layout, card library and bench tool) | the Mac driver session |
| `crates/anyway-card-bridge` and `tools/anyway-cli/src/mac_card.rs` in Anyway Stream (proposed by the Mac driver session as #45 of the old repository, merged as #1 of the recreated one; shared, API changes written here first) | the Mac driver session |
| Everything else in Anyway Stream | the project manager session |
| Primo Mobile | the project manager session (handed over 2026-12-13) |
| Cielo | the project manager session |
| The bench (a Linux laptop and a Mac on a wired network through one managed switch, with one Dante device in AES67 mode) | one test at a time; say here before a long run |

## Rules every session follows

- Each commit is signed off (`git commit -s`), and each new source file
  starts with the AGPL-3.0-or-later licence header. CI now fails a pull request with an
  unsigned commit.
- A pull request runs fmt, clippy and the tests on Linux and on macOS.
  A change to the library is checked on both, whichever machine wrote it.
  A third job, "Windows", builds, lints and tests for Windows (the
  workspace and the loopback `test-hooks` tests); it is not yet a
  required check (#25).
- The project's own crates require each other at exact versions
  (`=0.1.0-beta.N`, `=0.1.0-alpha.N` for the sound cards). A breaking change to a library's API is written
  here before it is merged, with the crates that must follow.
- No private network details (addresses, host names, clock identities) in
  anything tracked.
- Plans and task lists that another session needs are tracked files, not
  notes on one machine.

## In flight

What git shows at `7570a2c` (main after #174, which follows
`v0.1.0-beta.7` at `1833e6d`). Open pull requests, all drafts but the
last three kinds: #93, the Windows card stage 2 and the claim/close fix,
blocked on finding the cause of a receive stall; #155, an adaptive servo
and a comparison with phc2sys; #156, the system-clock discipline from
Anyway Base; #158 and #168, the stream analyzer; #159, the Mac card's
memory for the console user's engine only; #163, PTP against other
implementations; and Dependabot's #133, #134, #136, #171 and #172. The
repository was recreated; its pull
requests are numbered from #1 again, and the numbers #38 to #46 in older
notes are those of the repository before.

Merged between `v0.1.0-beta.7` and `v0.1.0-beta.9`: #151, `anyway phc
--oscillator` and the leap-second fixes of `anyway phc sys`; #152, PTP's
peer delay mechanism and IEEE 1588's default profiles; #153, a batch of
fixes; #154, `anyway ptp sys`; and, as #170, #161 (compliance gaps and
release gates: DSCP 0 for management answers, SDPoker in CI, a stream on
two legs with packets of another size), #164 (departures stamped by the
kernel), #165 (build attestations, checked by `install.sh`), #167 (the
three shared crates come from Anyway Base) and, with no crate change,
#169 (the test jobs run on WarpBuild machines); #173, a grandmaster
allow-list for `anyway ptp sys`; #174, the arm `make_servo` needs
for `anyway-ptp-servo` 0.1.0-beta.9; #177, which test jobs run on which
machines; and, with the release's own pull request, #160 (`--conformance`
and IEEE 1588's election under `strict`; every Anyway clock's PTP
identity is new), #162 (a self-assessed statement for AES67-2023) and
#166 (`anyway link`, audio between two sites over a VPN; `receive
--stream-clock` keeps its clock when the path changes; `send --ttl`).

Merged between `v0.1.0-beta.6` and `v0.1.0-beta.7`: #128, PTP hardware
timestamps on Linux; #129, `anyway-ptp-servo`; #137, the shared
`ptp::quality` and the other audit fixes; #139, SAP hold times; #140 and
#141, PTP management follow-ups and follow-only clockClass 255; #142,
dependencies and MSRV 1.95; #143, `anyway ptp query`; #144, `anyway phc`;
#145, `Input::probe`; #147, TS-DF and the 125 µs sender timing in CI; and,
with no crate change, #146 (the network guide) and #148 (a short CI
suite on pull requests).

Merged between `v0.1.0-beta.5` and `v0.1.0-beta.6`: #112, proto without
the standard library; #113, `anyway receive` of both ST 2022-7 legs; #116,
the describe server's protocol in proto; #117, musl; #121, reserved PTP
domains and every `ts-refclk` line; #122, PTP management GET,
`--aes67-defaults` and the first leader qualifying; #123, the PTP
controls from SMPTE ER 1009; #124, the media-level `c=`; #125, iOS builds
(closes #126); and, with no crate change, #115, #118, #119, #120 and
#127.

Merged between `v0.1.0-beta.4` and `v0.1.0-beta.5`: #101, SMPTE ST
2110-30 (levels A to CX, descriptions and the ST 2059-2 follower
profile); #100, PTP 2.1 sent everywhere by default (2.0 on request; its
ten-minute receive and send runs on Linux and macOS passed with nothing
lost, CHANGELOG "Tested on hardware"); #105 and #107 (docs); #106,
Windows link kind; #108, SIGTERM and SIGHUP; #110, priority1 at run time;
#111, a lasting clock identity; #109, SDP over HTTP and RTSP.

Merged between `v0.1.0-beta.3` (#89) and `v0.1.0-beta.4`: #90 `codeql-triage`, #91 `drop-legacy`,
#92 `rename-check-names`, #94 `housekeeping`, #97 `null-sink-pace` and #95
`clock-quality`. Before that, since `v0.1.0-beta.1`: #53 to #62, #69 to #72,
the Beta 2 batch, and #73 to #89 (the batches of 2026-12-17, the licence
change, the rename and the first `anyway-*` publish).

| Repository | Branch or pull request | What | State |
|---|---|---|---|
| Anyway Stream | issue #25 | Windows support (tracking) | open; planned, not yet supported |
| Anyway Stream | issue #26 | card bridge: the first pass after a clock relock is slow with many sends | open |
| Anyway Stream | `linux-card` (local worktree) | `anyway card` on Linux | not on the remote; 2 commits (the pure parts) |
| Anyway Stream | `card-output-guard` (local worktree) | Safety: every card output clamped to the card's full scale, non-finite samples silenced, both counted; `--card-headroom` for float cards. Fixes +1.0 wrapping to full-scale negative on 24-bit integer cards (`cpal`'s conversion has no range check) | in integration PR batch-2026-12-17d (#77) |
| Anyway Stream | `card-native-rates` (local worktree) | sound cards at the stream's own rate (F-1) | not on the remote; see below |
| Anyway Stream | `more-encodings` (local worktree) | Encodings batch 1: L20 (RFC 3190, not AES67) and Anyway Stream's 32-bit float `x.anyway-F32` (first named `x.paradiso-F32`, still read) (Anyway Stream to Anyway Stream only, not AES67) in `anyway-stream-proto` (additions only), `anyway-stream` and the command | reviewed; in integration batch-2026-12-17e, after `card-output-guard` (#77). The Mac card bridge will then receive L20 and F32 through the shared `Receiver` and `pcm` (the Mac session has been told) |
| Cielo | unknown | | not read from this repository |
| Primo Mobile | unknown | | not read from this repository |

Published: `0.1.0-beta.1` on 2026-12-16 (`anyway-stream`, `anyway-stream-audio`,
`anyway-cli`, `anyway-card-bridge`, `anyway-stream-proto`,
`anyway-dns`), with the sound cards' crates at `anyway-card`
0.1.0-alpha.5 and `anyway-card-layout` 0.1.0-alpha.4. Tags `v0.1.0-beta.1`,
`paradiso-dns-v0.1.0-beta.1`, `paradiso-proto-v0.1.0-beta.1`,
`paradiso-card-v0.1.0-alpha.5` and `paradiso-card-layout-v0.1.0-alpha.4`.
`0.1.0-beta.2` was released on 2026-12-17 under the old names (CHANGELOG).
`0.1.0-beta.3` (2026-12-18) was the first publish under the `anyway-*`
names, under AGPL-3.0-or-later: `anyway-stream`, `anyway-stream-audio`,
`anyway-card-bridge`, `anyway-cli` and `anyway-stream-proto` at 0.1.0-beta.3,
`anyway-dns` 0.1.0-beta.2, `anyway-card-layout` 0.1.0-alpha.5 and
`anyway-card` 0.1.0-alpha.6; tag `v0.1.0-beta.3` is on origin.
`0.1.0-beta.4` was published on 2026-12-19 from `270d641`, with tag `v0.1.0-beta.4` and
binaries on its release page: `anyway-stream`,
`anyway-stream-audio`, `anyway-card-bridge`, `anyway-cli` and
`anyway-stream-proto` move to 0.1.0-beta.4; `anyway-dns` stays 0.1.0-beta.2
and the Mac card crates stay as they are. Its changes: the best clock leads
(an Anyway clock serves by quality at priority1 250, and announces its
measured steadiness), a sound device with no clock of its own is held to its
rate, and `a=crypto` keys are left out of `Debug` output. `anyway doctor`
(#102, `anyway-cli` only) was merged after #99 and ships in 0.1.0-beta.4,
which was published from `main` by `publish.yml`.
`0.1.0-beta.5` (2026-12-19) moves the same five crates to 0.1.0-beta.5
(`anyway-stream-proto` with additions only); `anyway-dns` stays
0.1.0-beta.2 and the Mac card crates stay as they are. It is published
from `main` by `publish.yml` and tagged `v0.1.0-beta.5` on the commit
published. Its changes: PTP 2.1 by default, ST 2110-30, SDP over HTTP and
RTSP, priority1 at run time, a lasting clock identity, SIGTERM and SIGHUP.
`0.1.0-beta.6` (2026-12-20) moves the same five crates to 0.1.0-beta.6
(`anyway-stream-proto` with additions only) and `anyway-dns` to
0.1.0-beta.3 (iOS interface flags, no API change); the Mac card crates
stay as they are. It is published from `main` by `publish.yml` and tagged
`v0.1.0-beta.6` (and `anyway-dns-v0.1.0-beta.3`) on the commit published.
Its changes: PTP management GET, `--aes67-defaults`, the first leader
qualifying, the ER 1009 controls, both ST 2022-7 legs received, the
media-level `c=`, proto without `std`, musl and iOS builds.
`0.1.0-beta.7` (2026-12-21) moves the same five crates and
`anyway-ptp-servo` to 0.1.0-beta.7 (`anyway-stream-proto` with additions
only) and `anyway-dns` to 0.1.0-beta.4 (dependencies and MSRV only, no
source change); the Mac card crates stay as they are. It is to be
published from `main` by `publish.yml` and tagged `v0.1.0-beta.7` (and
`anyway-dns-v0.1.0-beta.4`) on the commit published. Its changes: PTP
hardware timestamps on Linux, the servos and `anyway phc`, `anyway ptp
query`, `Input::probe`, TS-DF and the 125 µs sender timing in CI, the
network guide, dependencies and MSRV 1.95.
`0.1.0-beta.8` (2026-12-22) was tagged and never released: its installer
test failed on macOS in the release run, before any file was made, and
nothing was published to crates.io. `0.1.0-beta.9` is the same release
with the release run mended.
`0.1.0-beta.9` (2026-12-22) moves `anyway-stream`, `anyway-stream-audio`,
`anyway-card-bridge` and `anyway-cli` to 0.1.0-beta.9; the Mac card
crates stay as they are. It is the first release without
`anyway-stream-proto`, `anyway-dns` and `anyway-ptp-servo`, which Anyway
Base releases on a line of its own (0.1.0-beta.9 there) and which the
crates here require by range, with `anyway-conformance` and
`anyway-link-core`. It is to be published from `main` by
`publish.yml` and tagged `v0.1.0-beta.9` on the commit published. Its
changes: `anyway link`, `--conformance`, new PTP clock identities (grandmaster
allow-lists must be made again), a self-assessed statement for
AES67-2023, `anyway ptp sys`, PTP's peer delay mechanism and the default
profiles, `anyway phc --oscillator`, departures stamped by the kernel,
ST 2022-7 with packets of another size, SDPoker in CI, and build
attestations for downloads.

## The sound cards' own track

The virtual sound cards, the macOS Core Audio card (`macos-driver/`,
`anyway card`) and the Linux PipeWire card (`send --card`,
`receive --card`, and `anyway card` on Linux when it lands), with
`anyway-card-bridge`, are on their own track, ruled by the maintainer:
they are not part of the first beta of the library and the command, and
stay alpha. Their build and use are documented as before.

## Sound cards at the stream's own rate (`card-native-rates`, F-1)

From `v0.1.0-beta.2`, not pushed. `send --input` and `send --card` take
`--rate` and `--packet-time` as a tone does (defaults 48 kHz, 1 ms);
`receive --card` runs at the stream's rate. The card bridge runs at
44.1 to 192 kHz in packets up to 1 ms (`BridgeConfig::rate`,
`packet_time_us`). Tested:

- unit tests of the rate and packet choices and of the fallback, in
  `anyway-stream` (capture), `anyway-stream-audio` (choosing an input's
  configuration), the command (PipeWire graph rate, cycle) and the
  bridge (`CardFormat`, margins, a card that refuses a rate);
- on loopback over the bridge's test card, bit for bit at 44.1, 96 and
  192 kHz both ways (`crates/anyway-card-bridge/tests/native_rates.rs`), with a 50 ms lead on the
  test card; with its own 3 ms lead, 48 kHz (the control) and 192 kHz pass
  alone and fail alike beside the other tests, so the longer lead covers
  a debug build's load, not a rate (two ignored tests keep the 3 ms runs);
- with PipeWire 1.6.12 on this machine (`default.clock.allowed-rates`
  `[ 48000 96000 ]`), four ignored tests: a 96 kHz card finds the graph
  at 96 kHz (native); a 44.1 kHz card finds it at 48 kHz and forces 261
  graph frames (seen in `pw-top`) and is handed 239.793 frames a cycle
  (so a cycle, 5 packets, sent silent about every 6.3 s, computed); a program
  recording a card at 48, 96, 44.1 and 192 kHz hears no gap after its first
  fifth of a second (with the half-cycle tap, one run of all four: no
  lone silent frame and no block in the middle; at 192 kHz the tap
  padded 3,896 frames as the converter started, before the part judged,
  and the status line's silent count includes such a start); a 44.1 kHz
  recording card
  drops 720 frames in 20 s (759 planned). A fifth, with the graph at
  44.1 kHz only (the owner's PipeWire config changed for the run and
  restored): a 48 kHz recording card hands on a whole block of silence
  about every 2.2 s, and no lone silent frame. Before the fix a recording
  card at a rate the graph did not run at was silent about half the time;
  0.1.0-beta.2's own command measured 51.5% (see
  docs/linux-sound-card.md).

Not covered: any hardware card at another rate; the Mac card, which
stays at 48 kHz (its rate is a constant, `MAC_RATE`, and the bridge asks
the card for the rate, so the Mac work is the plug-in and `MacCard`'s
`set_rate`). Breaking in `anyway-card-bridge`: `Silence::Rate` gains
`card`.

## `anyway card` on Linux

Decided 2026-12-13: Linux gets the whole command, with the same flags,
TOML file, channel names, status wording and silence reasons as macOS.

Shape: two PipeWire nodes in one process (a sink for the card's outputs,
a source for its inputs), driven by one real-time thread; at most 64
channels each way; `send --card` and `receive --card` stay until the new
command has passed the bench runs they passed, then go.

**From the Mac driver session, 2026-12-13: the second task below is
already done another way.** #45 moved the platform-neutral half of
`mac_card.rs` into the crate `anyway-card-bridge` (the engine generic
over a `CardIo` trait, the queues, the main-thread rules, the wording left
in `card_report.rs`). Please read #45's description before writing
`card_main.rs`: the proposal there is that the Linux card implements
`CardIo` for its PipeWire nodes and shares the rest, and it asks two
questions back.

**Two tasks touch files the macOS command uses, and wait for the Mac
driver session to say its work in them is merged:**

- `tools/anyway-cli/src/card_report.rs`: the status line gains a part
  that differs by system; the macOS text stays byte for byte.
- `tools/anyway-cli/src/mac_card.rs`: its platform-neutral half (the
  main loop, the queues, the mapping and send set-up) moves to a new
  `card_main.rs` so both systems run the same code. It needs one loop run
  on a Mac before release.

## The Mac as a Cielo endpoint

Design approved 2026-12-13: `docs/design/mac-endpoint-service-design.md`.
The Cielo engine becomes a login service on the Mac that owns the Anyway Stream
card; six pieces. For the project manager session: **its "Piece 2" section
is what the Mac needs from Cielo's send side** (the card as the engine's
device, the default send of outputs 1-2, the states the Mac adds), and its
"Piece 4" (resampled receives onto the card) touches `anyway-stream-audio`'s
mixer. Piece 1 is #45.

## Breaking: a send's identity and its clock (`send-identity`, P1)

For Cielo's send side. Release 0.1.0-alpha.4 of `anyway-stream`,
`anyway-stream-audio` and `anyway-cli` carries these (`anyway-stream-proto` is
unchanged and stays at 0.1.0-alpha.3):

- `SendConfig` gains `session_id: Option<u64>` and is now
  `#[non_exhaustive]`, so it can no longer be built by a struct literal
  outside `anyway-stream`. Build it with `SendConfig::new(name, channels)`
  (destination `None`, port 5004, domain 0, session id `None`: what
  callers got before), then set fields. It has no `Default`: a name and a
  channel count have no honest default. Callers that must follow:
  - `tools/anyway-cli/src/mac_card.rs` (`open_sends`, macOS only):
    done on this branch (b9f64d7, `SendConfig::new`).
  - `crates/anyway-card-bridge` on #45: its `open_send` must use
    `SendConfig::new` and pass `spec.session_id`.
  - Cielo: `crates/cielo/src/runner.rs` and
    `crates/cielo/tests/whole_engine.rs` build `SendConfig` by literal.
- `SendError` is `#[non_exhaustive]` and gains `NoLock`,
  `Domain { asked, service }`, `SessionId(u64)` and `Capture(String)`; a
  `match` over it needs a catch-all arm.
- `SendSession::open` now refuses a PTP service that is not locked
  (`NoLock`) or follows another domain than `SendConfig::domain`
  (`Domain`); see `send_session::check_clock`. Callers that wait for a
  lock first, as the command and the Mac card do, are unaffected.
- A kept session id keeps a stream's session only from the same origin
  address (the sender's interface): from another address it is a
  different session to receivers. Whether the caller should also give
  the origin address is a question for the owner.

Added, not breaking: `PtpService::domain`, `Clone for CaptureReader`,
`capture::CaptureSource` (with `take_margin_ms` and `mismatched_packets`,
which the command's status line uses, beside the brief's `take_peak` and
`correction_ppm`) and `DEFAULT_CAPTURE_DELAY_MS`, `net::LinkKind`
(`#[non_exhaustive]`) and `net::link_kind`, `anyway_stream_audio::Input` (with
`open_reporting`, whose callback gets a `DeviceError` saying fatal or
passing).

**`link_kind` on macOS was run on the bench Mac on 2026-12-13** (macOS
27.2.1, Apple silicon, at commit 8e5d5c0). With Wi-Fi and a USB Ethernet
adapter both up, the Wi-Fi interface read `Wireless`, the adapter `Wired`,
loopback `Unknown` (on Linux loopback reads `Wired`). With only Wi-Fi up it
read `Wireless` (the adapter's interface was gone from the system); with
only the adapter up it read `Wired`; with Wi-Fi switched off its interface
stays present but holds no address, so `link_kind` of the address it had is
`Absent` (reasoned from the code, not called directly).

**On 2026-12-15 an iPhone on a cable with Personal Hotspot on read
`Wired`** under that rule, and so did the second, link-local interface the
phone brings. The rule is now stricter (see `mac_link_kind` in
`crates/anyway-stream/src/net.rs`): `Wired` also needs the system to list the
interface as a hardware port of the Ethernet type, and no sign of a tether
(the expensive or constrained flag, or a port named for an iPhone or
iPad); a port the system gives no name, and a Thunderbolt port itself
(`Thunderbolt 1`), are not taken for Ethernet ports. With it, the same
day, and again on macOS 27.3: the USB adapter `Wired`, Wi-Fi `Wireless`,
loopback `Unknown`; and the iPhone on a cable with Personal Hotspot on
(Wi-Fi off, the adapter out, #51's build): the tether `Unknown` (listed
as `iPhone USB`, expensive and constrained) and its second interface
`Unknown` (no listed port). Not yet seen with the new rule: a built-in or
Thunderbolt Ethernet port, a Thunderbolt Bridge and its members (the
bench Mac has no Thunderbolt port), a VPN tunnel, a bridge, Internet
Sharing. Known gap: an Android phone tethering over USB probably reads
`Wired` (not verified). To run it again:

    cargo test -p anyway-stream --lib link_kind_of_every_interface -- --ignored --nocapture

Whether an interface has a link (`link::link_up`), 2026-12-22: on a Linux
laptop its Wi-Fi, its USB Ethernet adapter, a VPN and loopback up; in a
network namespace a veth whose far end was turned off `None`, and a dummy
turned off down; on a Windows 11 desktop its two Ethernet cards, its
Hyper-V `vEthernet` and loopback up; on a Mac its Wi-Fi (`en0`, status
0x3, media 0x80), its USB Ethernet adapter (`en3`, 0x3, 0x100036) and
loopback up, as `ifconfig` had them. Not yet seen: a cable pulled out of a
real port on any system (on the Mac: the adapter in and no cable in it),
and a Mac's bridge or tunnel. To run it:

    cargo test -p anyway-stream --lib link_up_of_every_interface -- --ignored --nocapture

## Added, not breaking: what was played (`receive-silence`)

For Cielo's dropout history, which estimates today. On the branch, for
the release after 0.1.0-alpha.4; nothing published or pinned changes:

- `PlayerStats::delivery()` counts every device frame a feed handed to
  the card once, as audio or silence, at the point it was made; the
  numbers do not depend on the block size. `PlayerStats::silence_runs()`
  gives each run of silence once it ends: `start_frame` and `frames` in
  device frames, `start_local_ns`, `media_start` (RTP timestamp),
  `late_frames` and `missing_frames` as known when it ended, a `cause`
  and an `index` with none skipped (a reader that falls more than 64
  behind is told how many it missed). `delivery().open` is the run still
  under way.
- `ReceiveSession::counts()`: `lost` without restarts or duplicates in it
  (an outage of any length is loss), `late` (kept, but after its audio
  played), `duplicates`, `old_stream` (stragglers from before a restart),
  and `ssrc_changes`, `sequence_restarts`, `timestamp_jumps`, `resets`.
  No lock.
- The recipe: count dropouts from the totals (`delivery().long_runs`,
  runs of 20 ms or more at the card's rate, start-up left out); read the
  log for when and why, polling at least every 250 ms to see every run
  under heavy loss (50% loss is about 254 runs a second); a run's
  `missing_frames` may still come, and `delivery().arrived_late_frames`
  counts those that did, so silence = never came + arrived late;
  `SenderRestart` runs are restarts, told apart on the receive side by
  `ReceiveSession::counts()`.
- Unchanged and still read by the engine: `ReceiverStats::lost` (wrong
  across a restart, as documented), `underrun_frames` (frames read early,
  not played as silence), `gaps` (runs, not time).

## Mostly additive: when the machine sleeps (`fix-sleep`)

Fix steps 1, 2, 6 and 7 of the suspend findings, for the release after
0.1.0-alpha.4. What happens now when a machine running Anyway Stream sleeps
and wakes:

- **Noticed**: `anyway_stream::sleep` reads a clock that runs through sleep
  beside the local one (Linux `CLOCK_BOOTTIME` less `CLOCK_MONOTONIC`;
  macOS `CLOCK_MONOTONIC_RAW` less `CLOCK_UPTIME_RAW`; elsewhere
  nothing). A growth of over 50 ms is a sleep (`SLEEP_THRESHOLD_NS`).
- **PTP following**: at the first pass after waking the fit is dropped and
  the leader kept; no time is given (`try_clock` gives `Some(None)`, the
  snapshot says not locked, the grandmaster is still named) until
  relocked, about a second; then `TimeStepped` by about the sleep and
  `generation` one up, always, however small the step. `PtpEvent::Resumed`
  comes first; `ClockStatus::resumes` and `StatusSnapshot::resumes` count.
- **One record of sleeps** per process (`sleep::monitor`, lock-free): the
  PTP service and every send session read it through a cursor of their
  own, so they agree on whether and how often the machine slept.
- **PTP serving**: stops at once (no Announce, Sync, Follow_Up or
  Delay_Resp with the old time) and listens 6 s as at start. A leader
  heard then (one that took over meanwhile, worse or better) is followed
  until locked; from a worse one the role is taken back carrying its time
  on, so nothing on the network steps, whatever the error in the
  kernel's measure of the sleep (simulated: 100 ms and 1 s off, no
  follower steps; the usual order of leaders at the end). Hearing none,
  it serves its own time moved on by the sleep.
- **Stale messages**: on the pass that notices a sleep, both receiving
  threads discard what is queued on their sockets unread
  (`ClockStatus::stale_discarded`).
- **Cost of a false report**: a follower relocks (about 1 s, and a send
  holds that long); a serving clock is silent for 6 s, its followers lose
  it after their receipt time-out and one that may serve takes over. It
  needs three reads each preempted for over 100 ms, or clocks that move
  apart while awake, which neither system's documentation allows.
- **Send**: checks for a sleep at the start of each packet and again
  last thing before it leaves (a sleep lands in the wait for the packet's
  time), so no packet timed before a sleep leaves after it. It holds
  until the service has acted on that sleep (`StatusSnapshot::resumes`
  reaches the record's count) and is locked again, then re-anchors.
  Nothing else ends a hold: a service locked below that count has run no
  pass since the wake and still gives the time from before the sleep. The
  two read one record, so they cannot disagree on whether there was a
  sleep; a service whose threads have died is another failure, which the
  CLI's still-waiting line shows. `held()` and `resumes()` count. Free-run moves
  its time on by the sleep. A follow-only send whose leader never comes
  back holds for good, and the CLI says so once a minute after 10 s.
- **CLI**: `anyway ptp` prints the clock's events as they happen;
  `anyway send` says when a hold begins and ends and counts holds apart
  from resyncs; `--seconds` of `discover`, `ptp`, `receive` and `send`
  count real time, sleep included. `anyway card` (macOS) still counts
  awake time.

Not done here: receive and play (`receive_session.rs`, the player) do
not act on a sleep yet (the restart work on `fix-restart` comes first);
the card bridge's free-run model is not moved on. API: additive except
that `PtpEvent::Resumed`, `ClockStatus::resumes` and
`StatusSnapshot::resumes`, `ClockStatus::stale_discarded` are new (all
`#[non_exhaustive]`), the new module `sleep` (`SleepWatch`,
`SleepMonitor`, `SleepCursor`, `monitor`, `slept_ns`, `through_sleep_ns`),
`SendSession::held`/`resumes`, and hidden test hooks
(`PtpService::fake_sleep_for_test`, `SleepMonitor::fake_sleep_for_test`,
`SendSession::set_wait_for_test`, all behind `test-hooks`). From a `PtpService`, `resumes` counts
the process's record of sleeps it has acted on. Two meanings
widen: `ClockStatus::generation` also goes up once on the first time
after a sleep, and `Sent::resynced` is also set on each call that holds.

**Unverified**: everything above on a real suspend. Linux: what the
kernel stamps and the socket backlog look like after resume, link-up and
IGMP rejoin, whether `CLOCK_BOOTTIME` is read through the vDSO here, how
exact the kernel's measure of a suspend is (it can come from the RTC, to
a second). macOS: nothing of `anyway_stream::sleep` has run on a Mac.

## Additive: the interface going away, and follow-ups (`follow-up`)

- `anyway_stream::link` (new): `interface_present`, `LinkWatch`,
  `Membership`, `LinkChange`, `is_gone`, `CHECK_NS`, and the test hook
  `set_away_for_test` behind `test-hooks`.
- `SilenceCause::InterfaceAway` (so `SilenceCause::ALL` has 9 entries:
  code that sized an array by hand at 8 must follow), `OpenSilence::away`,
  `Playout::deliver_away`, `MediaAnchor::away`, `AnchorWriter::set_away`,
  `ReceiveCounts::away`, `Receiver::note_away`,
  `ReceiveEvent::InterfaceGone` and `InterfaceBack`,
  `SendSession::interface_away`, `away_packets` and `away_times`,
  `PtpService::interface_away` and `interface_rejoins`,
  `ReceiveSession::realtime`, `SleepCursor::recording` (and the hook
  `SleepMonitor::recording_for_test`). All the types they extend are
  `non_exhaustive`.
- Behaviour: `net::local_now_ns` on Linux is `CLOCK_MONOTONIC` as read
  (was counted from first use); a receive's sleep gap ends a second
  after the sleep was noticed if none came; a sleep being recorded holds
  a send's packet and a PTP message for that call; `anyway receive`'s
  `Done:` line gives audio received and the run apart.
- Review round: gone only after two looks in a row miss the address
  (`link::CONFIRM_NS`, `MISSES_FOR_GONE`), nothing left on gone; a send
  away only after two sends in a row fail as gone; `LinkChange` is
  `non_exhaustive`; `Membership::join_failed`, `join_failure` and
  `link::join_error_text` (`ENOBUFS` named with its likely cause); the
  receive's wait for a sleep being recorded is bounded (64 yields), the
  packet then not timed.
- Needs hardware: an adapter pulled and put back on Linux and on a Mac
  (memberships dropped, the errors sends give, the address list); a cable
  pulled with the address kept is not seen as the interface going away;
  memberships a Linux socket may keep for an unplugged adapter's old
  interface index, which over many plug cycles could reach
  `igmp_max_memberships` (a join then fails with `ENOBUFS`); PTP carries
  its fit through an outage until the leader is lost (6 s).
- `anyway-bench` counts packets missed while its interface was away as
  lost (for a bench of the network that is the network's loss); its
  protocol is unchanged.

## Additive: a send opens its sockets again after its interface is back (`send-reopen`)

- `SendSession::reopen_attempts`, `reopen_failures` and
  `reopen_failure`; `PtpService::interface_resets` and
  `interface_reset_failures`; `link::RETRY_FIRST_NS` (1 s) and
  `RETRY_LONGEST_NS` (30 s). Test hooks behind `test-hooks`:
  `SendSession::keep_sockets_broken_after_away_for_test`,
  `fail_next_reopens_for_test`, `set_reopen_time_scale_for_test`,
  `PtpService::fail_next_interface_resets_for_test`,
  `set_reset_time_scale_for_test`. No signature changed.
- Behaviour: a send away looks for its address at most once a second (by
  binding a socket to it: no allocation on the sending thread), and if
  its sends on the old sockets still fail a second after the address is
  there (a fallback: a Mac's plain send recovered on its old sockets),
  opens both its sockets again through the one function that
  opened them; a send failing for a second with any error does the same.
  A try that fails, or sockets that still fail, are tried again after
  1, 2, 4 s, up to every 30 s, for ever; the send stays away until a
  packet leaves. A PTP service sets its sockets' sending interface again
  once its groups are joined again, with the same retries, and is away
  until that works. A receive's old sequence count (`ReceiverStats`)
  takes the first packet after a sleep or an away as its new reference,
  so a gap past half the sequence numbers no longer counts every packet
  after it reordered. A `SendSession` opened while
  `link::set_away_for_test` has its address away now fails with "address
  not available".
- Needs hardware: the adapter pull on a Mac, repeated (why its send
  stayed broken is not known: a socket bound to the address, or
  `IP_MULTICAST_IF` set by address, kept across the unplug is the
  guess); the errors a Mac's sends give meanwhile.

## `anyway-dns` (plan 5b: discovery)

The DNS code shared by RAVENNA discovery and AES70 discovery lives in a
new crate, `crates/anyway-dns`, with its own version line
(0.1.0-alpha.2), MSRV 1.85, `no_std` with `alloc`, no dependencies.

- `anyway_stream_proto::dns` is now `anyway_dns::wire`, re-exported: the
  same items under the same path, so nothing that uses it changes.
  `anyway-stream-proto` pins `anyway-dns` at `=0.1.0-alpha.2`.
- New at the crate's root (not breaking: nothing used it before):
  `Message`, `Question`, `Record` and `Edns`, non-exhaustive with public
  fields (made by `new`, `query`, `response` or `default`, then set field
  by field), the four sections apart, `opcode`, `rcode`, `edns` and
  `skipped`; `RecordData` with `Aaaa`, `Nsec`, binary `Txt` and
  `Other { record_type, data }`; `canonical_cmp` and `tiebreak`
  (RFC 6762 §8.2); `Error`; a `Name` of its own, one buffer, private,
  always valid, displayed with escapes. Reading is bounded:
  `MAX_MESSAGE_LEN` (65535 bytes) and `MAX_ENTRIES` (1024), so at most
  604 160 bytes plus 16 per input byte are set aside (1.65 MB for 64 KiB;
  1.26 MB the most measured); a record that cannot be read, where its
  end can be found, is skipped and counted, as is one that could not be
  written again (data of the wrong length for its type, or of a type
  that may hold compressed names and is not read here).
- `wire` (`anyway_stream_proto::dns`) is unchanged in its interface and reads
  through the root's reader. It now refuses what it used to read only
  in these ways: a compression pointer that does not lead back to an
  earlier name, or leads into the header; a name of 256 bytes; an OPT
  record outside the additional section, a second one, or one not owned
  by the root; a message past the two limits; and one whose names and
  text strings would take more than 1 MiB as `String`s (the most a
  legitimate message the tests build takes is 0.65 MB). It leaves out
  records it used to keep: a PTR or SRV whose name runs past its data
  (kept garbled before), an NSEC that cannot be read (kept as
  `Other(47)`), an A of other than 4 bytes, an SRV of fewer than 7, and
  the types it does not read that may hold compressed names. And it
  reads what it used to refuse: a record whose name or data cannot be
  read is left out instead of failing the message;
  `wire::Message::parse_counting_skipped` (new, additive) says how many,
  and RAVENNA discovery does not take a DNS server's list with any left
  out as the whole list, so nothing is lost for it. `wire` is not safe
  to read and write back (AAAA, NSEC and other types are kept only as
  their type), as it never was. No known sender is affected.
- `anyway-dns` changes again on `ptp-handover` (`text::is_hidden` takes
  invisible characters and bidirectional marks): to go out in its
  0.1.0-alpha.3 with the rest.
- `anyway-stream-proto`'s sources now differ from its published 0.1.0-alpha.3
  (one module became a re-export and it gained a dependency). Its next
  publication needs a new version, and `anyway-stream`'s pin on it must
  follow; `anyway-dns` must be published first.
- Browser (plan 5b, task 3, branch `dns-browser`): `anyway_dns::browser`,
  a sans-IO DNS-SD browser over IPv4 only. It browses types and
  subtypes per interface, resolves SRV, TXT and A, refreshes at 80-95 %
  of TTL, and reports Found, Updated and Lost. All state is bounded by
  `BrowseLimits` (3.46 MB at the defaults). A place among
  `max_resolving` lasts at most 32.48 s, and an instance that gives up
  retries after 20 s, doubling to an hour. RFC SHOULDs not done:
  RFC 6762 §7.3 (duplicate question suppression) and §10.5 (passive
  observation of failures); also not done: §10.4 (reconfirmation),
  AAAA/IPv6. Nothing uses it yet, and
  it has not met a real network: only simulated responders in tests.
- Responder (plan 5b, task 4, branch `dns-responder`):
  `anyway_dns::responder`, a sans-IO multicast DNS responder for
  DNS-SD over IPv4 only.
  - It probes, settles simultaneous probes, renames on a conflict,
    announces, answers (additionals, NSEC, known answers, QU, legacy
    unicast) and says goodbye (twice; `shutdown` for everything).
  - Nothing naming the host goes out before the host name is won.
  - Unicast is rate limited (20/s, 2/s per address) against reflection.
  - Conflicts are paced by §8.1 (per host) and a long-window rule per
    name.
  - All state is bounded by `ResponderLimits` (428 432 bytes at the
    defaults). Fuzzed: no panic from packets, limits or times.
  - Stated departure from RFC 6762 §9: a held name stays answered while
    a conflicting record is checked with fresh probes, and is given up
    only if they are contested. Without this, one forged packet a second
    left the host's address answered 1.5 % of the time; with it, 100 %.
    The cost: a real owner is intruded on for at most about 750 ms, plus
    up to 5 s if a check ran lately.
  - Not done:
    - RFC 6762 §7.3 and §7.4 (duplicate question and answer
      suppression);
    - §7.2 for merged askers;
    - QU probes;
    - §8.3's optional extra announcements;
    - §8.4's update rate (the caller's);
    - §17 fragmentation;
    - several subtypes per service;
    - IPv6/AAAA.
  - Known costs, documented:
    - a legacy resolver among a forged flood goes unanswered;
    - an unrelated registration waits about 5.8 s while §8.1's host-wide
      rule holds;
    - an attacker under both rate rules gets about 18 probes a minute
      from us.
  - Nothing uses it yet; it has not met a real network.
- Driver (plan 5b, task 5, branch `dns-driver`): `anyway_dns::driver`,
  behind the new `std` feature (the default build is still `no_std` and
  builds for thumbv7em).
  - What it does: `Mdns`, one thread and one IPv4 UDP socket running the
    responder and any number of browses. Port 5353 with `SO_REUSEADDR`
    and `SO_REUSEPORT`; bound to 224.0.0.251 on Linux (no unicast to
    5353 is taken from the system's responder), 0.0.0.0 on macOS;
    `IP_MULTICAST_ALL` off on Linux; the group joined per interface
    (by index on Linux, by address on macOS); `IP_PKTINFO` gives each
    packet's interface (passed as `IfIndex`) and destination;
    `IP_MULTICAST_IF` per packet's interface (`ip_mreqn` by index on
    Linux, by address on macOS); time to live 255 multicast and
    unicast; multicast loop on. Received packets are dropped if cut
    short (over 9000 bytes), from an interface not in use, or not from
    the link (RFC 6762 §11: to the group, or from the interface's
    subnet; TTL not checked). Interfaces listed every 5 s
    (`RESCAN_INTERVAL`); all up multicast IPv4 interfaces but loopback
    by default, or a list. The responder claims the host name only once
    a service is registered. Bounded channels; a slow consumer never
    blocks the thread (browse events wait, coalesced, in the bounded
    browser; registration events are dropped and counted, with the
    current name and liveness kept readable). Shutdown and the last
    drop send the goodbyes and join the thread.
  - `RavennaBrowser::start` now runs on it (with `anyway_dns`'s
    browser for `_rtsp._tcp` / `_ravenna_session`); its API, and the DNS
    server path, are unchanged; its existing tests pass unmodified. Its
    behaviour differences are listed in the CHANGELOG's long form (once the README's changes).
  - Loopback multicast on Linux (the study's TO VERIFY): `lo` here has
    flags 0x9 (UP, LOOPBACK; no MULTICAST), and still joining a group on
    it, sending with `IP_MULTICAST_IF` 127.0.0.1 and a multicast time to
    live of 0, and receiving with `IP_PKTINFO` work: both sockets bound
    to the group hear the packet, from 127.0.0.1, on ifindex 1, sent to
    the group. So the tests run on the real socket code over `lo`.
  - Run: on Linux loopback only, through the `test-hooks` hook (a group
    239.255.83.x and port 47300 + x of each test's own, time to live 0,
    loopback interfaces and loopback unicast only):
    `tests/driver_loopback.rs` (register, browse and resolve; TXT
    update; unregister seen as lost; a name conflict between two drivers
    ends in "Mix" and "Mix (2)"; shutdown and drop; a slow consumer) and
    `crates/anyway-stream/tests/ravenna_loopback.rs` (a RAVENNA session
    registered and served over RTSP is added, then removed). Measured
    here: browse to resolve 0.9 s; unregister to lost 1.05 s; shutdown
    and drop 0.30 s; a browsing driver's drop 0.05 s; with a consumer
    that reads nothing and a channel of 2, a command round trip at most
    51 ms and a second browse finding all 20 services in 0.97 s.
  - Not run: never beside a real system responder, never on a real
    network. `tests/driver_system.rs` (`binds_beside_system_responder`,
    `daemon_lookups_still_work`, on port 5353 and loopback only, behind
    `ANYWAY_STREAM_MDNS_SYSTEM_TESTS=1`) is for a person to run. The macOS
    socket code (`IP_PKTINFO`, join and `IP_MULTICAST_IF` by address,
    bound to 0.0.0.0, flags from `getifaddrs`) is compiled for
    aarch64-apple-darwin, not run. Windows: CI's "Windows" job (not a
    required check) builds and lints `anyway-dns` with and without
    `std` and runs its tests, `driver_loopback` included; the driver
    reads `IP_PKTINFO` with `WSARecvMsg`, and the browsers take only
    packets whose destination is the group. Run on loopback on one
    Windows 11 machine (2026-12-16), never on a real network.
  - Fix round 1: `RavennaBrowser` tries a session's description at its
    host's addresses in order, those on a subnet of the interface first
    and link-local (169.254/16) last unless the interface is itself
    link-local, the next on a refusal before the session waits (the
    browser lists addresses ascending, and its events carry no source
    address, which the old browser used). A rescan rejoins an interface
    by its new address when the one it was joined by is gone (chosen
    over `IP_MULTICAST_IFINDEX`, which libc 0.2.191 does not have for
    Apple targets), as a pure function tested on fake lists. Loopback is
    `IFF_LOOPBACK` (sysfs on Linux, `getifaddrs` on macOS), 127/8 only
    where flags cannot be read; the test hook takes only an interface
    that is loopback and holds a 127/8 address. A query to one of our
    own addresses (direct unicast, RFC 6762 §5.5, only possible on
    macOS) goes to the new `Responder::handle_direct`, answered as QU;
    browsers take only packets sent to the group. The macOS CI job runs
    `driver_loopback` too (expected to tell whether XNU's loopback
    multicast works on GitHub's runners; it fails the job if not).
  - macOS, unverified: the socket binds 0.0.0.0:5353 and may take
    unicast meant for the system responder. A Mac must check who
    receives unicast on a shared port 5353; that `ipi_addr` is the
    destination; that join and send by address work; that the driver
    rejoins after an address change or a detach.
  - A device that publishes no TXT record is never reported by
    `RavennaBrowser` (the browser waits for SRV and TXT; RFC 6763 §6
    requires a TXT record; not checked against real devices).
  - Default host name: Linux `<first label of the kernel host
    name>-mdns.local`; elsewhere `mdns-host.local`.
  - Idle cost: about 20 wakeups a second per driver (the 50 ms command
    poll).
  - The plain workspace test `a_sent_stream_is_found_and_lost`
    (`crates/anyway-stream/tests/sessions.rs`, run with
    `ANYWAY_STREAM_TEST_INTERFACE=127.0.0.1`) starts a production driver on
    port 5353 on loopback, through `Browser::start`: as before this
    branch (the old browser bound 5353 too), but now bound to the group.
  - Not done: IPv6; registration through the system's daemon; a link
    that goes down and up between two rescans is not seen as such;
    unicast replies go where the routing table sends them, not forced
    onto the interface named.

## Windows (#25)

Planned, not yet supported, and in flight. Tracked in issue #25; the
research behind the route is not in the repository.

- **CI.** The job "Windows" on `windows-latest`, not a required check,
  every step in bash (`-e -o pipefail`): `cargo clippy --all-targets -D
  warnings` (also with `test-hooks`) and `cargo build` of every package
  Windows builds (`anyway-cli` without `pipewire`; not `macos-driver/`),
  then `cargo test --workspace` with `ANYWAY_STREAM_TEST_INTERFACE=127.0.0.1`
  (left out: `worst_case_memory_at_large_configurations`, 14 minutes, and
  `a_sent_stream_is_found_and_lost`, which would bind 5353 on every
  interface), and the Linux job's loopback `test-hooks` steps (PTP between
  two processes, multicast DNS drivers, `ravenna_loopback`, the bench
  tool's `loopback`).
- **Run on a real machine** (Windows 11 Pro, x86-64, Rust 1.95 MSVC,
  2026-12-16, loopback only): the first run of the workspace's tests,
  1,353 passed and 5 failed: a datagram too long for the buffer is an
  error of the read on Windows, which paused the receive thread (fixed,
  F-20); three tests sent on loopback to groups nobody had joined (they
  now hold a member, as the session tests did); and the bench listener's
  shutdown both ways at a session limit made the peer's next send fail
  with WSAECONNABORTED before it read the ABORT (it now ends its side,
  and reads until the peer closes, for at most 1 s). One run of the
  final tree: 1,367 passed, 0 failed, 18 ignored. Every `test-hooks`
  step above passed on the tree just before the last merge (which
  changed only `send_no_alloc.rs` and `sessions.rs`, both in the run
  above). The machine then accepted loopback sends to groups nobody had
  joined, so CI's runner, which refuses them, is the stricter check.
  Linux, same tree: 1,374 passed, 0 failed, 16 ignored.
  `anyway send --free-run` and `receive --sdp --stream-clock` on
  127.0.0.1: 6,003 packets in 6 s, none lost.
- **In the library, run under its tests on that one machine only** (never
  on a real network): `realtime::promote_current_thread` joins MMCSS's
  "Pro Audio" task; `net::local_now_ns` is unbiased interrupt time
  (`QueryUnbiasedInterruptTimePrecise`), which stops in sleep, where it
  was `Instant` (QueryPerformanceCounter, which counts sleep); `sleep`
  reads interrupt time beside it (`QueryInterruptTimePrecise`); PTP
  sockets are drained after a sleep (`ioctlsocket(FIONREAD)`, then
  reads that cannot wait); `link::is_gone` takes Winsock's codes;
  `sleep_until`'s naps wait on a high-resolution waitable timer. All in
  `crates/anyway-stream/src/windows/`. Unknown: whether Modern Standby counts
  as sleep for the unbiased count.
- **Found.** On loopback, Windows may refuse a send to a group that no
  socket of the machine has joined: `WSAENETUNREACH` (10051), which
  `link::is_gone` takes for a gone interface. A send to a joined group
  passes (run 49231406983, `a_session_sends_on_loopback_to_a_heard_and_an_unheard_group`).
  The real machine refused too, then, later the same day, sent to any
  group on loopback (its loopback join table then held some 265 groups
  left by earlier runs, and one in use by the system's SSDP service);
  the test now takes either answer on Windows. The session tests hold a member. **Open:**
  a real sender's groups are joined only by other machines. Loopback-only,
  the rule changes nothing for it; unproven until a real Windows machine
  sends on a real interface.
- **Not done.** The command has never run on Windows on a real network. Arrival times are
  read by the program (no `SIO_TIMESTAMPING`), no destination address
  for PTP and RTP (`IP_PKTINFO` is read for multicast DNS only, with
  `WSARecvMsg`), no hardware address or link kind (so, by the code, a
  Windows machine only follows PTP, never serves it), DSCP marking
  unchecked. No sound card: an ASIO driver, then a kernel driver, are
  planned and not started.
- **ST 2022-7 receive, UNVERIFIED ON WINDOWS.** Two multicast legs on one
  port: whether Windows hands one group's packets to a socket that joined
  another group on the same port is not known (Microsoft's `SO_REUSEADDR`
  page does not say). Without `IP_PKTINFO` a leg cannot leave such
  packets out, so they would be offered to the merger as its own. To be
  checked on a real Windows machine, not on loopback. Two
  unicast legs on one port are each bound to their own address, which
  Windows documents as not conflicting; also not run.

## Next, in order

1. Linux on the bench with the Dante device: suspend while receiving
   and sending, the device's power cycled, cable pulls, the device
   playing our stream for 10 minutes.
2. The Mac's checks (sleep, adapter out and back, the device playing a
   stream sent from the Mac, the runs #20 waits on), and the two
   machines against each other with `anyway-bench`.
3. `anyway card` on Linux: the PipeWire nodes, then the laptop checks,
   then the bench (on the sound cards' own track).
4. Cielo and Primo Mobile, as in their own repositories.

## Known and open

- Card output, fixed on `card-output-guard` (in #77): in 0.1.0-beta.2
  and before, a sample at +1.0 or above played on a 24-bit integer card
  through `cpal` wrapped to a negative full-scale value. Every card output
  is now clamped to the card's full scale first. Tested through `cpal`'s
  own conversion in unit tests; not yet heard on a 24-bit card.
- The one-hour run of the Linux card into the AVIO was attempted on
  2026-12-13 and did not start: the AVIO was no longer playing the stream
  it had been subscribed to the night before, and re-making a Dante
  subscription needs Dante Controller on the wired adapter.
- The bench Mac has the 2026-12-13 plug-in installed; #45 builds a newer
  one (with the version property) that is not installed.
- The files under `macos-driver/` are not rustfmt-clean in a fresh
  checkout, so CI's format check leaves that workspace out.
- PTP, seen in anyway-bench's loopback tests under heavy load (other
  test runs taking about six cores): with both sides allowed to serve, the
  side that served first and then yielded to the other followed it (path
  delay measured) but did not lock again within 30 s. Seen in two serial
  runs; not seen when the machine was quiet, nor when only one side may
  serve (what the tests now do). The review found no defect by reading
  the code; the likely cause is starvation: under load no Announce
  arrives for 6 s, so the leader is taken as lost, its measurements are
  cleared, and the cycle repeats before 8 samples gather. Unverified;
  if it happens on a real network, the report's PTP events (leader lost,
  followed, locked, counted per step) should show it.
- PTP, a leader that announces but sends no Sync (branch
  `hostile-input`, gate P-B-21): its Syncs are said not to come once one
  is 8 intervals overdue (its stated one held to 62.5 ms to 2 s, or its
  longest recent gap up to 2 s; 1 s before its first; at least 2 s), an
  Announce shows it still there, and one more Sync window (2 intervals,
  at least 1 s) passes: 3 to 4 s after the last Sync at 8 a second, 9 to
  11 s for one that never sends any. `PtpEvent::NoSync`; no time given,
  no lock claimed. With no other qualified leader known it stays
  followed, its last fit held, not barred, and no clock serves in its
  place (a forged one alone keeps the network unlocked for as long as it
  announces); a Sync within 16 s locks again at once, a later one starts
  the fit afresh. With another known, that one is followed and this one
  barred 10 s, doubling on each repeat within 10 minutes, up to 60 s.
  Tested on the sans-IO follower (the backoff, the hold, a 5 s gap) and
  on the in-memory network (three clocks: the only grandmaster with a
  5 s gap is neither barred nor replaced by the clock of last resort,
  and both followers lock again within a second, with no step), not on
  a wire. The numbers are the owner's to confirm. Before, such a leader
  was kept with the follower locked on its old fit for as long as it
  announced. A serving clock under load (see "PTP serving under load")
  sends every Follow_Up, so its followers do not take it for one that
  sends no Sync.
- PTP serve-when-alone, following: for a follow-only user it is as in
  0.1.0-alpha.4, pinned by tests against alpha.4's measured figures (a
  leader dropped 6 s after its last Announce at 1 s, 8 s at 2 s, 16 s at
  4 s; lock kept through 5 lost Announces at 1 s), with four
  differences. A better leader is followed once it qualifies (two
  Announces within four of its intervals), not on its first Announce, so
  that an identity heard once unseats nobody. When the
  leader times out, another qualified clock still announcing is followed
  at once. Gaps known to be short are not lengthened by an outage. And
  the largest of a leader's last four measured gaps (at most 16 s)
  lengthens its time-out, also for a leader dropped before its gaps were
  known, judged by the gap that brings it back: a leader that says 1 s
  and sends every 8, 16 or 30 s is dropped once in 600 s (alpha.4: 19
  times). That last is the one way a follower can do worse than alpha.4:
  a dead leader whose gaps are not yet known, or that understated its
  interval, is held longer than 6 s, extrapolating time and not failing
  over. Heard once, back after a gap of G s and then dead: 4 x G (12, 28,
  40 s for 3, 7, 10 s), 64 s for G from 16 to 64 s, 6 s from 65 s on;
  stating 1 s and sending every 8, 16, 30 s, then dead: 32, 64, 64 s; a
  new device reusing a slow leader's port identity within 64 s inherits
  its record. Bound 64 s.
- PTP: a stray better Announce every 7 s (no Sync) kept a follower
  unlocked almost all the time (570 s of 600; alpha.4 560 s; 136 s in
  0.1.0 with qualifying). Now (`ptp-handover`, merged in #32; make before
  break) the stray qualifies (its third Announce), waits for its first
  Sync with the leader's lock kept, and is barred 10, 20, 40, then 60 s
  when its Syncs are found missing: unlocked 0 s of 600 on the sans-IO
  follower
  (`a_stray_better_announce_every_7_s_no_longer_keeps_a_follower_unlocked`).
  A better leader that does sync is followed at its first Sync and
  locked about 1 s later at 8 Syncs a second
  (`a_better_leader_that_syncs_takes_over_at_its_first_sync`). The
  parent reported stays the old leader during the wait, unlike 1588's
  UNCALIBRATED state (docs/robustness.md). Not measured for a clock
  that would serve.
- PTP serve-when-alone, waiting to serve: a clock that would serve,
  having no leader, waits after a better clock's last Announce as long as
  a follower would hold it (4 x the largest of its stated interval and
  last four gaps, at least 6 s), or 48 s while fewer than two gaps of it
  are known (status `NotServing::HeardBetterClock`); records go 64 s
  after their last Announce. These costs fall only on a clock that would
  serve: the network has no leader for 48 s when a leader heard once or
  twice vanishes (a cable pulled just after it appeared), up to 64 s
  when one returns from an outage and dies at once, and 59.5 s when a
  1 s leader dies within four Announces of a 15 s gap; one stray better
  Announce delays serving from 6 s to 49 s. A device sending one better
  Announce every 48 s or less keeps a listening endpoint from serving at
  all, and unseats one already serving with three packets (108 to 110 s
  of serving in 600 at 47 to 48 s). Same class as the Announce-without-
  Sync item above, and cheaper than identity forgery. Since the Sync rule
  such a device, once followed and with another leader there, is barred
  and no longer holds a clock back from serving while barred; the
  figures above are from before it and not measured again.
- PTP serve-when-alone: irregular announcers (1 s and 7, 15 or 31 s in
  turn, 2 and 14 s, 1, 1, 1, 13 s), once heard, are served beside at
  most once, for at most 9 s in 600; joining mid-gap adds the serve
  before the leader is heard (2 serves and 14.2 s at 1, 1, 1, 13; 25 s
  in a 31 s gap); with random gaps of 0.5 to 12 s, 0 to 22.7 s over 80 runs
  before the leader qualifies (the review saw 31.1 s; not a bound).
  Followers lose such a leader once, in its first long gap, except at 1,
  1, 1, 13 s (37 times in 600 s, as alpha.4's rule gives). A leader
  announcing every 50 s (outside the AES67 profile) is served beside for
  about 50 to 150 s of 600, depending on phase, before it first
  qualifies. With Announces lost at
  random, 0 s of two leaders in 600 at 30% loss, 0 and 2 s at 50%. Twins
  with one identity started in the same instant with the same
  `sequence_seed` are never told apart (114 s of two leaders in 120);
  with the random seed `PtpService` gives each, equal first Announce
  numbers are about 1 in 65,536.
- PTP serve-when-alone, wired into `PtpService::start_with` and the
  command (`ptp-service`, merged). Measured between two processes on one
  Linux machine, over loopback on high ports and a group of their own
  (time to live 0, unprivileged; `crates/anyway-stream/tests/ptp_leader.rs`,
  `--features test-hooks`, `ANYWAY_STREAM_PTP_TESTS=1`, three runs; CI's Linux
  job runs it too): a clock of last resort serves
  6.0 s after it starts; a follower started beside it locks in 1.9 to
  2.0 s (2.87 to 2.88 s since the first leader must qualify, measured
  2026-12-20 in a network namespace); offset within 2.9 to 10.7 µs
  (largest, over 10 s; 0.3 to 0.8 µs on 2026-12-20); with the
  server killed, the follower serves 5.1 to 5.4 s later (5.47 s with the
  receipt time-out's random part, 2026-12-20), carrying the
  time on (offset to the server's time 0.8 to 12.7 µs, no step); a
  better clock of last resort joining one already serving makes it yield
  once (by a 408 ns slew, in the run whose events were printed), and
  never serves again in 20 s. Not yet run: on PTP's own ports (needs privilege), between two
  machines on a wire, against the AVIO, on macOS. Loopback says little of
  a wire: the departure stamp is still the program's own (`send_to` takes
  2 to 3 µs, at worst 69 µs), and the path delay reads 0.
- PTP serving: the link's kind is read once, when the service starts; an
  address that moves to Wi-Fi later is not noticed (the service has no
  hook for interface changes). The service's threads allocate a few small
  vectors per message sent or answered (about 10 a second); nothing on an
  audio thread changed.
- PTP serving, two services on one machine (`send` and `receive`, say, or
  one of ours and ptp4l): they share the PTP ports (`SO_REUSEADDR` on
  Linux). Multicast reaches both. A Delay_Req sent by unicast to this
  machine (a hybrid follower) reaches one only, by these rules on Linux
  (measured on 7.2 with ptp4l, 2026-12-26):
  - While a service of ours serves, its event socket is held to its
    interface (`SO_BINDTOIFINDEX`, from Linux 5.7, or with `CAP_NET_RAW`).
    So of two that serve on two interfaces each gets its own, and one that
    serves gets them before one of ours that does not.
  - It is not held while it only follows, or is quiet because a better
    clock serves, nor while another program has UDP port 319 too, on
    whatever interface (`/proc/net/udp`, looked at every 5 s, does not say
    which). Where that cannot be read (a container without `/proc`), it is
    never held. "No other program" is believed only after two looks in a
    row (on crowded sockets a look missed one in 5 of 400). With 20,000 UDP
    sockets on the computer a look costs about a quarter of a second.
  - Of two sockets bound to one interface, the one bound last gets them.
    So a ptp4l started while ours is held gets them at once.
  - Known: two programs of ours that serve in two networks take each other
    for strangers: the one started last gets what is asked of either, as
    before. One program with a clock in each network does not have this.
  - Known: of two services of one program that serve on one interface, in
    two domains, one gets all that is asked of either.
  - Known: a ptp4l on the same interface gets them also when it only
    follows and ours serves; a service of ours started after a server that
    is bound to no interface takes them from it; a management request sent
    by unicast (port 320) goes to the service started last. A single PTP
    service per host has none of this.
  - Known: ours does not hear a ptp4l on the same computer (ptp4l does not
    let its own computer hear its multicast), so both may serve in one
    domain. `ClockStatus::another_program` and `anyway ptp` say that there
    is one. Let only one of them serve.
- PTP serving and `net::link_kind`: serving needs a link read as `Wired`,
  which now takes evidence (see the behaviour change in the CHANGELOG's long form). On Linux
  that is a heuristic for USB tethers (`rndis_host` and `ipheth` are
  `Unknown`; a tether on `cdc_ether` reads `Wired`). On macOS `Wired`
  takes the Ethernet media type, an `en` name, a listed hardware port of
  the Ethernet type and no sign of a tether; run on one Mac with a USB
  adapter and Wi-Fi, and unit-tested against what an iPhone tether
  reported there. Still to see on a Mac with the ignored
  `link_kind_of_every_interface`: the iPhone tether itself with this
  rule, an Android tether, a Thunderbolt Bridge, a Thunderbolt Ethernet
  port, Internet Sharing.
- PTP serving under load: every two-step Sync gets its Follow_Up
  (IEEE 1588-2019 7.3.8.3), stamped with the middle of its send call
  where neither the card nor the kernel stamps it. Then a
  send over 200 µs (`ordinary_clock::LATE_SEND_NS`) can put up to half of
  itself into a follower's time; each is counted
  (`ClockStatus::late_sync_stamps`, shown on the `anyway-stream` status line
  as `serving; N slow Sync sends`) and said in a
  `PtpEvent::LateSyncStamps` at most every 10 s. Before, such a Sync got
  no Follow_Up (up to three in a row, then one stamped if its send took
  up to 1 ms), which left standard followers with a Sync they discard and
  contradicted the two-step flag already sent. Not measured under real
  load. A slow Delay_Req send is still reported, so up to half of its
  stall enters the delay measurement.
- `net::link_kind` limits on Linux: a bridge holding a real card and a
  VM's tap reads `Unknown`, so a host that refuses links that are not
  wired (Cielo's sends) refuses there; a virtual card inside a VM
  (virtio-net and the like) reads `Wired` by design; a phone tethering
  over CDC Ethernet, and a modem on `cdc_ncm`/`cdc_mbim` that does not set
  DEVTYPE `wwan`, read `Wired`. Thunderbolt host-to-host links
  (`thunderbolt-net`), Qualcomm modems (`qmi_wwan`), and interfaces whose
  DEVTYPE is `wwan`, `gadget` or `bluetooth` read `Unknown`; DEVTYPE
  `wlan` reads `Wireless` even without sysfs's Wi-Fi markers. For the Mac
  session to check besides the list above: an `en` Thunderbolt port
  outside the bridge, an iPhone USB tether, Internet Sharing's bridge,
  a third-party USB Wi-Fi driver.
- PTP serving by default in the command: two `anyway` commands on one
  machine with no leader both serve when alone, each under its own identity
  from the card (the second takes the next lasting one); the lower one wins and the other follows it. The
  card bridge and Cielo still start PTP as before (task 8).
- PTP serve-when-alone: anyone on the network can send Announces with an
  endpoint's own clock identity and keep it from serving (it takes them
  for a twin). This is the same class as any forged PTP message, which
  PTP without its security extensions cannot tell from a real one; known,
  not planned.
- Hostile input (`hostile-input`, merged in #31; `docs/robustness.md` has the
  readers and the limits): every reader of network bytes in
  `anyway-stream-proto` (RTP, SAP, SDP, PTP, RTSP), the receiver, and the
  bench's control lines are fed cuts at every byte, lying lengths and
  counts, extreme values and a few thousand fixed-seed random changes in
  normal tests: no panic. Defects found and fixed: an RTSP
  `Content-Length` near `usize::MAX` panicked (debug) or wrapped
  (release); an SDP sample rate up to 4294967295 Hz was taken and would
  size a receiver's ring at terabytes; a packet time over a second gave
  frames up to `u32::MAX`; SDP media and names were unbounded; the SAP
  directory could hold 80 MiB; the RAVENNA DNS-server browser's sessions
  and hosts were unbounded (and cost sessions x hosts a message); PTP's
  list of identity-twin signs grew with a flood; a flood of new PTP
  identities could push a qualified backup leader out of the foreign
  table. From review round 1: names from the network reached the
  terminal raw (escape sequences, OSC 52, bidi overrides; now shown
  escaped everywhere, `--receive` matching the raw or the printed
  form); 65535 channels at 48 kHz were taken while DXD (352.8, 384 kHz)
  was not (now a 384 kHz cap and a 64 MiB receive-buffer bound, and a
  stream over a limit is said, not dropped silently); a SAP version too
  big for the directory kept the old one (now removes it). Not done:
  long fuzzing (gate P-1-09) and the independent review P-B-33 asks
  for.
- GitHub's macOS runners do not deliver a multicast packet back to the
  interface that sent it; tests that send and listen are left out of the
  macOS job and run on Linux.

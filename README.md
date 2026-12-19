# Anyway Stream

Users of the old `paradiso-*` crates: see [docs/migrating-to-1.0.md](docs/migrating-to-1.0.md).

AES67 audio over IP in Rust: an open, full-stack implementation of the
standard, built to be a library first. Early days; see State below.

What is different about it:

- **It receives over Wi-Fi.** A stream can be received and played without
  PTP, timed from its own packets, so a laptop on Wi-Fi can listen to an
  AES67 stream (`anyway receive "name" --stream-clock`; see "State").
  Sending, and following PTP, stay on a wired link.
- **It is written against the text of the standards.** The code has been
  read clause by clause against AES67-2023, SMPTE ST 2110-30, ST 2110-10
  and ST 2059-2, and IEEE 1588-2019. For ST 2110-30 it implements levels
  A to CX, shown against hardware at Level A only (48 kHz, 1 ms, 2
  channels) and on loopback for the
  rest: [docs/st2110-30.md](docs/st2110-30.md) says clause by clause what
  is met, how it is shown, and what is not covered. Nobody has certified
  it, it does not meet every clause yet, and what is not built is listed
  under "State".
- **It is tested against real hardware:** Dante devices in AES67 mode, with
  the figures under "Measured".
- **It is a library first,** with a command and a sound card (macOS and
  Linux) built on it.

It is one of three open projects that fit together:

- **Anyway Stream** (this one): AES67, the audio.
- [Anyway Control](https://github.com/Anyway-Audio/anyway-control): AES70 (OCA), the control.
- [Anyway Route](https://github.com/Anyway-Audio/anyway-route): patching, built on both.
  Subscriptions live in the device, come back by themselves after a power
  cut or a pulled cable, and are set over AES70.

The name: Dante wrote the *Inferno* first. This is the other end of the poem.

Licensed under the [GNU Affero General Public License, version 3 or
later](LICENSE) (AGPL-3.0-or-later) from `0.1.0-beta.3` on, the first
release after the old crates' `0.1.0-beta.2`. Releases already published under the old names keep their licence: MPL-2.0 from
`0.1.0-alpha.3` to `0.1.0-beta.2`, MIT or Apache-2.0 before that. Commercial
licences are offered too ([COMMERCIAL.md](COMMERCIAL.md)); see "Licence" at
the end.

On crates.io as a beta while it is tested against hardware: `anyway-stream-proto`
and `anyway-dns` are frozen, while `anyway-stream` and `anyway-stream-audio` may
still change before the 1.0 release candidate (see
[docs/stability.md](docs/stability.md)); the sound cards stay alpha. The
library: `anyway-stream = "0.1.0-beta.4"` (with `anyway-stream-audio` 0.1.0-beta.4,
`anyway-stream-proto` 0.1.0-beta.4 and `anyway-dns` 0.1.0-beta.2). What changed, crate by crate:
[CHANGELOG.md](CHANGELOG.md).

The command, `anyway`: see "Install" below.

New to it? [docs/first-hour.md](docs/first-hour.md) goes from a fresh account to
hearing a device and sending it a tone.

## Install

Three ways to get the `anyway` command, the first needing no Rust.

**1. A prebuilt binary.** From 0.1.0-beta.4 on, each release's page has the
command for Linux on x86-64 and arm64 (built on Ubuntu 22.04, so for
glibc 2.35 or later: Debian 12 and Raspberry Pi OS 64-bit of the same
date or later, current Fedora; run on those UNVERIFIED until the first
release), macOS on Apple silicon, and Windows on x86-64, with a
`SHA256SUMS` file. On Linux and
macOS, `scripts/install.sh` picks the right archive, checks it against
`SHA256SUMS`, and installs `anyway` into `~/.local/bin`:

    curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh -o install.sh
    less install.sh                   # read it first
    sh install.sh                     # or: sh install.sh --version 0.1.0-beta.4 --prefix ~/apps/anyway

`--version` picks a release (default: the newest that has a binary for
the machine, pre-releases included), `--prefix DIR` installs into
`DIR/bin`. The script never runs `sudo`. On Linux it ends by printing the
one line it leaves to you (see "On a fresh Linux machine" for why):

    sudo setcap cap_net_bind_service,cap_sys_nice+ep ~/.local/bin/anyway

Run it again after each reinstall or update. What the binaries leave out
and how they are labelled:

- They are built without the PipeWire sound card (`send --card`,
  `receive --card`), which needs the build below with `--features pipewire`.
- macOS: not signed with a Developer ID or notarized yet. Installed by the
  script it runs as it is (curl does not mark it as downloaded); a copy
  fetched with a browser is stopped by Gatekeeper until
  `xattr -d com.apple.quarantine anyway`. Intel Macs: build from source.
- Windows: a `.zip` on the release page, **not supported yet** (see
  "Platforms"): it is built and tested on loopback only.
- By hand instead of the script: download the archive and `SHA256SUMS`,
  check it with `grep ' anyway-<version>-<target>' SHA256SUMS | sha256sum -c`
  (macOS: `shasum -a 256 -c`), unpack it, and copy `anyway` onto your
  `PATH`. Each archive holds `LICENSE`, `README.md`, `CHANGELOG.md`,
  `COMMERCIAL.md`, `TRADEMARKS.md` and `THIRD-PARTY-NOTICES.txt` (the
  licences of the crates linked in).

**2. From crates.io**, with Rust 1.88 or later and, on Linux, the ALSA
development files (`alsa-lib-devel` on Fedora, `libasound2-dev` on Debian
and Ubuntu). While the project is in pre-release the version must be named:

    cargo install anyway-cli@0.1.0-beta.4

The first `cargo install` takes minutes: it downloads the crates and the
crates.io index. The compile itself takes under a minute on a recent
machine. The program is `~/.cargo/bin/anyway`; on Linux it needs the same
`setcap` line, with that path. The project's own crates are held to exact
versions, so a later library cannot break an earlier command.

**3. From source**, from a clone of this repository:

    git clone https://github.com/Anyway-Audio/anyway-stream && cd anyway-stream
    cargo build --release -p anyway-cli                       # target/release/anyway
    cargo build --release -p anyway-cli --features pipewire   # Linux, with the PipeWire card

`anyway card` on macOS also needs the sound card's plug-in, which neither
the binaries nor `cargo install` provide. It is built and installed from
the clone:

    macos-driver/build.sh
    sudo macos-driver/install.sh      # restarts Core Audio: all sound stops for a moment

then, for example, `anyway card --send "Mac Out@1-2"`. More in
[macos-driver/docs/sound-card.md](macos-driver/docs/sound-card.md).

## Platforms

| | The library (`anyway-stream`, `anyway-stream-audio`, `anyway-stream-proto`, `anyway-dns`) | The command (`anyway`) | The sound card |
|---|---|---|---|
| Linux | In beta 1. Run on real hardware on one machine, an x86-64 laptop with a USB network adapter, kernel 7.3, PipeWire 1.6: on Fedora 44 for the checks of 2026-12-12, on Fedora 45 from 2026-12-13 (the 8-hour receive included). CI: the container image `fedora:45` (pinned by digest), on x86-64. A Raspberry Pi 5 (Debian 13, aarch64, kernel 6.18) has received a hardware sender's stream for ten minutes and a Anyway Stream stream for five with nothing lost (receive only so far). | In beta 1, as the library. | The PipeWire card (`send --card`, `receive --card`, build feature `pipewire`): on its own track, first version, tried on that one machine. |
| macOS | In beta 1. Run on real hardware on one Mac, on macOS 27.2.1 and 27.3, Apple silicon. Intel Macs never run. CI: GitHub's macOS runner. | In beta 1, as the library. | The Core Audio card (`anyway card`, plug-in in `macos-driver/`): on its own track, single-user Macs only for now. |
| Windows | Planned, not yet supported (#25). The workspace's tests, the loopback PTP and multicast DNS tests included, pass on one real machine (Windows 11 Pro, x86-64, MSVC toolchain, 2026-12-16), on loopback only; CI runs the same. Never run on a real network. | Planned, not yet supported. Sent and received a stream on loopback on that machine (2026-12-16); never run on a real network. | Planned. Stage 1 of the kernel driver (`windows-driver/`) builds with the EWDK and passed its first gate in a test-signed virtual machine (2026-12-17: loaded, 10 min render and capture, 20 install cycles, Driver Verifier on); not signed for release, no link to the engine yet. |

Other Linux distributions: the code builds there in principle, but none has
been tried. Windows is planned and not yet supported. Intel Macs have never
been tried (see "Help wanted" below).

Tested with Audinate's stack only: every hardware check so far is against
one Dante device in AES67 mode. No RAVENNA device and no other maker's
gear has been tried; the maintainer has waived those for the first beta
(they are wanted for 1.0). The minimum versions are not known: nothing
older than the versions above has been tried. What has been checked, on
what, is in [docs/hardware-testing.md](docs/hardware-testing.md).

**The sound cards are on their own track.** The macOS Core Audio card and
the Linux PipeWire card are not part of the first beta of the library and
the command: they stay alpha, and change on their own schedule. How to
build and use them is unchanged: [macos-driver/docs/sound-card.md](macos-driver/docs/sound-card.md)
and [docs/linux-sound-card.md](docs/linux-sound-card.md).

**Versions.** The path was alpha.N, now `0.1.0-beta.4`, then release
candidates, then 1.0. 1.0 needs ST 2110-30, ST 2022-7 and Windows support.
ST 2110-30 is built: levels A to CX for sending and receiving, with the
ST 2059-2 follower profile, against hardware at Level A only (48 kHz,
1 ms, 2 channels) and on loopback for the rest; what is met and what is not is in
[docs/st2110-30.md](docs/st2110-30.md). ST 2022-7 is built for sending
and, in the library only, for receiving, tested on loopback only (see
"Sending on two networks" below). What is frozen at beta 1:
[docs/stability.md](docs/stability.md). Severity of defects: [docs/SEVERITY.md](docs/SEVERITY.md). Every command and flag: [docs/COMMAND.md](docs/COMMAND.md).

## Help wanted: hardware and setups we could not test

If you have gear or a setup we could not test (RAVENNA
devices, other makers' AES67 devices, IGMP-snooping or PTP-aware
switches, boundary clocks, 96 kHz and up, other Linux distributions and
macOS versions, Intel Macs, Windows machines), a report helps more than
anything: [docs/HELP-WANTED.md](docs/HELP-WANTED.md) says what to run and
what to send. Anyway Stream cannot play encrypted (SRTP) streams: one is
marked `!` in `discover` and refused by `receive`, not played as noise.
When something does not work:
[docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md). Bugs and hardware
reports go through the issue forms; security reports privately (see
[SECURITY.md](SECURITY.md)).

## Changes

Older entries below use the names of their time (`paradiso`, `paradiso-proto`,
`paradiso-dns`, `paradiso-audio`, the `paradiso` command); the names are
listed under "Renamed" in [CHANGELOG.md](CHANGELOG.md).

Unreleased (see [CHANGELOG.md](CHANGELOG.md)):

- **Breaking** on the wire: PTP version 2.1 (IEEE 1588-2019) is now sent
  by every PTP clock by default: `card`, the card bridge and
  `PtpService::start` too (they sent 2.0). At 2.1 controlField is 0.
  `--ptp-minor-version 0` (which `card` now takes) or
  `ptp_minor_version = 0` sends 2.0. Each command says which version it
  sends. 2.0 and 2.1 are both heard as before.

What changed in 0.1.0-beta.4 (see [CHANGELOG.md](CHANGELOG.md); `anyway-dns` and the Mac card crates are unchanged):

- **Breaking** for scripts, the `anyway` command: `ptp`, `receive` and
  `send` serve by quality by default (were: a clock of last resort at
  255/255), `card` does too (was: follow only unless `--grandmaster`) and
  takes `--no-serve`, `--priority1` defaults to 250 (was 254), and the status
  words read `(following; serves if it becomes the best clock)` and `(serves
  if no better clock is heard)` (were `serves if the master goes` and
  `serves if no master is heard`) (#95).
- Changed: by default an Anyway clock now serves whenever it is the best
  clock on the network, announcing priority1 250 and priority2 128 with its
  true quality, so a device at 249 or better leads it; the card bridge does
  the same (**Breaking** on the wire for a library user who upgrades with no
  code change). A computer joining a better clock follows it first, so
  nothing steps (#95).
- Added: a machine measures how steady its own clock is against a better
  one and announces it as offsetScaledLogVariance; `PtpService::clock_property()`
  reports the clock property (#95).
- Fixed: a sound device with no clock of its own (ALSA `null`) is found and
  held to its rate instead of resyncing every few blocks;
  `Output::paced` and `Input::paced` say whether it was (#97).
- Fixed: `Debug` output of `SapPacket`, `rtsp::Response` and discovered
  sessions leaves `a=crypto` inline keys out (#90).
- Added: `anyway doctor` checks this computer and its network for the usual
  audio-over-IP problems (link, multicast, IGMP querier, PTP clocks, DSCP,
  sessions, ports, firewall, real-time scheduling) and prints one line per
  check with a fix; `--json` and `--long`. It sends no PTP and changes no
  setting. See [docs/COMMAND.md](docs/COMMAND.md#anyway-doctor) (#102).
- Removed: the `legacy/` pointer crates (#91). CI job renames (#92); lint,
  docs and fuzz-oracle fixes (#94); two timing tests made independent of
  the machine's load (#103).

What changed in 0.1.0-beta.3 (the old crates' 0.1.0-beta.2 to the first `anyway-*` release):

- Renamed: Paradiso is now Anyway Stream, and its sound card Anyway Card.
  Crates: `paradiso` to `anyway-stream`, `paradiso-proto` to
  `anyway-stream-proto`, `paradiso-dns` to `anyway-dns`, `paradiso-audio` to
  `anyway-stream-audio`, `paradiso-card-bridge` to `anyway-card-bridge`,
  `paradiso-card-layout` to `anyway-card-layout`, `paradiso-card` to
  `anyway-card`, `paradiso-cli` to `anyway-cli` (the command is now `anyway`),
  `paradiso-bench` to `anyway-bench`. The frozen API of `anyway-stream-proto`
  and `anyway-dns` is that of `paradiso-proto` and `paradiso-dns`, with
  additions only (see CHANGELOG.md). The `anyway-*` crates are first
  published at 0.1.0-beta.3 (`anyway-dns`: 0.1.0-beta.2), under AGPL-3.0-or-later.

- Added: a stream timed by PTP whose sender's clock is not this
  network's PTP time is detected (AES67 PICS 8.2-6), said
  (`ReceiveEvent::SyncFailure`) and counted, and by default timed from
  its own packets from then on; `receive --sync-failure report` only says
  it. On the card bridge the session records it, but the bridge does not
  yet surface it, nor act on it. Thresholds provisional (10 ppm, 2
  ms over a full 120 s history). See "State", after the Wi-Fi paragraph.

- Fixed, safety: on a 24-bit integer sound card any sample outside -1.0
  to just under +1.0 wrapped, its sign possibly flipped: +1.0 played as
  full-scale negative, and just below -1.0 as full-scale positive.
  `cpal`'s 24-bit conversion has no range check. Every card output
  (`receive --play`/`--device`, `receive --card`, `anyway card`, the
  bench tool's `anyway-card loop`) is now
  clamped to the card's full scale first, with samples that are not
  numbers made silence, and the status line counts both
  (`N samples clamped, M non-finite`). `--card-headroom` lets a float
  card have samples beyond full scale; an integer card is always clamped.
- Fixed, sound: at a 44.1 kHz output (a card, or a 44.1 kHz stream sent
  from an input) a tone near 20 kHz, read at a drifting position, left an
  image as loud as -57 dBFS (-98 at 19.5 kHz, -73 at 19.75 kHz). The
  resampler now uses 96 taps there: the worst is -121 dBFS and the
  response is flat (0.0000 dB) to 20 kHz. 48 and 96 kHz outputs play
  exactly what they did (64 taps, the same arithmetic). The cost: the
  resampler reads 16 frames further ahead at every rate, so the delay to a
  card and the capture delay needed grow by 0.36 ms at 44.1 kHz, 0.33 ms
  at 48 kHz and 0.17 ms at 96 kHz (at a fixed `--capture-delay-ms`, the
  capture margin shrinks by as much); and a 44.1 kHz output takes 1.5
  times the resampler's arithmetic. A 44.1 kHz source played at 48 kHz
  keeps 64 taps: -0.0136 dB at 20 kHz, and the image of a 20 kHz tone
  (tone 1 dB below full scale) lands at 23.9 kHz, above the audible band,
  at -57.1 dBFS.
- Fixed, sound: a source at about 1.84 times the output's rate or more (a 96 or
  192 kHz stream on a 44.1 or 48 kHz card, or a capture card at up to
  768 kHz sent as a slower stream) lost up to 1.7 dB at 20 kHz for a
  192 kHz stream (4.5 dB for a 768 kHz card), and let what was above the
  output's band fold into the top of the audible band: -48 dBFS from a
  96 kHz stream on a 48 kHz card, -20 dBFS from a 192 kHz one, -8.8 dBFS
  from a 768 kHz card (tone 1 dB below full scale). The playout now halves
  such a source with halfband filters before the resampler, as often as
  leaves it at least 44.1/48 of the output's rate; measured at 100 ppm
  fast and 1,000 ppm slow, a source from 44.1 to 768 kHz on any output
  from 44.1 to 192 kHz no faster than the source is flat to 20 kHz
  within 0.01 dB and folds nothing below 20 kHz above -110 dBFS (tested);
  in the 36 pairs where the source is at least 1.5 times the output, the
  measured figures are 0.0000 dB and -116 dBFS or less. A 44.1 kHz family source on a 48 kHz
  output is halved to 44.1 kHz and keeps that pair's -0.0136 dB at 20 kHz
  (the 64-tap 44.1 to 48 kHz kernel, kept so that pair plays exactly what
  it did; the library's test allows 0.0137 dB for these paths, 0.01 dB
  for every other).
  The cost: such a source is read further ahead, 141 frames at 96 kHz
  (1.47 ms, was 0.50 ms), 295 at 192 kHz (1.54 ms, was 0.25 ms), 177 at
  88.2 kHz (2.01 ms) and 367 at 176.4 kHz (2.08 ms), and the delay to a
  card grows by as much; and it costs more arithmetic, kept down because
  halved audio is kept from one block to the next where final (late audio
  filling a gap is always used): measured, 64 channels on
  one core, a 192 kHz stream on a 48 kHz card takes 3 to 5% of the block's
  time (the kernel alone took 3 to 5%), a 768 kHz capture card for a
  44.1 kHz stream 8 to 12% (p99 14 to 15% at 32-frame blocks, 21% on a
  busier machine). Streams
  at the card's rate, and a 44.1 kHz stream on a 48 kHz card, play exactly
  what they did.
- Fixed, real-time: a playout set aside 16,384 frames of source, which a
  4,096-frame block of a 192 kHz stream on a 48 kHz card (or 176.4 or
  192 kHz on 44.1 kHz) outgrew, so the sound card's thread allocated.
  `playout::Playout::with_max_block` sets aside room for the largest block
  at the given pair of rates; `Playout::new` covers blocks up to
  `playout::MAX_BLOCK_FRAMES` (8,192).
- New, `anyway-stream`: `Playout::reach_ahead`, the stream frames past the read
  position a block needs (`TAPS / 2`, 48, with no halving). Code that
  added `TAPS / 2` for the look-ahead should use it.
  `FrameSource::newest`, `FrameSource::generation` and
  `FrameSource::read_marks` let a playout keep halved audio between
  blocks (`RingReader` gives all three; `RingReader::generation` is a
  sequence lock's count over changes to audio it held, odd while one is
  under way); a source without them is halved afresh every block. A
  playout writes its buffers once when made, up to
  `playout::MAX_TOUCHED_BYTES` (32 MiB).
- Breaking, `anyway-stream` (and so `anyway-stream-audio` callers that size
  buffers by it): `resample::TAPS`, the resampler's reach and the number of
  frames `SincKernel::interpolate` must be given, is 96, not 64; the frame
  read from is `TAPS / 2 - 1`, now 47. `SincKernel::for_rates` picks the
  kernel for a pair of rates; `SincKernel::new` is still the 64-tap one;
  `resample::SHORT_TAPS` (64) is new.

What changed in 0.1.0-beta.2 (`paradiso-proto` is released with it, as
0.1.0-beta.2, additions only; `paradiso-dns` is unchanged at 0.1.0-beta.1;
the sound cards' crates are unchanged; crate by crate in
[CHANGELOG.md](CHANGELOG.md)). Every pull request merged since
0.1.0-beta.1 is covered: #53 to #57, #61, #62 and #69 to #72 touch published
crates; #58 to #60 changed documentation and repository files only.

- Breaking, `paradiso` (#57): `net::hardware_address` is no longer
  public. Since 0.1.0-beta.1 it returned a Mac's real Wi-Fi hardware
  address and nothing outside the library called it. A PTP clock
  identity is made as before; the macOS rule for it is now a pure
  function tested on every system.
- Changed, `paradiso` and the command (#62): PTP version 2.1 (IEEE
  1588-2019, minorVersionPTP 1) is the default for `ptp`, `receive` and
  `send`; `--ptp-minor-version 0` (or `ptp_minor_version = 0`) gives 2.0
  back, for older gear. The card path still uses 2.0. A serving clock
  now always sends the Follow_Up of a two-step Sync.
- Changed, `paradiso`: `SendError::NotMulticast` no longer
  refuses every unicast address, and `SendError::ControlBlock`,
  `SendError::MixedLegs` and `SendError::Legs` are new (the library is not
  frozen).
- `paradiso-proto` (additions only): `sdp::Group`,
  `Sdp::groups`, `Media::mid`, `sdp::Duplicates` (`Sdp::duplicates`, `new`,
  `mids`, `streams`, `into_parts`, `write_sdp`, `to_sdp`,
  `follow_grandmaster`), `sdp::DupError`, `sdp::DupField` and
  `sdp::MAX_MID_LEN` read and write a description that duplicates a stream
  over two or more paths with `a=group:DUP` (ST 2110-10 clause 8.5).
  Existing items, and the text the existing writer makes, do not change.
  (The semver job checks this.)
- Sending: a stream can be sent to a unicast address
  (not announced over SAP); `SendSession::description` and
  `paradiso send --sdp-out FILE` give its description; sequence numbers
  skip as far as the timestamps after a sender stall (ST 2110-10 clause
  7.7.1); a stream can be sent on two legs (ST 2022-7:
  `SendConfig::secondary`, `--secondary-interface`, `--secondary-dest`,
  `--secondary-port`; loopback only); rates 44.1 to 192 kHz at AES67
  packet times; no sending to the multicast control blocks; a media-level
  source filter in the description; a refused DSCP marking is reported
  (`dscp_warning`).
- Receiving: a protected (SRTP) stream is refused,
  not played as noise; include-mode source filters are joined as
  source-specific; a stream with `a=mediaclk:sender` is timed from its own
  packets; datagrams up to 8,952 bytes are read whole; the margin reads
  `n/a` when no packet arrived; a description heard while a stream is
  stopped is kept, and used when its packets return; work per packet on the
  receiving thread is bounded; RAVENNA discovery is rate-limited and
  bounded.
- PTP: the follower reads ST 2059-2 rates (drift
  at 128 Sync/s, Delay_Req spacing from the master's interval); a first
  ST 2059-2 follower profile (`--ptp-profile st2059-2`, loopback only);
  IEEE 1588-2019 details (flags, Delay_Req spacing, election by topology,
  Announces counted by sequenceId); a followed master that looks
  contested is said (`PtpEvent::MasterContested`); and hardening against
  floods of forged Syncs, Delay_Reqs and Announces, bounded per source
  (`docs/robustness.md` says what is and is not protected).
- Built in the library, not reachable from the command: two-leg receive
  (ST 2022-7, `ReceiveSession::start_redundant`; see "Receiving on two
  networks"). Groundwork, not reachable by users: an SRTP transform with
  key management (feature `srtp`, off by default).
  `fuzz/` has a `cargo fuzz` target for each network parser.

What changed in 0.1.0-beta.1 (`paradiso-proto` and `paradiso-dns` are
released with it, as 0.1.0-beta.1; crate by crate in
[CHANGELOG.md](CHANGELOG.md)):

- Breaking, `paradiso-proto` (since 0.1.0-alpha.4): 16 public types are
  `#[non_exhaustive]` (`Encoding`, `Message`, `RtpError`, `RtpPacket`,
  `RtspError`, `Response`, `SapError`, `SapPacket`, `Limit`, `LeftOut`,
  `Origin`, `Connection`, `Attribute`, `Media`, `Sdp`, `RefClock`): a
  `match` on an enum needs a wildcard arm, and a struct is no longer
  built by literal outside the crate. `missing_docs` is denied.
- Breaking, `paradiso-dns` (since 0.1.0-alpha.3): 4 public types are
  `#[non_exhaustive]` (`SocketPlan`, `Received`, `DnsError`,
  `RecordData`), with the same consequences. `missing_docs` is denied.
- Both crates are frozen from this release: a further break needs a new
  minor version ([docs/stability.md](docs/stability.md)).
- `paradiso`, `paradiso-audio` and the `paradiso` command: the changes
  since 0.1.0-alpha.5 are listed under "Changes" in
  [CHANGELOG.md](CHANGELOG.md).

What changed in 0.1.0-alpha.4, for a user of the library:

- Breaking: `SendConfig` is non-exhaustive and is made with
  `SendConfig::new(name, channels)` (the group and session id derived as
  before, port 5004, PTP domain 0), then changed field by field. It has a
  new field, `session_id`: a caller that keeps one keeps its stream's
  session across restarts from the same address.
- Breaking: `SendSession::open` refuses a PTP clock that is not locked,
  or that follows another domain than the stream asks for
  (`send_session::check_clock`). `SendError` is non-exhaustive, with new
  reasons for these, for a session id of 0 or past 32 bits, and for a
  capture source that cannot read its buffer.
- `SendSession::leave_announced` lets a stream go without withdrawing it,
  for a newer session of the same stream that replaces it.
- `capture::CaptureSource` sends a pick of a sound device's input
  channels, in the order picked; `paradiso_audio::Input` captures every
  channel of an input device for it. `paradiso send --input` uses them,
  with unchanged output.
- `net::link_kind` says whether the interface holding an address is on
  Wi-Fi, wired, absent or unknown, following bridges, bonds and VLANs
  down to the device on Linux.
- `PtpService::domain`; `CaptureReader` is `Clone`.

What changed in 0.1.0-alpha.5 (with `paradiso-proto` 0.1.0-alpha.4 and
`paradiso-dns` 0.1.0-alpha.3; crate by crate in
[CHANGELOG.md](CHANGELOG.md)).

For a user of the library, receiving (nothing is removed or changed in
meaning):

- `delivery`: a playout counts every device frame it hands to the card
  once, as audio or as silence, whatever the block size and however far
  ahead the resampler reads, and logs each run of silence with its start
  (device frame, local time, stream timestamp), its length in device
  frames, how many of its stream frames had come (late) and how many were
  missing when it ended, and a cause: not started, packets missing,
  packets late, playout jumped, sender restarted, stopped, waiting for
  the stream's description (see the next item). The totals
  count the runs of at least 20 ms (or a threshold the host sets), and
  the stream frames that came after they were played as silence. The
  audio thread writes it without a lock or an allocation; the last 64
  runs are kept, and a reader that falls behind is told how many it
  missed. `Playout::delivery`, `render_timed`, `deliver_silence`,
  `end_silence` and `with_long_run_threshold`; for a feed,
  `PlayerStats::delivery`, `silence_runs` and `delivery_log`. How to
  count dropouts from it is in the `delivery` module's documentation.
- `receiver::ReceiveCounts`: loss told from a sender's restart (new SSRC,
  new sequence base, timestamps that jump; an outage of any length is
  loss), stragglers of the stream before a restart, duplicates, resets,
  and packets kept that came after their audio was played.
  `ReceiveSession::counts` and `counts_reader` read them without the lock
  the receiving thread takes for each packet; `stats` still works and
  takes it.
- `ReceiverStats::lost` and `reordered` are counted as before, which is
  wrong across a sender restart (a jump of the sequence numbers counts up
  to 32,767 lost, or, backwards, every packet as reordered and the loss as
  0) and for duplicates; their documentation now says so.
  `PlayerStats::underrun_frames` is, as before, frames read before they
  arrived, not frames played as silence; `gaps` counts runs, not time.
- `playout::FrameSource` has five new methods, each with a default, so a
  source that has only `read_frames` builds and plays as before (its
  frames all count as audio). The ring has `RingReader::read_marked`,
  `arrivals`, `arrived_late_frames`, `mark_played` and `restarts`, and
  `RingWriter::note_restart`, `note_late` and `played`.
  `Receiver::reset` now counts as a restart.
- A sender that restarts on a new media clock offset (a device whose port
  was reset comes back with timestamps up to half a day from the old
  offset's) is played again, where it was played as silence for good.
  The new `anchor` module holds the rule: every packet's transit beyond
  1 s (or the read-behind and 1 s, for a stream read further behind),
  either way, for 1 s of arrivals and at least 32 packets, with the PTP
  clock locked and its generation unchanged, makes the timestamps
  impossible; the session then holds playback, reads the description
  again from where it came from (new module `redescribe`: the next SAP
  announcement, or RTSP DESCRIBE again within 3 s in all; one given
  once, as a file, is not read again and playback stays held until the
  timestamps agree with it), and re-anchors on the new offset
  (`ReceiveSession::anchor`, a read-only `MediaAnchor` read without a
  lock by the sound card's callback; its one `AnchorWriter` stays with
  the session). An announcement is acted on only from the address the
  stream's packets come from. A changed offset is taken only while
  playback is held, or in the minute after a sender restart when the
  newest packet is impossible at the old offset and possible at the new;
  a description that changed in format, channels, rate, packet time,
  payload type, address or PTP domain ends the session
  (`ReceiveSession::ended`) rather than play the stream as something it
  is not, but only when the stream is seen to fail the old one: held, or
  stopped for a second (as when every packet is refused, another payload
  type or size, or goes to another address; refused packets alone are no
  sign, as anyone can send them); a stream seen to stop has its
  description asked for again, at most once in 5 s however often it
  stops. Otherwise a change is said, at most once a minute, and ignored,
  so that no forged announcement, even after a forged restart, can stop
  or shift a stream that plays well. One that names another kind of
  reference clock (a device not yet locked after a reboot) is waited
  out. What it noticed is in
  `ReceiveSession::events` (`ReceiveEvent`, each a plain sentence),
  including a line a minute while held and a plain one after 5 minutes.
  New: `ReceiveSession::start_described` and `start_timed_by` (`start` is
  `start_described` with a description given once), `Browser::find_described`,
  `anchor::{MediaAnchor, AnchorWriter, Anchor, ReceiveEvent, RestartKind,
  SourceKind}`, `redescribe::DescriptionSource`, `FeedState::anchor_to`,
  `Output::add_anchored`, `start_playback_anchored`,
  `PlayerStats::take_late_beyond_ms`, `last_resync` and
  `last_resync_detail` (`ResyncDetail`) in `paradiso-audio`, `Playout::resync`, `deliver_held` and `last_resync`
  (`playout::{Resync, ResyncRule}`: which rule made a resync),
  `LinkOffset::discontinuity` and `take_beyond_ceiling`,
  `net::is_interrupted`, `SilenceCause::AwaitingDescription` (silence
  while held, a run of its own) and `OpenSilence::waiting`.
  `ReceiveSession::media` now gives the offset in use.
- Receiving after the machine slept (with `paradiso::sleep`): a session
  timed by PTP reads the record of sleeps its PTP service reads. On a
  sleep the gap in the stream is the sleep's (`ReceiveCounts::slept`,
  `Receiver::note_sleep`; not lost, not jitter, not a restart by itself),
  playback is held (`SilenceCause::Sleep`, `OpenSilence::asleep`,
  `Playout::deliver_asleep`, `MediaAnchor::asleep`,
  `AnchorWriter::watching` and `checked`) until the PTP service has acted
  on the sleep and is locked again, and then 8 packets in a row settle it
  at once: their timestamps agreeing, playing again (one resync); a sender
  that restarted meanwhile on a new offset, impossible: held and the
  description asked for, as on a restart. Events `ReceiveEvent::Slept`
  and `CheckedAfterSleep`. Tested with a faked sleep on loopback only; no
  real suspend has been tried. The gap counted as slept is the first one
  after the sleep was noticed (packets queued before it, read after it
  and stamped with the read's time, do not end it), or none if the stream
  continues without one for more than a second after it was noticed (a
  short sleep the socket's buffer absorbed), or a restart.
- The network interface going away and coming back (`paradiso::link`):
  whatever keeps a multicast membership (a receive's stream group, the
  SAP group of its description watch and of `Browser`, a `PtpService`'s
  two ports) looks at most once a second whether the interface's address
  is still the machine's (`link::interface_present`, the system's address
  list); it is said gone only when two looks in a row miss it, the second
  a quarter second after the first (`link::CONFIRM_NS`), and nothing is
  left then (the system left with the interface; a look that was wrong
  leaves the stream playing); back, the group is left and joined again
  (`link::Membership`, `LinkWatch`). A join again that fails makes the
  receive's health `Failing` with why (`Membership::join_failure`), and
  is tried again a second later. A receive meanwhile holds playback
  with silence of its own cause (`SilenceCause::InterfaceAway`,
  `OpenSilence::away`, `Playout::deliver_away`, `MediaAnchor::away`,
  `AnchorWriter::set_away`), counts the gap as `ReceiveCounts::away`
  (`Receiver::note_away`; not lost, not slept), and says
  `ReceiveEvent::InterfaceGone` and `InterfaceBack`. A send learns of it
  from its sends failing as from a vanished interface, two in a row at
  least (`link::is_gone`: `ENETDOWN`, `ENETUNREACH`, `EADDRNOTAVAIL`,
  `ENODEV`, `ENXIO`, `EHOSTUNREACH`; one alone is a failed packet): it
  keeps its time, holds its packets
  (`SendSession::interface_away`, `away_packets`, `away_times`) and,
  once a send goes out again, announces the stream again from the start
  of its schedule. `PtpService::interface_away` and `interface_rejoins`.
  Tested on loopback with a hook that makes the address read as gone and
  its sends fail (`link::set_away_for_test`, behind `test-hooks`). Not
  proved without hardware: that a real adapter pulled and put back
  drops the memberships, which of those errors its sends give, and that
  the address list changes. Not seen: a cable pulled with the address
  kept (the memberships stay, the stream comes back by itself, its gap
  counted lost), an interface back with another address (start the
  session again), a loss and return within a second.
- `ReceiveSession::realtime`: whether the receiving thread was given
  real-time scheduling, as a send's thread asks for it (time-constraint
  on macOS, `SCHED_FIFO` on Linux); `paradiso receive` says a refusal.
- `net::local_now_ns` on Linux is now `CLOCK_MONOTONIC` as the system
  reads it (it was counted from the process's first use), so that another
  program or a card's driver reading that clock shares Paradiso's; macOS
  already gave `CLOCK_UPTIME_RAW`. Elsewhere it is still counted from
  first use. Only differences ever meant anything.
- Behaviour change, `LinkOffset`: late audio no longer raises the offset
  when the run was later than its ceiling (no offset could cover it; it
  plays as late silence, and `take_beyond_ceiling` says how late), when
  more than twice the audio played arrived during it (a backlog read at
  once after a stall), or in the 500 ms after `discontinuity` (a feed
  calls it when the stream restarts or is re-anchored, which also undoes
  a raise from late audio whose run ended within the stall or the hold).
  Steady lateness raises it as before.
- Behaviour change: a socket read cut short by a signal (`EINTR`) is made
  again by `net::recv_timestamped` (and so by the receiving session and
  the PTP service), within what is left of the socket's read timeout, and
  the SAP and multicast DNS listeners treat it as a timeout; it was
  reported as a failure of the network. `ravenna::describe_url`'s
  timeout now bounds the whole exchange, not each read.

Behaviour change, `net::link_kind`: it now says `Wired` only on evidence,
and `Unknown` where it said `Wired` before for every interface on Linux
that is not, or is not built on, a real network card: loopback, tunnels
and VPNs (tun, WireGuard, PPP), tap, veth and dummy devices, bridges with
no ports or with any virtual port (container and VM bridges), bonds with
no members, VLANs on any of these, and phone tethers on `rndis_host` or
`ipheth`, Thunderbolt host-to-host links (`thunderbolt-net`), WWAN
modems (`qmi_wwan`, or any interface whose DEVTYPE is `wwan`), USB gadget
and Bluetooth links (a heuristic: a tether on `cdc_ether` still reads
`Wired`); DEVTYPE `wlan` reads `Wireless`. On
macOS it says `Wired` only for an `en` interface of the Ethernet media
type; a bridge (the Thunderbolt Bridge too), `utun`, `awdl`, `llw`, `ap`,
`anpi` and any interface reporting no media read `Unknown` (by reasoning,
not yet run on a Mac). A host that refuses to send on a link that is not
wired now refuses these.

For a user of the library, sending (nothing is removed or changed in
meaning):

- `SendSession::send_next` allocates and frees nothing and takes no lock
  that another thread can hold, once the first packet has gone: the SAP
  announcement and the description are written into buffers made by
  `open` (sized for the largest description the stream can have; one that
  would not fit is not announced and is counted, `announcement_overflows`),
  the clock is read with `PtpService::try_clock`, and the grandmaster with
  the new `PtpService::try_status_snapshot`, on every packet: the
  service's own threads publish it (a `StatusSnapshot`: grandmaster,
  domain, locked, serving, generation) in a lock-free snapshot at the end
  of each pass that changes it, so a grandmaster change is seen about 3 ms
  after it happens (derived: the timer's 2 ms pass and a 1 ms packet),
  where it was up to two seconds. A session starts no thread of its own
  now (the interim `paradiso-grandmaster` thread, one per session with a
  clock service, is gone), and `open` no longer fails for a thread. Its
  documentation lists the system calls it
  makes. `SendSession::announced` counts announcements. New:
  `StreamInfo::write_sdp`, `sap::write_header`, `sap::set_deletion`,
  `sap::id_hash_of_bytes`, `sap::HEADER_LEN`.
- The session version in a stream's `o=` line rises with every open of the
  same session (same id from the same address) in a process and with each
  change of grandmaster (above every version another open stream of the
  session announced, too), and the SAP message id hash, made from the
  description, changes with it. Two opens in the same second announced
  the same version before (a receiver that caches by version could take
  the second for the first); now they are one apart. The first version of
  a session in a process is, as before, the TAI time in whole seconds;
  after it, versions are unique for a session in a process and strictly
  rising (each taken by one atomic add, so an open and a grandmaster
  change cannot share one), and none is below a version this process has
  announced and forgotten, even if the system clock is set back.

For a contributor, testing: the tests that send real multicast
(`crates/paradiso/tests/sessions.rs`, and one in `receive_session.rs`) used
the first network interface with an address, and so sent announcements and
audio to 239.69.250.x on a real network. They now use the loopback
interface, after checking that multicast works there (else they print
`skipped: set ANYWAY_STREAM_TEST_INTERFACE` and return), or the interface whose
IPv4 address is in `ANYWAY_STREAM_TEST_INTERFACE`; see
`docs/hardware-testing.md`. `a_stream_is_withdrawn_once_however_it_ends`
no longer depends on its first packet being sent on time (see the commit).

For a user of the library, PTP (serving when alone):

- Breaking: `ordinary_clock::ClockConfig` and `ClockStatus` are
  non-exhaustive. Make a `ClockConfig` with `ClockConfig::last_resort`
  (priority 255/255, for serving only when nothing else does),
  `ClockConfig::preferred(domain, identity, priority1, priority2)` or
  `ClockConfig::follow_only`, then change fields. New fields:
  `utc_offset_valid` (whether currentUtcOffsetValid is announced) and
  `sequence_seed`. `ClockStatus` gains `generation` (up by one on each
  step of the time given) and `not_serving`, with `serving()`.
- `OrdinaryClock::events(&mut cursor)`: `PtpEvent`s (serving, following,
  locked, master lost, slewing, time stepped, not serving), numbered and
  timed. Yielding to a master within 1 ms (`SLEW_LIMIT_NS`) slews at
  100 ppm (`SLEW_RATE`); beyond, the time steps once.
- Breaking: `proto::ptp::PtpError` is non-exhaustive, with
  `TimestampOutOfRange` for a used timestamp past `MAX_SECONDS`.
- Behaviour: a clock listens 6 s before serving; a better master must
  qualify (two Announces within four of its intervals, judged by the
  longest of its stated, our own and its recent measured intervals)
  before a serving clock yields (a follower switches on its first
  Announce, as before); masters time out as before (four stated
  intervals, at least 6 s), or later if the largest of their last four
  measured gaps is longer (a dead master can then be held up to 64 s,
  see the limits), and a qualified clock still announcing is followed
  at once; a clock that could serve and has lost its master
  waits before serving while a better clock heard lately may still be
  there (`NotServing::HeardBetterClock`, up to 64 s); Announces 255 or more
  steps removed are ignored; a clock that hears a twin using its
  identity stops serving while it hears it. Limits are listed on
  `ClockConfig::last_resort`.
- `ordinary_clock::NotServing` gains `Wireless` and `UnknownLink`, and
  `ptp_service::Serve` (`Never`, `IfAlone`, `Prefer { priority1 }`) says
  whether a clock may serve: serving when alone only on a link
  `net::link_kind` reads as wired, by preference or when alone.
- `ptp_service::PtpConfig` (made with `PtpConfig::serve_if_alone`,
  `follow` or `prefer(domain, priority1)`; fields `domain`, `serve`,
  `identity`, `own_time`; non-exhaustive) and
  `PtpService::start_with(interface, config)`. The link's kind is read
  once, at start; a link that refuses serving leaves a clock that
  follows, and `PtpService::status` says why in `not_serving`
  (`Wireless`, `UnknownLink`; `FollowOnly` for `Serve::Never`). A clock
  of last resort takes an identity unique to the run unless given one (a
  preferred clock still takes the card's), so two programs on one card do
  not clash. It serves the system's TAI by default (`own_time` to give
  another), and announces the UTC offset as valid only when the kernel
  says the system clock is synchronised (Linux with glibc, macOS).
- `PtpService::events(&mut cursor)`: the clock's `PtpEvent`s, as
  `OrdinaryClock::events` gives them.
- `PtpService::link()`: the link's kind as read at start.
- `ClockStatus::follow_ups_withheld`: Syncs a service sent with no
  Follow_Up because the send call took over 200 µs, which would have put
  up to half of it into a follower's time (a two-step follower discards
  such a Sync).
- Behaviour, for any service: unicast replies leave with a time to live
  of 1, as multicast does, and an identity made up for a run is marked
  locally administered (and never a group address).
- `PtpService::start` and `PtpOptions` are unchanged in meaning: a
  `grandmaster` clock still serves at its `priority1` on any link,
  announces the UTC offset as valid, and takes the card's identity.
- Behaviour, for any clock that serves: a Delay_Req sent to this machine's
  own address (a hybrid follower's) is answered by unicast to its sender;
  one sent to the group is answered to the group, as before.
- Tests: `tests/ptp_master.rs` runs a serving and a following process on
  loopback (built with the `test-hooks` feature, which is for this
  crate's tests only; ignored; `ANYWAY_STREAM_PTP_TESTS=1 cargo test -p
  paradiso --features test-hooks --test ptp_master -- --ignored`): lock,
  offset, takeover without a step, and one yield to a better clock. CI's
  Linux job runs them.

For a user of the library, against hostile input (see
[docs/robustness.md](docs/robustness.md)):

- Behaviour, PTP: a master that goes on announcing but whose Syncs do
  not come (never, or no longer) gives no time and claims no lock: 8
  Sync intervals after the last (at least 2 s; 1 s intervals before its
  first), once an Announce shows it still there and one more Sync
  window passes. If no other qualified master is known it stays
  followed, its last fit held, not barred, and nothing serves in its
  place; its first Sync back locks again at once within 16 s. If another
  is known, that one is followed and this one barred 10 s, doubling on a
  repeat within 10 minutes, up to 60 s. Before, it was kept, and the
  follower went on saying it was locked on its old fit for as long as
  its Announces came. New (additive): `PtpEvent::NoSync { grandmaster,
  barred_ns }`, `ClockStatus::no_sync`. A master whose Announces stop
  with its Syncs is lost at the Announce time-out as before.
- Behaviour, PTP: a better clock must qualify (two Announces within four
  of its intervals) before it displaces the master followed; 0.1.0-alpha.4
  switched on its first Announce. With no master followed, the first
  heard is still followed at once.
- Behaviour, PTP (make before break): a better master that qualifies
  while the master followed is healthy waits for its own first Sync
  (with its Follow_Up) before it is followed; meanwhile the old master
  stays the parent and keeps the lock. One whose Syncs never come is
  barred with no loss of lock; one that syncs is locked about 1 s after
  its first Sync at 8 a second.
- Behaviour, PTP serving: after three Follow_Ups in a row withheld for
  slow Sync sends, the next is stamped if its send took at most 1 ms
  (500 µs off at most), never if slower: so followers do not take a
  server whose sends take up to 1 ms for one that sends no Sync, and no
  stamp is off by more than 500 µs. New:
  `ClockStatus::follow_ups_withheld_beyond_run`, those withheld past the
  run of three.
- Behaviour, PTP: a full table of foreign masters (16) pushes out one
  that has not qualified before one that has, so a flood of new
  identities cannot push out a backup master; at most two signs of an
  identity twin are kept (a flood of forged Announces grew the list).
- Behaviour, `paradiso-proto` (its next release): `Sdp::parse` refuses a
  description of more than `sdp::MAX_MEDIA` (16) media sections or a
  name longer than `sdp::MAX_NAME_LEN` (1024 bytes); `Sdp::streams`
  leaves out a stream above `sdp::MAX_SAMPLE_RATE` (384 kHz, so
  RAVENNA's DXD rates are taken) or whose receive buffer would pass
  `sdp::MAX_RING_BYTES` (64 MiB: 256 channels at 48 kHz, 32 at 384 kHz),
  and `Sdp::left_out` (new) gives those; it takes 1 ms for a packet time
  over 1 s. `rtsp::Response::parse` refuses a `Content-Length` that
  overflows (it panicked in a debug build). New: `paradiso_proto::text`
  (from `paradiso-dns`), to show text from the network.
- Behaviour, display: names and text from the network are shown escaped
  by `StreamInfo`, `RefClock`, `SdpError`, `SessionKey` and both DNS name
  types, and in every line the command prints (control characters, the
  8-bit CSI, bidirectional overrides; see docs/robustness.md). Fields
  keep the raw text; `--receive` matches it, or the escaped form printed.
- Behaviour, `paradiso-dns` (its next release, 0.1.0-alpha.3) and so
  `paradiso_proto::text`: `text::is_hidden` also takes the characters
  that print as nothing (zero-width, soft hyphen, byte order mark,
  invisible operators, tags, variation selectors) and the bidirectional
  marks, so two different names never print alike; DNS names escape
  them too (see docs/robustness.md).
- Behaviour: `--receive NAME` (and `Browser::find`, `find_described`,
  `Directory::find`) no longer takes the first stream that contains the
  text: an exact name (raw or escaped, ignoring case) wins, and if more
  than one contains it the command refuses and lists them with their
  addresses (`Browser::choose`, new, gives `Ambiguous`, its candidates
  read by `Ambiguous::candidates`); `NAME@ADDRESS` picks the sender when
  no stream is named exactly the whole text; one stream found by SAP and
  as a RAVENNA session is one choice, from SAP; `paradiso card` says
  when a receive's name is ambiguous. Card channel names made from a stream's name blank
  the same characters as controls, and a given name holding one is
  refused.
- Behaviour: the SAP directory also holds at most
  `discovery::MAX_DIRECTORY_BYTES` (4 MiB) of descriptions (a new
  version of a held session that does not fit removes the old one); the
  RAVENNA browser that asks a DNS server holds at most
  `ravenna::MAX_ENTRIES` sessions and only the addresses of hosts they
  are at (`Browser::dropped` counts what was left out). A stream over a
  limit is said: `StreamEvent::LeftOut` (a new variant),
  `Browser::left_out`, and `discover` prints it marked `!`. New fields:
  `discovery::Session::left_out`, `RavennaSession::left_out`.
  `ReceiveSession` also refuses a stream over the SDP limits.

For a user of `paradiso-dns` (additive; not yet used by anything here,
and not yet run against a real network):

- `browser::Browser`: a sans-IO DNS-SD browser (RFC 6762/6763) over
  IPv4. It browses service types (and subtypes) on interfaces, resolves
  each instance's SRV, TXT and A records, refreshes them by their TTL,
  and reports `Found`, `Updated` and `Lost`. Time is passed in and
  packets are handed out, so the host owns sockets and timers. Every
  table and queue is bounded by `BrowseLimits` (3.46 MB at the
  defaults, 54 KB with `small()`), and senders cannot hold the
  resolution places. Not done: the RFC 6762 SHOULDs §7.3 (duplicate
  question suppression) and §10.5 (passive observation of failures),
  §10.4 (reconfirmation), IPv6/AAAA.
  The new `sd` module has `ServiceType`, `IfIndex`, `Transmit` and the
  mDNS port and group.
- `responder::Responder`: a sans-IO multicast DNS responder for DNS-SD
  services (RFC 6762/6763) over IPv4. It probes and defends the host
  name and each instance name, renames on a conflict, announces,
  answers (with additional records, NSEC, known-answer suppression,
  QU and legacy unicast), and says goodbye (`withdraw`, `shutdown`).
  Unicast replies are rate limited against reflection; conflicts are
  paced by RFC 6762 §8.1 and a long-window rule per name. Every queue
  is bounded by `ResponderLimits` (428 432 bytes at the defaults,
  30 768 with `small()`), and no packet, limit or time makes it panic.
  One stated departure from RFC 6762 §9: a name it holds stays answered
  while a conflicting record is checked with fresh probes, and is given
  up only if they are contested, so that a forged packet a second
  cannot silence a host. Not done: RFC 6762 §7.3/§7.4 (duplicate
  question and answer suppression), §7.2 in part, QU probes, §8.4's
  update rate (the caller's), §17 fragmentation, several subtypes per
  service, IPv6/AAAA.

For a user of `paradiso-dns` and of RAVENNA discovery, the socket driver
(run on Linux loopback only, with a test hook; not beside a real system
responder, not on a real network; the macOS code compiled, not run):

- `driver::Mdns`, behind the new `std` feature (off by default; the
  crate still builds with no standard library without it): the browser
  and the responder on one IPv4 UDP socket on port 5353, shared with the
  system's responder (`SO_REUSEADDR`, `SO_REUSEPORT`; bound to the group
  on Linux, so that unicast to the port stays the system responder's),
  driven by one thread. `IP_PKTINFO` says which interface each packet
  came in on, `IP_MULTICAST_IF` which each leaves on, time to live 255;
  packets are taken only from interfaces in use and from the local link
  (RFC 6762 §11). Handles: `browse` (a `BrowseHandle` of events),
  `register` (a `Registration`: `update`, `unregister`, the current
  instance name, live or not), `stats`, `shutdown` (goodbyes, then the
  thread is joined: about 300 ms). Interfaces are listed again every
  5 s; loopback only when asked. Event channels are bounded and never
  block the thread. New dependencies of `paradiso-dns`, with `std` only:
  `socket2`, `if-addrs`, `libc`, pinned as `paradiso` already pins them.
- Behaviour change, `ravenna::RavennaBrowser::start`: it now browses
  with `paradiso_dns`'s RFC 6762 browser on that driver instead of its
  own socket and question timing. Its interface (`start`,
  `start_with_server`, `next_event`, the events) is unchanged; the DNS
  server path (`start_with_server`) and `ravenna::Browser` are untouched.
  What a user may see: the questions follow RFC 6762's schedule and
  known-answer suppression; a session is reported only once its TXT
  record is known too (RFC 6763 §6 says every instance has one); a host
  with several addresses is reported at the lowest instead of the one it
  spoke from; `start` fails at once (`AddrNotAvailable`) when no
  interface holds the address; and two devices listing one session name
  on one link (which RFC 6762 has them settle by renaming) are reported
  as one.

For a user of the `paradiso` command:

- `paradiso ptp`, `receive` and `send` now serve PTP time when they hear
  no master, as a clock of last resort (priority 255/255, which any
  configured clock outranks), on a wired link only: they listen 6 s,
  then serve the system's TAI, and yield to any real master that
  appears. `--no-serve` makes them only follow, as before. On Wi-Fi, or
  a link whose kind is not known, they only follow and say why.
  `--grandmaster` is now refused on Wi-Fi and on a link not known to be
  wired (it follows instead), and its clock announces the UTC offset as
  valid only when the system clock is synchronised. `card` is unchanged
  (its own session starts its PTP) and refuses `--no-serve`.
- The PTP line that `paradiso ptp` prints each second, and that `receive`
  and `send` print on locking, ends with what this machine does, in
  brackets: `(serving)`, `(following; serves if the master goes)`,
  `(serves if no master is heard)`, or `(not serving: <why>)` /
  `(following; not serving: <why>)`, the reasons being `--no-serve
  given`, `the interface is on Wi-Fi`, `the interface is not known to be
  wired (it is loopback, a tunnel or VPN, ...)`, `no interface holds this
  address...`, an identity clash, or a better clock heard lately. While waiting for a lock, `PTP: listening
  for a master...` says `(not serving: <why>)` when it will not serve.
  The line `send` repeats each second, and `card`'s, are unchanged.

- `paradiso discover` counts RAVENNA sessions by name and device address
  (two devices that list one name count twice, and one withdrawing leaves
  the other counted); it counted by name alone. The text of its lines is
  unchanged.
- `paradiso send` says when packets fail to send: its status line ends
  with ` | N packets failed to send` (`1 packet` for one) once any have
  (nothing is added before), the exit summary gains a line `N packets
  failed to send.` (`1 packet failed to send.`; `All N packets failed to
  send.` or `The 1 packet failed to send.` if none were sent), and the command exits with status 1
  and an error when every packet failed. It said nothing, and exited 0.
- `paradiso receive` says, once for each change, when reading from the
  network starts failing (`Reading from the network is failing: ...`),
  works again (`Reading from the network works again.`), or the receiving
  thread has ended (`The receiving thread has stopped; no more packets
  will arrive.`), on standard error. It read none of this before.
- `paradiso receive` says what was really played, from the library's
  exact counts (`PlayerStats::delivery`, `silence_runs`, and
  `ReceiveSession::counts`; see the `delivery` module's "Counting
  dropouts"). Nothing the status line said is changed or moved: this is
  added at its end, each second, as ` | played audio 925.0 ms, silence
  75.0 ms (packets missing 65.0 ms, packets late 10.0 ms) | dropouts of 20
  ms or more 1 (65.0 ms) | packets lost 2 late 1 duplicate 4 | sender
  restarts 1`: the audio and the silence given to the sound card in that
  interval, the silence split by cause (only causes with some), silence
  under way (`, silence under way 7.0 ms`, when a run has not ended), the
  dropouts that ended (runs of silence of at least the library's
  threshold, 20 ms, not counting start-up silence) with their total time,
  and the packets the receiver counted lost, late and duplicate and the
  sender restarts, as differences over the interval (the old `lost` and
  `late` of the line stay totals). A run of silence is counted whole in
  the interval where it ends, so one line can show more silence than the
  interval is long (a 3 s dropout ending in a 1 s interval shows 3000
  ms). The lost figure is signed: the receiver's `lost` goes down when a
  packet counted lost turns up late, so an interval can say `lost -2`;
  the figures of the lines and the last line add up to the totals, the
  packets missed while the machine slept (`slept N (X s)`, said only when
  there were any, and a run of silence still under way at exit after a
  sleep, counted as `the machine slept`) included, and likewise those
  missed while the network interface was away (`missed away N (X s)`,
  and `the network interface was away`). The
  playing part is left out when nothing is played (no `--play`); the
  packet part is always there. On standard error, each dropout gets a
  line as soon as it ends (the log of runs is read on every pass of the
  loop, not once a second), `Dropout at 12.500 s: 45.0 ms of silence,
  packets missing.`, the time in seconds since the loop that reports
  began, not since playing began (the cause is one of `not started`,
  `packets missing`, `packets late`, `playout jumped`, `sender
  restarted`, `stopped`, `waiting for the stream's description`, `the
  machine slept`, `the network interface was away`), and `N runs of silence were not listed: ...` if
  the log was overwritten before it was read (the counts still include
  them). At exit, a last line for the part of an interval since the last
  status line (`Last 0.4 s | played audio ...`), on standard output, then
  a line of totals on standard error: `Played: 58.0 s of audio and 2.0 s
  of silence (...); 2 dropouts of 20 ms or more, 1850.0 ms in all; packets
  9 lost, 3 late, 0 duplicate; sender 1 restart.` A run of silence still
  under way at exit (the sender stopped, and the command ended later) is
  counted in it, as `stopped`, and as a dropout if it is one, said so:
  `... 10000.0 ms in all (1 still under way at exit); ...`. Without a
  sound card the line is `Counted: packets ...`. The status line has no
  documented format in this README before this; there is no
  machine-readable mode. New: `Player::device_rate` in `paradiso-audio`.
- `paradiso receive` follows a sender that restarts on a new media clock
  offset (see the library's `anchor` above). On standard error it says
  each restart and how it was told (`The sender restarted: a new
  SSRC.`), `warning: the stream's timestamps no longer agree with its
  description: packets arrive -40000.000 s from their time with PTP
  locked. Playing silence instead of reading them.` (figures here are
  illustrative), where it waits for the description (`Waiting for the
  stream's new description: its next SAP announcement (they repeat about
  every 30 s; ...). Silent meanwhile.`, or the device asked again over
  RTSP; for `--sdp`, that the description cannot be read again and what
  to do), `Still silent after 60 s, waiting for ...` once a minute, after
  5 minutes that the announcements no longer match the stream it started
  from and to receive it again, `The stream's description changed: media
  clock offset A → B.`, and `Re-anchored on media clock offset B after
  1.3 s: playing again.`. Announcements it ignores are said, at most once
  a minute (`A description of the stream with encoding L24 → L16 was
  heard while it plays well, with no sender restart: ignored.`, `N
  announcements of the stream came from ..., not from its sender ...:
  ignored.`). The silence held meanwhile is counted as `waiting for the
  stream's description`, in the status line's silence, its `silence under
  way` (with that cause in brackets), the dropout lines and the exit
  totals, which still add up; a WAV file or recording card gets silence
  then, not audio read at the old offset, and the `Done:` line says how
  much (`(N s of it silence, waiting for the stream's description)`).
  The `Done:` line gives the audio received (the packets times the packet
  time) and, apart from it, the run's length: `Done: 597000 packets, 0
  lost, 0 too late, 0 reordered; 597.0 s of audio received, in a run of
  600.0 s.` for a sender that stopped 3 s before the end (it said 600.0 s
  of audio before). A
  description that changed in format ends the command with the change
  named and exit status 1. It also says what the PTP clock does, in the
  `ptp` command's words (`PTP: locked to ...`, `PTP: lost grandmaster ...`,
  `PTP: following ...`, `PTP: time stepped by ...`, the slews of a new
  grandmaster, and `PTP: resumed after sleeping ...`); after a sleep the
  stream is held (silence counted as "the machine slept", the packets
  missed meanwhile as `slept`, not lost) until its timestamps are checked
  against the clock again; each counted resync of the player,
  at most a line a second, with the rule that made it (`Playback
  resynced: the last because the read position was +2.500 ms from where
  the clock says, beyond 2 ms for 3 blocks in a row (ahead 10.667 ms;
  callback +0.000 ms against its frames; clock model unchanged; correction
  -12.3 ppm).`: how far the callback's time moved against the frames it
  played since the block before, and whether the PTP clock model was
  republished since and how far it moved PTP time, to tell one from the
  other); and, at most every
  10 s, `warning: audio is arriving N ms late, beyond the 250 ms the delay
  can cover: ...`. `--link-offset-ms` takes 0 to 2000. The status line is
  otherwise unchanged.
- Documentation: `net::link_kind` on macOS has now been run with Wi-Fi
  alone and with the wired adapter alone (see `docs/STATUS.md`); tethers,
  tunnels, bridges and built-in Ethernet are still untried.

New tool, not published (`publish = false`): `paradiso-bench`
([tools/anyway-bench/README.md](tools/anyway-bench/README.md)). Two
machines on one network test each other: one runs `paradiso-bench listen
--interface <addr>`, the other `paradiso-bench run --interface <addr>
--peer <addr>`, which drives a plan (`quick`, `standard`, `soak`) over
one TCP control channel and prints one report: both PTP clocks on the
same grandmaster and how closely they agree, then a stream each way of a
test signal checked sample for sample (wrong, shifted, swapped and missing
frames told apart), what a player would have played as silence, the
packet counts of both ends, arrival and send timing, and each clock's
PTP events. PTP follows only unless `--allow-serve` (last resort,
255/255); peers only from the interface's subnet; without a token,
streams of at most 15 min and sessions of at most 60 min; a stream never
sent to a group heard announced over SAP. Run on loopback, and its
standard plan between Linux and macOS over a wired link, every step
passing. For it, the library gains, additively:
`ReceiveSession::start_from`, which takes a stream's packets from one
source address only, and `ReceiveSession::foreign_packets`, which counts
the rest it left out; `net::recv_timestamped_from`, a timestamped receive
that also says who sent the datagram; and one test-only hook, behind the
`test-hooks` feature, `SendSession::drop_next_packet_for_tests`, which
counts a packet as sent and does not hand it to the network.

| Crate | What it is |
|---|---|
| `crates/anyway-stream-proto` | Wire formats with no I/O: RTP, L16/L24/L20 and Anyway Stream's F32 PCM, the ST 2110-31 AM824 subframe layout, SDP (with the RFC 7273 clock attributes), SAP, PTPv2 messages, RTSP DESCRIBE, and multicast DNS (`dns`, re-exported from `anyway-dns`) |
| `crates/anyway-dns` | DNS and multicast DNS messages for DNS-SD discovery (sections apart; A, AAAA, PTR, SRV, binary TXT, NSEC, other types kept as bytes; compression; the probe tiebreak), with no I/O, no dependencies, `no_std` with `alloc`; a DNS-SD browser and a multicast DNS responder as state machines; and, with the `std` feature, a thread that drives them on sockets; its own version line, 0.1.0-alpha.2. Shared by RAVENNA discovery here and AES70 discovery in Primo Mobile |
| `crates/anyway-stream` | The engine: PTP ordinary clock (follower and grandmaster), clock model, receiver, packetizer, SAP directory, RAVENNA session browser, discovery of both as one library type (`browse`), clock-locked sound card playout and capture, plus sockets and real-time threads, and a session each for receiving and for sending a whole stream whose health can be read (`receive_session`, `send_session`) |
| `crates/anyway-stream-audio` | Sound devices through the system's audio API (cpal): lists them, plays a received stream on one, captures one for sending. `Output` runs a `Mixer` on a device (several feeds, each on chosen channels; `start_playback` is one feed on one). What it plays is guarded on the way to the card (`anyway_stream::output_guard`): clamped to the card's full scale, samples that are not numbers silenced, both counted (`Output::guarded`) |
| `macos-driver/layout` (`anyway-card-layout`) | The layout of the Mac sound card's shared memory, shared by the plug-in and the program that owns it |
| `macos-driver/card` (`anyway-card`) | The library of the program that owns the Mac sound card: puts streams on the card's inputs and outputs and follows the network's clock (see [macos-driver/docs/sound-card.md](macos-driver/docs/sound-card.md)) |
| `windows-driver` | The Windows sound card's kernel driver (C, ACX/KMDF; not a crate). Stage 1, builds with the EWDK, gate-tested in a test-signed virtual machine: one render and one capture endpoint, a test tone, no link to the engine yet (see [windows-driver/README.md](windows-driver/README.md)) |
| `tools/anyway-cli` | The `anyway` command: `interfaces`, `devices`, `discover`, `ptp`, `receive`, `send`, `card` |
| `tools/anyway-bench` | `anyway-bench` (not published): two machines on one network test each other's PTP, sending and receiving, and print one report (see [its README](tools/anyway-bench/README.md)) |
| `tools/anyway-wincapture` | `anyway-wincapture` (not published, Windows): captures from the Anyway Card through WASAPI and measures the stage 1 test tone and every discontinuity against QPC (see [windows-driver/README.md](windows-driver/README.md), "Stage 1 gate checklist") |

## Trying it against hardware

Use a wired interface on the same switch as the devices (`anyway interfaces`
lists addresses; pass one with `--interface`). Dante devices need AES67 mode
switched on in Dante Controller.

`ptp`, `receive`, `send` and `card` serve PTP on a wired link whenever
this machine's clock is the best on the network, unless given
`--no-serve`: they announce priority1 250, priority2 128 and the clock's
true quality (clockClass 248, accuracy unknown). A computer's
free-running, software-timestamped clock is not more accurate than a
device's, so priority1 250 ranks it behind any clock announcing 249 or
less: the Dante AVIO in AES67 mode measured on our bench (249) or a
GPS-locked grandmaster left at 128 leads. A device announcing 251 or
more is led by a computer; at 250, quality, then priority2, then
identity decide, so a device there with a better quality leads.
Simulated in the library's tests; only the AVIO has been
measured. (From 0.1.0-alpha.5 to 0.1.0-beta.3 they served only as a
clock of last resort, priority 255, and `card` only with
`--grandmaster`.)

Every PTP message they send is PTP version 2.1 (IEEE 1588-2019:
minorVersionPTP 1, controlField 0); each command says so as it starts
(`PTP: sends version 2.1 (IEEE 1588-2019) ...`) and when it serves
(`PTP grandmaster (this machine) <id> (v2.1)`). Messages of version 2.0
(IEEE 1588-2008) and 2.1 are both heard, as IEEE 1588-2019 19.2 asks, and
the best clock leads whatever its version, which the library's tests
simulate with Anyway clocks sending 2.0 and 2.1, both ways round (they
do not exercise other makers' 2008 parsers). A 2008-only device has
followed our 2.1 messages with the 2008 controlField values. With
controlField 0, only our Delay_Req path to a 2008-only device is to be
tried (it has not run yet); a 2008-only device following our Sync,
Follow_Up and Announce with controlField 0 is untried. For older gear that drops 2.1 messages,
`--ptp-minor-version 0` (or `ptp_minor_version = 0` in `PtpConfig`,
`PtpOptions` or the card bridge's `BridgeConfig`) sends 2.0 with the
2008 edition's header values. The follower shows the version of the
master it follows, `(v2.0)` or `(v2.1)`. (Up to 0.1.0-beta.4, `card`,
the card bridge and `PtpService::start` sent 2.0.)

Under an SMPTE ST 2059-2 grandmaster, `--ptp-profile st2059-2` (for
`ptp`, `receive` and `send`; the default is `aes67`) follows by that
profile: domain 127 unless `--domain` says otherwise (0 to 127 only), a
master qualified by two Announces within four of its intervals before it
is followed, and dropped three to four of its stated Announce intervals
after its last Announce (three, and a random part of up to one, as IEEE
1588-2019 9.2.6.12 asks; log -3 to +1 taken as stated, no 6 s floor; a
shorter interval than the one held, or than the 1 s default for a master
just followed, only once stated in every Announce for a whole time-out).
It only
follows: `--grandmaster` is refused, and it never serves when alone.
Delay_Req goes, on average, no faster than the master allows and at most
8 a second, as under AES67. Its limits: tried only in simulation and on loopback
against this program's own clock; no ST 2059-2 grandmaster has been
tried, and the profile's management messages and its synchronization
metadata TLV are not read.

```
target/release/anyway ptp --ptp-profile st2059-2     # follow an ST 2059-2 grandmaster in domain 127
```

```
cargo build --release
target/release/anyway discover                      # streams announced over SAP or listed by RAVENNA devices
target/release/anyway ptp                           # follow the grandmaster
target/release/anyway receive "name" --wav out.wav  # record a stream, report its health
target/release/anyway send                           # announce and send a 1 kHz tone
target/release/anyway devices                        # sound card inputs and outputs
target/release/anyway receive "name" --play          # play a stream on the default output
target/release/anyway send --input                   # send the default input
target/release/anyway send --grandmaster             # also serve the PTP clock if nothing better does
target/release/anyway card --send "Anyway Mac@1-2" --receive "name@3-4"   # streams on the Mac sound card (macOS)
```

On a network that keeps multicast down, streams can be found without it:

```
target/release/anyway discover --dns-domain audio.example.com         # ask the DNS server for the sessions in a domain
target/release/anyway receive "name" --dns-domain audio.example.com   # the same, then receive one
target/release/anyway receive --rtsp rtsp://192.0.2.20/by-name/Mix    # no searching: ask the device itself
target/release/anyway receive --sdp stream.sdp                        # no network at all: a description on file
```

## Sending on two networks (ST 2022-7)

`anyway send` can send every packet twice, once on each of two networks,
as SMPTE ST 2022-7 describes (clause 6: the copies carry the same RTP
header and payload):

```
target/release/anyway send --interface ADDR_A --secondary-interface ADDR_B
target/release/anyway send --interface ADDR_A --secondary-dest GROUP_B   # two groups from one interface: for testing
```

The second form sends both copies out of one interface, onto one network:
it protects against nothing but a lost packet there, and is meant for
testing a receiver.

Each packet is built once, and the same bytes go out on the first leg and
then, right after, on the second. The stream is announced as one
description holding both legs, `a=group:DUP` with an `a=mid` of `primary`
and `secondary` (ST 2110-10 clause 8.5), and the same SAP packet goes out
on both networks, its origin the first leg's address. The second leg is
sent to `--secondary-dest` (default: a 239.69.x.y group from its own
address) on `--secondary-port` (default: `--port`). Legs alike in both
source address and destination are refused (ST 2110-10 clause 8.5).
Both legs go to multicast groups, or both to unicast addresses (a unicast
stream is not announced over SAP; give its receiver the description from
`--sdp-out`); one of each is refused. A unicast leg's socket is bound to
the leg's own address and held to its interface (`IP_UNICAST_IF` on Linux
and Windows, `IP_BOUND_IF` on macOS), so the two legs leave by their own
interfaces whatever the routes say; if the system routes both
destinations by one interface, `send` says so when it starts.

When one leg's sends fail, or its interface goes away, that leg alone is
held, counted and opened again; the other sends on, not held up by it. In a two-leg send both legs' sockets are non-blocking, so a leg
whose send queue is full drops that packet (counted as failed on that leg)
rather than hold up the other. A leg whose interface is gone has its
sockets opened again on the sending thread, after both legs' sends of a
packet, at most at the existing back-off (at once, then 1, 2, 4 s, up to
every 30 s): the next packet can leave late by the time the reopening
takes, but the stream's timing does not move, as with one leg. The status line ends with each leg's
packets sent and failed. In the library: `SendConfig::secondary` and the
`SendSession::leg_*` counts.

Limits, plainly:

- Tested on loopback only (two loopback addresses on Linux), the tests
  comparing the two legs' copies byte for byte, and, for two unicast
  legs, the source address of each leg's packets and the option holding
  each socket to its interface. That each leg's packets leave by its own
  card on a machine with two is not verified on hardware, nor the macOS
  and Windows forms of that option (built for, never run). No hardware has been
  tried, on one network or two, and no other maker's ST 2022-7 receiver:
  it implements ST 2022-7 and is tested Anyway Stream to Anyway Stream only.
- PTP runs on one interface, the first leg's (`--interface`); there is no
  `--ptp-interface` to choose another. Both legs name its grandmaster. If
  that network fails, the stream goes on from the last clock model on the
  second leg, free-running at this machine's crystal's error until PTP
  returns (tested on loopback with the master stopped and the first leg's
  sends failing).
- Receiving both legs and merging them is built in the library
  (`ReceiveSession::start_redundant`, Classes A and B of ST 2022-7
  clause 7), tested on loopback only; `anyway receive` does not take a
  second leg yet, and reads only the first section of the description, so
  it takes the first leg. See "Receiving on two networks" below.
- `anyway card` and the sound-card bridges send on one leg only.

## Receiving on two networks (ST 2022-7), library only

`ReceiveSession::start_redundant` receives one stream on two to four legs
and plays each packet from whichever leg brings it first (ST 2022-7
Annex A: copies are matched by sequence number and timestamp). A loss on
one leg is filled from another; a leg that stops, or whose interface goes
away, costs nothing while another brings the stream within the receiver
class's bound on the difference between the legs (clause 7, Table 1:
10 ms for Class A, the default, 50 ms for Class B). Each leg has its own
counts (`leg_counts`; ST 2022-7 Annex B), state and failure, and the
session says when a leg falls silent, comes back, is later than its class
allows, carries another stream, or when the stream is no longer protected.
A player should allow `RedundancyOptions::network_allowance_ms` (20 ms for
Class A, 60 ms for Class B) with `LinkOffset::redundant`, fixed at the
start: raising it once a leg fails would be the gap the second leg is
there to prevent.

Limits, plainly:

- Library only; the command and the sound cards do not receive two legs
  yet. Class C (450 ms) is refused, and the stream clock (`--stream-clock`
  in the command) is not yet tuned for a slower leg taking over.
- Tested on loopback only: two groups on the loopback interface, and two
  loopback addresses on Linux for one leg's interface going away. No
  hardware, no second network and no other maker's ST 2022-7 sender has
  been tried.
- The description is read again (SAP) on the first leg's interface only.
- Two legs at the same group and port must name sources that tell them
  apart (each leg's are read from its own media section, as RFC 7104
  section 4.1 writes them); the same group from the same source on two
  networks is refused.
- Two unicast legs on one port must each be sent to one of this machine's
  addresses, and not to the same one: each leg's socket is bound to its
  own. Two unicast legs to one address and port are refused even with
  different sources, as the system, not the source, picks which socket
  gets a packet. A leg described as sent to 0.0.0.0 is refused when another
  leg uses its port. On Windows a leg does
  not check the address each packet was sent to (the system does not say
  it there). Two multicast legs on one port are UNVERIFIED on Windows:
  whether it hands one group's packets to a socket that joined another
  on the same port is not yet checked.
- The network allowance is fixed by the class and is not raised: when
  the slower leg's transit, measured while both legs are first heard,
  needs more, the session says so once
  (`ReceiveEvent::NetworkAllowanceCapped`) and keeps the class's
  allowance, so that leg's copies may come too late to fill in. Measured
  only when the stream is timed by PTP.
- At the start the first stream heard is played, whichever leg brings
  it. A misconfigured leg heard first is the one played;
  `ReceiveEvent::LegsDisagree` names the leg played and the leg that
  disagrees with it.
- A leg that has never brought the stream (a misconfigured or unpaired
  sender: another SSRC, or the stream's SSRC with another timestamp
  base) is taken only after a run of at least 50 of its packets and
  50 ms of media with no leg bringing the stream between them. A pause
  or burst loss of the leg played shorter than that, at any packet time,
  does not move the stream to it. The limit, plainly: a foreign sender
  that both legs bring, or one leg bringing both streams while the other
  brings the foreign one, is taken once the leg played has been silent
  for the down time (10 ms, or 8 packet times if longer). A leg that
  brought the stream and then alone takes another timestamp base under
  its SSRC (re-patched to another sender) is taken as its sender
  restarting, as one leg alone would, once the leg played has been silent
  for the down time: this lasts until that leg is said to disagree (1 s
  held with nothing agreeing), or its interface goes away or its group
  is joined again (or joins for new sources); after that it needs the
  run. The same holds for one leg carrying two senders under one SSRC.
  After a degrade to such a leg, with the other leg back on the old
  stream, the stream moves between the two legs once per pause of the
  leg played (10 ms or longer), for as long as such pauses come less
  than a second apart. Another SSRC always needs the
  run, on any leg.
- Switch times, for 1 ms packets: a sender restart that both legs bring
  is taken by the merger as soon as no leg delivers the old stream (a
  new SSRC then still needs the receiver's 50 packets, as on one leg).
  A switch to a sender that only one leg brings, as when the other leg
  is cut, leaves a gap of about 100 ms: 50 ms of the merger's run and 50
  packets of the receiver's (96 ms measured on loopback). At 125 us
  packets the run is 50 ms (400 packets), then the receiver's 50 packets
  (6.25 ms): about 56 ms, where one leg alone would take about 6 ms.

## On a fresh Linux machine

- Building needs the ALSA development files (`alsa-lib-devel` on Fedora).
- PTP uses ports 319 and 320, which Linux reserves for root, and
  `send` wants real-time scheduling. Give the binary both:
  `sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway`.
  A rebuild removes it, so run it again after each build.
- The firewall must allow UDP 319-320 and IGMP
  (`sudo firewall-cmd --add-protocol=igmp`). Without IGMP the network's
  question about who still wants a multicast stream goes unanswered and the
  stream stops after about a minute.
- The PipeWire sound card needs `--features pipewire` at build time, with
  `pipewire-devel` and `clang-devel` installed: PipeWire 0.3.50 or later
  (the build stops with a plain message on an older one). Ubuntu 22.04's
  0.3.48 is reported to be below it (not checked here).

The rest (other ports, the checks to run, what to expect) is in
[docs/hardware-testing.md](docs/hardware-testing.md).

## State

Working and tested without hardware: every wire format, the PTP follower
against a simulated master, the receiver under loss and reordering, a
send → discover → receive loop on one machine, playing a received stream
on a real sound card, and a PTP-timed stream between two processes with
one serving as grandmaster. Sound card clocks are matched to the network
by reading at a steered fractional rate through a windowed sinc (96 taps
for a 44.1 kHz output, 64 for the others; flat within 0.01 dB to 20 kHz,
and what is left of a tone up to 20 kHz read at a drifting position below
-120 dBFS at 44.1 and 48 kHz), so no sample is ever skipped or repeated.
A source at about 1.84 times the card's rate or more (twice, or 44.1/48
of that) is first halved by halfband
filters (flat to 20 kHz, folding nothing below 20 kHz above -116 dBFS).
It reads 48 frames ahead of the play position (1.09 ms at 44.1 kHz,
1.00 ms at 48 kHz); a halved source more (`Playout::reach_ahead`: 1.47 ms
for a 96 kHz stream on a 48 or 44.1 kHz card, 1.54 ms for a 192 kHz one,
2.01 ms for 88.2 kHz, 2.08 ms for 176.4 kHz), which the delay to the card
includes.
The sound card's callback takes no lock: it shares the audio and the clock
with the network threads through atomics, so it never waits on them.
Sound cards with 16-, 24- or 32-bit integer samples work as well as float
ones (tried on one 32-bit card on Linux; 16- and 24-bit by test only).

On Linux, `anyway send --card` makes a sound card in PipeWire that
programs can play to and that runs at the network's rate, so nothing is
resampled while PipeWire's graph runs at the stream's rate (see the
formats below for another rate), and `anyway receive --card` makes one that programs can
record a stream from. Both are a first version behind the `pipewire`
build feature, tried on one machine. Capture into a stream
has been measured through the `send --card` card; a hardware input
(`send --input`) is not covered by that record: see
[docs/linux-sound-card.md](docs/linux-sound-card.md).

A stream can be received without PTP, which is what a laptop on Wi-Fi
needs: `anyway receive "name" --stream-clock` times the stream from its
own packets, following the earliest arrivals, and plays or records it at
a delay that is steady but not tied to the network's clock. It will not
play in step with other devices, and does not try to. The same clock is
used on its own account when a stream names no PTP clock, or PTP in
another domain than the PTP service given to the library
(`PtpService::domain`; `receive` starts PTP in the stream's own domain,
and the card bridge silences a stream in another), when no lock
comes, when the lock is too noisy to trust, or when the stream's
description says its media clock is the sender's own (`a=mediaclk:sender`,
ST 2110-10 clause 8.3: the sender's clock is not locked to the reference
clock, so no offset turns PTP time into its timestamps, whatever
`ts-refclk` it names). `receive` says which, and why, when it starts
(`Timing from the stream's own packets: its description says its media
clock is the sender's own (mediaclk:sender), not derived from PTP.`).
With `mediaclk:direct=` the stream is played by PTP at that offset, as
before. A `mediaclk` form Anyway Stream does not know is played from arrival
too, as `sender` is (`Why::OtherMediaClock`). A description with no
`mediaclk` line is played as `direct=0`, as it always was: ST 2110-10
and AES67 (clause 8.3 of each) oblige senders to include the line and
set no default for a receiver, so this is an interoperability choice for
senders that leave it out, not something either standard requires. A
stream whose description is read again (SAP or RTSP) and now says the
other kind is re-anchored the other way under the same rule as a changed
offset (from its sender, after a restart or while held: see
`crate::anchor`), and only if its packets agree: to arrival only if the
stream is held or its newest packets cannot be read at the offset in
use; to PTP only if the receive has a PTP lock it trusts (locked, jitter
low enough) and the packets can be read at the new offset (`Its
description says mediaclk:sender ...: played from its packets' arrival
from here.`, or `... derived from PTP again: played by PTP at media clock
offset N from here.`). Otherwise it is left as it plays and the change is
reported as ignored. `receive` does not start PTP for a stream not
clocked by PTP, so such a stream stays on arrival and says so; when it
is re-timed, `receive` reads it at the delay it would have used had it
started that way (`Now reading the stream N ms behind its clock.`), and
its status line follows. A stream found by name (SAP or RAVENNA) takes
its media clock from the description it was heard in. A unicast
description whose destination is not one of this machine's addresses is
received on its port all the same, and said at the start
(`ReceiveEvent::NotThisMachinesAddress`). Tested on loopback only, with a
stand-in sender and RTSP server; no device that sends `mediaclk:sender`
has been tried. Lost audio is faded at
its edges rather than cut, and counted. Tested by simulation (jitter,
bursts, bunched delivery, loss, a sender that pauses or steps) and across
real Wi-Fi from one device to one laptop's speakers: five minutes on
6 GHz with no packet lost, at a delay of 120 to 230 ms. It needs the 5 or
6 GHz band and an access point that sends multicast to each client
separately; see [docs/hardware-testing.md](docs/hardware-testing.md).
Runs of an hour, and measurement through it, are untried.

A stream timed by PTP is watched for a synchronisation failure: a sender
whose clock is not this network's PTP time, as when it follows another
grandmaster in the same domain (AES67 clause 8.2 lets a receiver take
such a stream; its PICS row 8.2-6 asks it to be ready for this). Each
packet's transit by PTP is taken (arrival on the PTP clock less its
timestamp's PTP time), and the smallest of each second kept. With a
common clock that floor is flat but for route changes; with a wrong one
it ramps. A failure is declared when, over a full history of 120 s, the
median of the slopes between seconds 30 apart is over 10 ppm and the
floor has moved more than 2 ms since the history began, the same way,
three seconds in a row. Slopes across a change of route (the floor
jumping more than 1 ms for three seconds) are left out, and nothing is
decided with fewer than 60 left. The history starts again when the PTP
time steps or relocks, the lock is lost or the grandmaster changes (then
nothing is counted for 60 s), when the sender restarts and when the
stream is re-anchored; a second during which the lock's jitter is over
1 ms is left out. At 50 ppm that is about 122 s, before audio is late at
a 10 ms allowance (about 200 s); a drift under 10 ppm is not reported.
These thresholds are provisional, chosen for a LAN and not yet measured
on wide-area paths (`anyway_stream::sync_watch`). On a failure, `receive`
says `Sync failure: the sender's clock runs -50.0 ppm from this network's
PTP time; played from its own packets from here, until its description
changes`, and plays or records the stream from its own packets with the
stream clock that has followed it beside PTP all along: one jump, no
silence while a clock settles. `--sync-failure report` says it and stays
on PTP. Back to PTP only when the sender gives a changed description, or
in the library when asked (`ReceiveSession::return_to_ptp`); never
because the clocks seem to agree again (and the call is refused while
the stream is held, without a trusted PTP lock, or when its packets do not
fit the offset). On the card bridge the receive session records the
failure, but the bridge does not yet surface it to its host, and does not
retime (`BridgeConfig::retime_on_sync_failure` is off by default), since
timed from its packets a receive is silent on the card until W7a. Tested by simulation
and on loopback with a host clock run 200 ppm fast; not yet with two real
grandmasters. A stream naming only traceable time (`ptp=…:traceable`, or
the 2017 form `ptp=traceable`) is still accepted whatever the grandmaster
followed announces.

A sender says traceable time when its grandmaster does (SMPTE ST 2110-10
clause 8.2): while the followed grandmaster's Announce says the PTP
timescale, timeTraceable and a clockAccuracy of 250 ns or better, the
description has a second line, `a=ts-refclk:ptp=IEEE1588-2008:traceable`,
after the one naming the grandmaster and domain (which AES67-2018 clause
8.2 requires, and receivers built to it read), and drops it when that
ends; each change is a new version, announced at once (and written again
by `--sdp-out`). AES67 devices and computers do not say traceable, so
with them nothing changes. `send --name-grandmaster` leaves the second
line out, for receivers that take only one. Tested on loopback, with
this program's own clock announcing traceable time through a test hook;
no real traceable grandmaster has been tried. `send --channel-order` (ST 2110-30 clause 6.2.2, for example
`51,ST`) and `send --timestamp-mode` (`TSMODE=NEW` and `TSDELAY`, ST
2110-10 clause 8.7: the packet time, and with `--input` the capture
delay too; refused with `--card`) add an `a=fmtp` line; neither is written by default,
and no device's reaction to one has been tried.

RAVENNA sessions are found over multicast DNS and their descriptions
fetched over RTSP, so `discover` and `receive` see devices that do not
announce over SAP. This was tried against macOS's own DNS responder
and a stand-in RTSP server, not yet against a RAVENNA device, before the
multicast DNS side moved onto `anyway-dns`'s driver; since that move
it has been run on Linux loopback only, against `anyway-dns`'s own
responder. Anyway Stream's own streams are still announced over SAP only.

Fetching descriptions is bounded so that sessions that never answer
cannot hold back one that does: at most 16 fetches run at once, each
attempt tries at most 2 of a session's addresses at once for 2 s (the
next attempt the next ones), a session that fails waits 1 to 8 s between
its 5 tries, and a session heard again, or withdrawn and listed again
within 60 s, keeps its place and its tries. A session found is described
within 22 rounds of 2 s (about 45 s) even with all 256 sessions the
multicast DNS browser holds unanswering, 70 rounds (about 144 s) with a
DNS server's 1024, as long as its own records are not forged. Found over
multicast DNS, a description is fetched only from an address on a subnet
of the interface browsed or a link-local one, never from one of this
host's own addresses, a loopback (unless loopback is browsed),
unspecified, multicast or broadcast address, nor from port 0; through a
DNS server, from any address but those. A forged record can still point
a fetch at another host or port on the link, which then receives one
fixed-format DESCRIBE.

Finding streams does not need multicast. With `--dns-domain` the same
session records are asked of an ordinary DNS server (wide-area DNS-SD),
over UDP and over TCP when the answer is long, and with `--rtsp` a device
is asked directly; in both cases nothing is sent to or heard from a
multicast group. Tried against a real DNS server on the internet and an
independent DNS server (dnslib) holding session records. The audio and
the clock are another matter: a stream described as unicast is received
as it is, and `anyway send --dest` takes a unicast address (tested on
loopback only; such a stream is not announced over SAP, so give its
receiver the description from `--sdp-out`: a file is replaced whole, and
with `--sdp-out -` standard output carries only the description, the
status lines going to standard error), but asking a device to send
unicast (RTSP SETUP or SIP), and unicast PTP, are not built. Unicast
receive (a description whose connection address is not a multicast
group: nothing is joined, the port is bound on every address) is tested
on loopback only, from a description file and over RTSP, bit for bit; a
description read again that names another source in its source filter is
followed with no group to join (before, that change was attempted as a
multicast join and failed). Only one receiver per unicast port on a
machine: the port is bound for sharing, as for multicast, and the system
would share a unicast stream's packets between two such receivers rather
than copy them. Untried with a device.

Tried against one real device, a Dante AVIO USB-C adapter in AES67
mode, from macOS and from Linux: following its PTP clock, finding its
stream, and receiving it with nothing lost. From Linux on a wired
network the adapter also played a stream Anyway Stream sent (five minutes,
a clean tone with no breaks), and followed Anyway Stream as grandmaster when
given a better priority. On Linux its stream was received for eight
hours on 2026-12-14 with no packet lost or late and the clock locked
throughout (a build of main at ea01724, Fedora 45, the laptop busy with
builds and test runs the whole time; the adapter sent silence, so the
audio itself was not checked). Not yet: an hour of the adapter playing
our stream, any other device, a
RAVENNA device, a stream sent from macOS played by the adapter. A stream
sent over Wi-Fi reaches a Dante receiver in pieces. The record is in
[docs/hardware-testing.md](docs/hardware-testing.md).

`--grandmaster` serves at `--priority1` (default 250, a computer's; 248 or
less leads a Dante unit at 249).
Its identity comes from the network card, so it is the same clock each
run (except over Wi-Fi on macOS, which hides the card's address;
`--clock-id` sets one by hand). When the grandmaster changes, a sender
announces a new version of its stream that names the new one.

Arrival times come from the kernel, on macOS and on Linux. Departure times are still read by the program, which is
now the larger share of the clock's noise.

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
memory is open to every local user account (mode 0666), so it is for
single-user Macs for now. The bridge between the card and the network is a
library, `crates/anyway-card-bridge`, that a host drives to add and remove
streams while audio runs (proved on the card over Wi-Fi on 2026-12-13: a
looped stream stayed bit-exact through every add and remove). Not yet tried with a program other than a test client, or with
the AVIO playing a stream from the card. See
[macos-driver/docs/sound-card.md](macos-driver/docs/sound-card.md).

**When the machine sleeps** (a laptop's lid closed, suspend, macOS
sleep), the clock Anyway Stream times everything by stops, while the network's
time runs on. Anyway Stream notices on waking (Linux: `CLOCK_BOOTTIME` against
`CLOCK_MONOTONIC`; macOS: `CLOCK_MONOTONIC_RAW` against
`CLOCK_UPTIME_RAW`; Windows, untested on a real machine: interrupt time
against unbiased interrupt time; elsewhere nothing is noticed) and stops trusting what
it measured before. Following PTP, it gives no time until it has relocked
(about a second), then says the time stepped; serving PTP, it stops at
once and listens again for 6 s as at start. If it hears a master then
(one that took over while it slept), it follows it and takes the role
back, if it ranks better, carrying that time on, so no clock on the
network steps; hearing none, it serves on with its time moved on by the
sleep. Whatever it measured before is discarded, queued messages
included. A send holds, sending nothing (not even the packet it was
waiting to send when the machine slept), until PTP has a time given
after the sleep, then times the stream afresh, and says so; free-running,
it carries on with its time moved on by the sleep. A false report of a
sleep (unlikely: see `anyway_stream::sleep`) costs a following machine a
second's relock and a serving one 6 s of silence, in which its followers
lose it. `anyway ptp` prints
each such event as it happens (took over, yielded, stepped or slewed,
resumed after sleeping, lock lost and regained), and `--seconds` counts
real time, the time asleep included (except `anyway card`, which still
counts awake time). A receive holds its playout from the sleep (silence
counted as the sleep's, and the packets missed then as `slept`, not
lost), and once PTP has a time after it checks the stream's timestamps
against it: a sender that carried on plays again at once, one that
restarted meanwhile on a new offset is re-anchored as after any restart.
All of this is
tested in simulation and with a faked sleep on loopback; no machine has
been suspended with it, on Linux or on a Mac, and the macOS reading has
never run.

**When the network interface goes away** (an adapter unplugged and put
back), a receive holds its playout (silence counted as `the network
interface was away`, the packets missed as `missed away`, not lost) and
joins the stream's group again once the interface's address is back,
within about a second; PTP and SAP rejoin their groups the same way. A
send holds its packets, keeping the stream's time, says so, and
announces the stream again once it can send. Tested on loopback with a
faked loss only (see `anyway_stream::link` for what that cannot prove).
Until the interface is seen gone (two looks, up to about 1.25 s), the
silence is counted missing. Needs hardware, not seen: on Linux, the
memberships of an unplugged adapter may outlive it (the leave by address
before a rejoin cannot remove a socket's entry for the old interface
index), so over many plug cycles a long-running socket could reach the
system's limit (`igmp_max_memberships`) and a join fail with `ENOBUFS`;
the receive's health then says so, with that cause. PTP is unchanged by
an outage: a follower carries its fit through it until it loses the
master (6 s), then starts again as after any loss.

Known limits of reading a stream's description again. One forged RTP
packet with the stream's SSRC and a far timestamp, followed by a forged
announcement of another offset, can move a stream that plays well onto
that offset for as long as it takes the sender's next real announcement
to come (up to about 30 s), after which it is re-anchored on the real one.
A sender that changes format but keeps its payload type and a packet size
the receiver accepts (L24 to L16 on one channel, 48 frames, for example)
and its offset is neither refused nor impossible, so it plays as wrong
audio until the session is restarted.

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
  [docs/linux-sound-card.md](docs/linux-sound-card.md).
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

A stream whose description has an include-mode source filter naming IPv4
addresses is joined for those sources only (IGMPv3
`IP_ADD_SOURCE_MEMBERSHIP`), so a network that honours it delivers nothing
from other senders, and packets from other addresses are dropped on arrival
as well. Where the system refuses the join, or more than 8 sources are
named, the group is joined for any source, as for a stream without a
filter, and `ReceiveSession::source_warning` (printed by `anyway-stream
receive`) says so. More than 64 sources (`MAX_SOURCES`) are not taken:
such a description is refused at start, and one read again is not
followed (counted in `ReceiveSession::refused_source_lists`). A filter in
exclude mode, or one naming a source by host
name, is not acted on: the group is joined for any source and nothing is
dropped on arrival. `anyway receive` takes the filter from a description
file or one fetched over RTSP, not from a stream found by name. A
description read again (PTP-timed streams only) that names other sources
makes the receiver join for them, if it was announced from the address the
stream's packets are arriving from (as for any announcement of the stream;
nothing is followed before the first packet) or fetched from the device. A
sender that moves to a new address is therefore followed only if the old
address announces the move; otherwise the receiver reports the silent sender
and stays as it is. Where both a media-level and a session-level filter
cover the group, the media-level one is read alone (RFC 4570, section 3.1). This has been tested on loopback only
(on Linux the kernel gave the socket nothing from a second loopback source);
no routed network with IGMPv3 snooping has been tried, and macOS and Windows
have been built for but not run.

Not built yet: encodings other than L16, L24, L20, AM824 and Anyway Stream's
F32 (32-bit integer samples, and a registered float payload, of which
there is none), sending data (non-PCM) in AM824, sending at 352.8 or 384 kHz, the Mac sound card
at a rate other than 48 kHz, listing its own streams the RAVENNA way, unicast stream
setup and unicast PTP, following PTP over Wi-Fi, kernel or hardware
transmit timestamps, receiving redundant streams from the command
(ST 2022-7; sending is built, and receiving in the library: see "Sending
on two networks"), control (AES70, NMOS),
and Windows support, which is planned and in flight (see Windows below).

## Windows

Windows support is planned, not yet supported, and in flight: tracked in
[#25](https://github.com/Anyway-Audio/anyway-stream/issues/25).

What exists today:

- CI builds and lints the library (`anyway-stream`, `anyway-stream-proto`,
  `anyway-dns`, `anyway-stream-audio`), the `anyway` command (without the
  PipeWire card, which is Linux's) and `anyway-bench` for Windows, on
  GitHub's Windows runner, and runs the workspace's tests there, with the
  loopback tests behind the `test-hooks` feature (PTP served and
  followed between two processes, multicast DNS drivers, the bench
  tool's two roles). That job is not yet a required check.
- On one real machine (Windows 11 Pro, x86-64, Rust 1.95 with the MSVC
  toolchain, 2026-12-16 and -17), on loopback only: one run of `cargo
  test --workspace` on this tree gave 1,367 passed, 0 failed, 18
  ignored (two tests left out: one 14-minute memory test, and the one
  browse test that would bind port 5353 on every interface), and the
  `test-hooks` loopback tests passed (run on the tree just before the
  last merge, which changed only two test files outside them). At that time the machine accepted
  loopback sends to groups nobody had joined (see below). `anyway send --free-run` and
  `anyway receive --sdp ... --stream-clock` on 127.0.0.1 carried a
  stream for 6 s: 6,003 packets, none lost (a debug build).
- Windows pieces of the library: real-time scheduling for the threads
  that keep time (MMCSS, the "Pro Audio" task), a local clock that stops
  while the machine sleeps (unbiased interrupt time, as on Linux and
  macOS; Rust's `Instant` counts sleep on Windows), noticing a sleep
  (interrupt time against it), discarding the PTP messages queued before
  one, telling that the interface went away and came back (from the
  system's list of adapter addresses, and the errors a send gets), and
  waits between packets on a high-resolution timer, one per thread
  (`std::thread::sleep` makes and closes such a timer at each call). All
  have run under their tests on that one machine; no Windows machine
  has slept or lost an adapter under them.
- Multicast DNS reads each packet's interface and destination
  (`WSARecvMsg` with `IP_PKTINFO`), so the browsers take only packets
  sent to the group, as on Linux and macOS. A read error that is one
  datagram's (one longer than the buffer, `WSAEMSGSIZE`; an ICMP report
  of an earlier send, `WSAECONNRESET`, which is also turned off with
  `SIO_UDP_CONNRESET`) no longer pauses a receive thread. On loopback,
  `anyway-stream`'s PTP, RTP and SAP receivers are bound to 127.0.0.1, not
  0.0.0.0 (the multicast DNS socket still is). Multicast DNS on more than
  one interface at once has not been run on Windows.

What does not exist yet:

- The command has not been run on Windows on a real network: no stream
  has been sent, received or timed there except on loopback. On
  loopback, Windows may refuse a send to a multicast group that no
  socket of the machine has joined: the send fails with
  `WSAENETUNREACH` (10051), which Anyway Stream reads as a gone interface.
  CI's runner and the real machine above showed this; later the same
  machine sent to any group on loopback. The tests join the group first.
  A real sender on a real interface sends to groups that only other
  machines have joined. If the refusal happens only on loopback, it
  changes nothing for that sender. That is not proven until a real
  Windows machine sends on a real network. Arrival times are read by
  the program, not stamped by the system.
- No sound card. An ASIO driver (for programs that use ASIO), then a
  kernel driver (a card every program sees), are planned and not started.

## Measured

Each figure is one run on one machine, on its date. None is a bound or a
promise.

- 2026-12-15, a 12-thread AMD laptop, Fedora 45, USB 2.5 Gb adapter,
  real-time scheduling granted (`cap_sys_nice`). One-hour send, 3,600,030
  packets: send lateness typical 0.003 ms, worst 0.08 ms, none over
  0.25 ms. One-hour receive, 3,600,013 packets: 0 lost, 0 late, transit
  0.90 to 4.12 ms.
- Same laptop, same day: `send` (2 channels, 1 ms packets) used about 1 %
  of one core and 5.3 MB resident; `receive` under 1 % of one core and
  5.6 MB resident.
- 2026-12-15, macOS 27.2, Apple silicon, USB adapter: one-hour receive,
  3,600,034 packets, 0 lost, 0 late, transit worst 3.38 ms.
- Linux and Mac, one hour each way with every sample compared:
  172,801,968 and 172,802,496 frames, all exact.
- 2026-12-16, the candidate for 0.1.0-beta.1, an x86-64 laptop with a USB
  network adapter, a hardware sender: our cable pulled, the sender's cable
  pulled, the sender power-cycled and a 71 s suspend all recovered with no
  restart of the command and 0 packets lost, playing again 1.3 to 1.6 s
  after the sender's new description.
- Without real-time scheduling: NOT MEASURED.
- PTP jitter while a stream flows: 1 to 3 µs on the Linux laptop, a median
  of 19 µs on the Mac. On the Linux laptop's USB adapter with nothing else
  flowing it reads about 200 µs and stays locked (cause not established).

## Trust and the network

Anyway Stream is for a trusted LAN only, as AES67 is. AES67 has no
authentication and no encryption, and none of the protocols used here
says who sent a packet. Anyone on the network can:

- announce streams over SAP;
- forge PTP: claim another endpoint's identity (a clash of identity),
  send a stray Announce, or send an Announce without any Sync;
- forge multicast DNS answers;
- send audio to a stream's address.

What Anyway Stream bounds:

- No packet makes it panic.
- A sample rate above 384 kHz is refused, and a stream's receive ring is
  capped at 64 MiB; every table the network fills is bounded.
- Names from the network are escaped before they are printed.
- A master that announces but sends no Sync is dropped and barred.
- PTP is heard only from the interface it runs on (Linux and macOS; not
  checked on Windows), and with `--ptp-on-link-only` only from that
  interface's subnets or link-local addresses; at most 512 Syncs and 512
  exact copies a second from the master are measured, from a steadily
  refilled bucket; a path delay is bounded, and
  a large change of it is said and relocked on; a grandmaster change is
  taken at most once in 10 s; Delay_Reqs are answered at a bounded rate.
  PTP is unauthenticated: a host on the network that sends Syncs under
  the grandmaster's identity can pull the time given. Anyway Stream does not
  prevent this; it says when the master looks contested.
- PTP serving is refused on Wi-Fi and on a link not known to be wired.
  Otherwise it serves whenever its clock is the best on the network, at
  priority1 250 with its true quality: behind any clock announcing 249
  or less, ahead of any announcing 251 or more (simulated). Known gap:
  on macOS an Android phone tethering over USB probably reads as wired
  (not verified), as a tether on `cdc_ether` does on Linux.
- What was dropped or left out is counted.

ST 2022-7 receive (`ReceiveSession::start_redundant`, library only)
needs both networks trusted: either leg can take over the stream. One
lying leg can carry the stream ahead until the honest leg's packets are
stale, and then take it anywhere for the rest of the session, or
substitute audio with copies that come first; a second leg on a less
trusted network does not leave the trusted leg in charge. The check that
a leg takes only what was sent to its own address or group exists on
Linux and macOS only; on Windows it is off: a multicast leg is bound to
`0.0.0.0` and takes a unicast datagram to its port from any interface, so
a host on one network can feed what is counted as the other leg (a unicast
leg is bound to its own address and is not open to this).

What it does not stop: a forged Announce of a better master will be
followed, and forged audio sent to a stream's address will be played. Do
not run it on an untrusted or public network. The readers, the limits and
what a hostile host can still do are in
[docs/robustness.md](docs/robustness.md). Security reports: see
[SECURITY.md](SECURITY.md).

## Sponsoring

The Sponsor button at the top of this page supports the maintainer. The
money goes to three things: hardware to test against (AES67 and AES70
devices from more makers than the few on the bench today), the
certificate and accounts needed to sign a Windows driver, and the
development tools the project is built with.

## Licence

Copyright (C) 2026 Chase Fiore.

**From the next release on** (the first after `anyway-stream` 0.1.0-beta.2, and
every crate of this repository released with it or later), this project is
licensed under the GNU Affero General Public License, version 3, or (at your
option) any later version: AGPL-3.0-or-later. The text is in
[LICENSE](LICENSE).

**Releases already published keep the licence they were published under.**
Every version on crates.io or in this repository's releases up to and
including `anyway-stream` 0.1.0-beta.2 (and each crate's version released with
it or before) is under the Mozilla Public License 2.0, and those up to
`0.1.0-alpha.2` under MIT or Apache-2.0. The source on the main branch before
the relicensing commit (every commit that does not contain this change) is
under MPL-2.0 too. This change does not alter or withdraw those licences:
anyone may keep using, changing and shipping those versions under them.

In short, and not as a replacement for the licence (nor legal advice), what
AGPL-3.0-or-later asks of you:

- **Running it** for any purpose, commercial included, asks nothing of you;
  neither does changing it for your own private use.
- **If you ship it**, changed or not, on its own or inside a product (an
  application, a device's firmware), you pass on the same freedoms: the
  people you give it to get the licence text and the complete source code
  of the work based on this project, your changes included, under the same
  licence. A program built with these crates is usually such a work. On a
  device sold to consumers, that includes what they need to install a
  changed version.
- **If you change it and let people use it over a network** (a device's
  AES70 control or web page, a hosted service), you offer those people the
  source code of your changed version as well, even if you never ship a
  copy to them.

What the AGPL does **not** require: it does not make a product's AES70
control open (a licensee may restrict or remove it), and outside consumer
products it does not require that the owner can install a changed firmware.
That openness comes only from the conditions of a commercial licence
([COMMERCIAL.md](COMMERCIAL.md)) and of the "compatible" label
([TRADEMARKS.md](TRADEMARKS.md)).

If your product cannot meet these terms, a commercial licence may be
available, under conditions that keep the network open: see
[COMMERCIAL.md](COMMERCIAL.md). The project's names are covered by
[TRADEMARKS.md](TRADEMARKS.md).

Why this licence: the aim is audio networking that any manufacturer can build
into a product and that stays open and independent of any one company's
platform. The AGPL keeps this library, and every improvement made to it, open
to everyone who receives it or uses it over a network.

Contributions are accepted under the [Contributor Licence Agreement](CLA.md)
and the Developer Certificate of Origin; see
[CONTRIBUTING.md](CONTRIBUTING.md).

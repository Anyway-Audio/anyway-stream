<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Migrating to 1.0

What a caller of the library, and a user of the `anyway` command, must
change to move from `0.1.0-beta.1` or `0.1.0-beta.2` to `main` as it
stands now (commit `b417247`, 2026-12-17; the tree's version is still
0.1.0-beta.2, so these changes are unreleased). Each break has code before
and after.

Status: this page is not final. 1.0 is not released, `anyway-stream` and
`anyway-stream-audio` may still break until the release candidate (see
[stability.md](stability.md)), and every break merged after the commit
above must be added here before the release candidate.

## How this list was made

- The public items of each library crate were read from `rustdoc`'s JSON
  output (nightly, default features) for `0.1.0-beta.1`, `0.1.0-beta.2`
  and `main`, and compared: items removed, struct fields, enum variants,
  function and method signatures and generics, trait items, trait impls,
  and the `non_exhaustive` and `deprecated` attributes. A removed item, a
  changed signature, and a variant or field added to a type that was not
  `#[non_exhaustive]` count as breaks.
- `cargo semver-checks` was not run for this page. Not compared: items
  that exist only on Windows or macOS, features other than the defaults
  (`test-hooks`, `test-support`, `pipewire`, `srtp`), auto-trait and
  blanket impls, and the macOS card crates.
- The CHANGELOG and `git log v0.1.0-beta.2..main` (87 commits) were read
  for the behaviour changes. The command's flags were compared by their
  names in the source and in [COMMAND.md](COMMAND.md).
- The code under "Before" compiles against `0.1.0-beta.2`, and the code
  under "After" against `main` (checked in a scratch crate); the "Before"
  code fails against `main` with the errors named below.

## Summary

| Crate | beta.1 to beta.2 | beta.2 to main |
|---|---|---|
| `anyway-stream-proto` | no break | no break (additions only) |
| `anyway-dns` | no break | no break |
| `anyway-stream` | 2 breaks (A1, A2) | 26 types made `#[non_exhaustive]`: 13 enums (B1), 13 structs (B2) |
| `anyway-stream-audio` | no break | 3 types made `#[non_exhaustive]`: `AddError`, `MixerCommand` (B1), `FeedConfig` (B2) |
| `anyway-card-bridge` (alpha track) | not checked | 1 break, in a `test-support` constructor (C1) |
| `anyway-cli` (the command) | no flag removed or renamed; defaults changed (D1) | no flag removed or renamed; behaviour changed (D2) |

For `anyway-stream-proto` and `anyway-dns`, nothing in this page needs a code
change: a build that worked on beta.1 works on `main`. (Both crates'
`Encoding`, `Limit` and `LeftOut` types were already `#[non_exhaustive]`
at beta.1, so the new `L20` and `F32` encodings and `Limit::Encoding` are
additions.)

## From beta.1 to beta.2

### A1. `anyway_stream::net::hardware_address` is gone (`anyway-stream`)

Marked **Breaking** in the CHANGELOG. It returned a Mac's real Wi-Fi
hardware address, and nothing in this project called it. There is no
replacement: the library makes a PTP clock identity itself, and
`PtpOptions::identity` sets one.

Before (beta.1):

    let mac = anyway_stream::net::hardware_address(interface_address);

After: delete the call; to choose the clock identity, set
`PtpOptions::identity` (or `PtpConfig`'s).

### A2. `receive_session::Why` gained two variants (`anyway-stream`)

Not marked Breaking at beta.2, and it was one: `Why` was not
`#[non_exhaustive]` then, and `SenderMediaClock` and `OtherMediaClock` were
added. It is `#[non_exhaustive]` on `main` (B1), so the fix is the one in B1.

## From beta.2 (or beta.1) to main

### B1. Enums that will grow are `#[non_exhaustive]`

A `match` on one of these, from outside the crate, needs a `_` arm. The
build fails with `error[E0004]: non-exhaustive patterns: `&_` not
covered`.

`anyway-stream`: `browse::Lookup`, `browse::Via`, `browse::SessionKey`,
`browse::StreamEvent`, `discovery::Event`, `follower::LockState`,
`ordinary_clock::Role`, `ordinary_clock::Sent`, `ravenna::BrowseEvent`,
`ravenna::RavennaEvent`, `receive_session::Why`, `receive_session::Timing`,
`receive_session::Health`. `anyway-stream-audio`: `AddError`, `MixerCommand`.

Before:

    use anyway_stream::receive_session::{Timing, Why};

    fn describe(t: &Timing) -> &'static str {
        match t {
            Timing::Ptp => "ptp",
            Timing::Stream { why } => match why {
                Why::Asked => "asked",
                Why::NoPtpNamed => "no ptp named",
                Why::NoLock => "no lock",
                Why::NoisyLock { .. } => "noisy",
                Why::SenderMediaClock => "sender clock",
                Why::OtherMediaClock => "other clock",
            },
        }
    }

After:

    fn describe(t: &Timing) -> &'static str {
        match t {
            Timing::Ptp => "ptp",
            Timing::Stream { why } => match why {
                Why::Asked => "asked",
                Why::NoPtpNamed => "no ptp named",
                Why::NoLock => "no lock",
                Why::NoisyLock { .. } => "noisy",
                Why::SenderMediaClock => "sender clock",
                Why::OtherMediaClock => "other clock",
                _ => "another reason",
            },
            _ => "another timing",
        }
    }

### B2. Structs that will grow are `#[non_exhaustive]`

Outside the crate, one of these can no longer be built with a struct
literal (`error[E0639]: cannot create non-exhaustive struct using struct
expression`), and a struct pattern needs `..`. Reading a field is
unchanged. The ones a host builds have a constructor or a `Default`:

| Type | Build it with |
|---|---|
| `receiver::ReceiverConfig` | `ReceiverConfig::new(payload_type, encoding, channels, sample_rate, capacity_frames)` (new) |
| `ptp_service::PtpOptions` | `PtpOptions::default()` (new: domain 0, not grandmaster, priority1 255) or `PtpOptions::follow(domain)`, then set fields |
| `receive_session::ReceiveOptions` | `ReceiveOptions::default()`, then set fields |
| `anyway_stream_audio::FeedConfig` | `FeedConfig::new(reader, clock, media, link_offset, stream_channels, map)` (new; `running_late` starts as a fresh counter; replace it if the clock is not the network's) |

The rest are only ever given to a host, which reads their fields as
before: `discovery::Session`, `follower::Status`, `net::GroupJoin`,
`net::Received`, `ordinary_clock::Transmit`, `playout::PlayoutStats`,
`ravenna::FoundSession`, `ravenna::RavennaSession`,
`receiver::ReceiverStats`, `send_session::Sent`. Outside the crate,
these have no constructor.

Left as they are, on purpose (still built by literal): `clock::ClockModel`,
`clock::MediaClock`, `net::ClockReading`, `ordinary_clock::Port`,
`ordinary_clock::Timed`, `anyway_stream_audio::FeedId`, `playout::OffsetStep`.

Before:

    use anyway_stream::ptp_service::PtpOptions;
    use anyway_stream::receive_session::ReceiveOptions;
    use anyway_stream::receiver::ReceiverConfig;
    use anyway_stream_proto::pcm::Encoding;

    let config = ReceiverConfig {
        payload_type: 97,
        encoding: Encoding::L24,
        channels: 2,
        sample_rate: 48_000,
        capacity_frames: 4800,
    };
    let ptp = PtpOptions { domain: 0, grandmaster: false, priority1: 255, identity: None };
    let options = ReceiveOptions { stream_clock: true, hold_delay: false, read_behind_frames: None };

After:

    let config = ReceiverConfig::new(97, Encoding::L24, 2, 48_000, 4800);
    let ptp = PtpOptions::follow(0);        // or PtpOptions::default(), then set fields
    let mut options = ReceiveOptions::default();
    options.stream_clock = true;

`PtpOptions` is not deprecated: `PtpService::start` (with `PtpOptions`)
and `PtpService::start_with` (with `PtpConfig`) are both ways to start PTP.
Both write PTP 2.1 by default since 0.1.0-beta.5
(`PtpService::start` wrote 2.0 before); set `ptp_minor_version = 0` on
either for 2.0.

### B3. Methods and functions

No public function, method or trait signature changed between beta.2 and
`main`: the comparison found none. Items moved inside the crate
(`ReceiveSession::start_timed_by` is the same function in a new place) are
unchanged for callers. New items are additions: they are listed in the
CHANGELOG under "Added" (ST 2022-7 receive on two to four legs,
`ReceiveSession::start_redundant`; the L20 and F32 encodings; send counts;
`output_guard`; `check_destination` and `kept_group`).

## The sound cards' bridge (alpha track)

### C1. `Silence::rate` takes the card's rate (`anyway-card-bridge`)

Marked **Breaking** in the CHANGELOG. The constructor `Silence::rate`, in
the `test-support` feature (outside the crate's stability promise), takes
the card's rate as well. The variant `Silence::Rate` gains a field `card`,
the rate the card runs at; the variant was already `#[non_exhaustive]`, so
that is not a break for code outside the crate. The crate is on the sound
cards' alpha track and may break in any release.

Before:

    let silence = Silence::rate(96_000);

After:

    let silence = Silence::rate(96_000, 48_000);   // a stream at 96 kHz, a card at 48 kHz

`CardHost` gained `rate` and `set_rate` with defaults, so existing cards
build unchanged. This item was not found by the comparison above (it ran
on default features) but by reading the diff.

## Behaviour that changed without a signature change

Nothing to recompile, but code or scripts that depend on the old behaviour
need a look. Each is described in the CHANGELOG.

### D1. beta.1 to beta.2

- PTP version 2.1 is the default for `ptp`, `receive` and `send`, and for
  `PtpConfig::ptp_minor_version` and `ClockConfig::ptp_minor_version`.
  For older gear that drops 2.1 messages: `--ptp-minor-version 0`, or
  `ptp_minor_version = 0`. `PtpService::start` and the card still write
  2.0 (until 0.1.0-beta.5: see D3).
- `SendError::NotMulticast` no longer refuses every unicast address; a
  stream can be sent to an IPv4 unicast address.
- A protected (SRTP) stream, and one with `a=mediaclk:sender`, are no
  longer played as plain audio timed by PTP (`Sdp::left_out`,
  `Limit::Protected`, `Why::SenderMediaClock`).

### D2. beta.2 to main

- **A stream naming another PTP domain.** `ReceiveSession::start` and the
  constructors like it compared no domain: a caller that passed a service
  in domain 0 played a domain-127 stream by domain 0's clock. Now such a
  stream is timed from its own packets (`Why::NoPtpNamed`). A caller that
  relied on the old, wrong, timing sees `Timing::Stream` where it saw
  `Timing::Ptp`. `anyway receive` and the card bridge already matched
  the domain and are unchanged.
- **L20 and F32.** `Encoding::from_name` knows `L20` and `x.paradiso-F32`,
  so `Sdp::streams()` returns sections that beta.2 left out, and a
  section in an encoding this build does not read is now in
  `Sdp::left_out()` with `Limit::Encoding`. Size frames with
  `Encoding::payload_bytes` and count them with `Encoding::whole_frames`,
  not `bytes_per_sample() * channels` (L20 is 20 bits a sample, so that
  product is wrong for it). L16 and L24 are unchanged. A caller that
  matched `Encoding` already had a `_` arm.
- **Sound card output is clamped.** `anyway-stream-audio` clamps what it plays
  to the card's full scale, silences NaN and infinities, and counts both;
  a float card is held to -1.0..=1.0 unless headroom is asked for
  (`OutputOptions::with_card_headroom`, `--card-headroom`). On a 32-bit
  integer card +1.0 now plays as 2147483520, not `i32::MAX`.
- **ST 2022-7.** `ReceiveSession::start_redundant` is new and changes
  nothing for single-leg receive. On two or more legs, a switch to another
  SSRC waits for at least 50 packets and 50 ms with no leg bringing the
  old stream.
- **`link::interface_present`** on Linux takes any 127.0.0.0/8 address as
  present.
- **The command.** No flag was removed or renamed. `send --input` and
  `--card` take `--rate` and `--packet-time`; `send --encoding` takes
  L20 and F32; `send --payload-type`, `--card-headroom` and
  `receive --record-format` are new. At the defaults, an input that offers
  48 kHz but runs at 44.1 kHz is opened at 48 kHz. The command's flags
  are still free to change until the 1.0 release candidate
  ([stability.md](stability.md)).

### D3. beta.4 to beta.5

- **PTP 2.1 everywhere by default.** `PtpService::start` (from
  `PtpOptions`), the card bridge (`BridgeConfig`) and `anyway card` now
  write PTP 2.1 (IEEE 1588-2019) as `PtpService::start_with` and `ptp`,
  `receive` and `send` already did. For 2.0: `PtpOptions::ptp_minor_version
  = 0`, `BridgeConfig::ptp_minor_version = 0`, or `--ptp-minor-version 0`
  (which `card` now takes).
- **controlField at 2.1.** Every message sent at 2.1 has controlField 0
  (IEEE 1588-2019 13.3.2.13); at 2.0 it keeps the 2008 values. Receiving
  never read it.

### D4. beta.5 to beta.6

- **The first PTP leader qualifies.** In the default AES67 mode a leader
  is followed only after two Announces (IEEE 1588-2019 9.3.2.5), the first
  one too, and the Announce receipt time-out has a random part of up to
  one interval: a follower locks about 1 s later than before (2.9 s on
  loopback, was 1.9 to 2.0 s), and a 1 s leader is lost 6 to 7 s after
  its last Announce.
- **A takeover needs two worse Announces.** A clock that may serve takes
  over from a leader that announces worse than it at the second such
  Announce in a row, not the first: a leader lowered with
  `set_priority1` is taken over about one announce interval later (1.0 s
  simulated, about 2 s under `--aes67-defaults`; was within 5 ms when the
  follower was locked).
- **Domains 128 to 255** are refused under the AES67 profile as well as
  ST 2059-2: `PtpService::start` and `start_with` fail with
  `InvalidInput`.
- **PTP management.** A clock now answers management GETs in its domain
  (by unicast, rate-limited; SET and COMMAND get NOT_SUPPORTED).
  `PtpConfig::answers_management = false` or `--ptp-management off`
  turns it off.
- **Descriptions.** The plain single-stream writers write `c=` in the
  media section as well as the session; `Sdp::streams` reads every
  `ts-refclk` line and picks the one a receiver can best act on.
- **`PtpProfile` as an integer.** `St2059_2 as u8` is 2 (was 1).

### D5. beta.6 to beta.7

- **Hardware PTP timestamps are on by default on Linux.** Where the card
  has a PTP hardware clock, can be set up to stamp and `/dev/ptpN` is
  readable, PTP event messages are stamped by the card
  (`PtpConfig::hardware_timestamps`, `--ptp-hardware-timestamps
  auto|off|required`); otherwise software stamps, as before. `off` keeps
  the old behaviour.
- **A follow-only clock reports clockClass 255** in its data sets and in
  `ClockStatus::quality` (was its configured class, 248). Nothing on the
  wire changes.
- **PTP management** answers go to the request's UDP port (were port
  320); SET and COMMAND of NULL_MANAGEMENT get a RESPONSE and an
  ACKNOWLEDGE (were NOT_SUPPORTED); a request from port 0 is ignored.
- **SAP sessions** are held for ten of their sender's intervals, at least
  300 s and at most an hour (were 300 s whatever the interval).
- **A variance of 0 or less** encodes as 0xFFFF (was 0x0000), and one too
  large as 0xFFFF (was 0xFFFE).
- **Android** reads `CLOCK_MONOTONIC_RAW` and takes the Linux clock path
  (was `std::time::Instant`).
- **`PtpService` and `SendSession`** are no longer `UnwindSafe` or
  `RefUnwindSafe`: wrap them in `AssertUnwindSafe` for `catch_unwind`.
- **Rust 1.95** is needed (was 1.88; `anyway-dns` 1.85).

## What this page does not cover

- A break added after commit `b417247`: add it here when it merges.
- The command's printed text, which is not covered by any stability
  promise.
- The 1.0 changes that do not exist yet (ST 2110-30, the `anyway-stream` and
  `anyway-stream-audio` freeze at the release candidate).

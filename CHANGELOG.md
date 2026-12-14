# Changelog

What a user of each crate will notice, release by release. The README's
"Changes" section has the long form, item by item. Versions are alphas:
any release may break the API, and each break is marked **Breaking**.

## Unreleased: `paradiso` 0.1.0-alpha.5 and the crates released with it

Prepared, not yet published. Pull requests merged since 0.1.0-alpha.4:
#1, #3 to #19, #21 to #24 and #27 to #33. Among them: sleep handling (#21,
#24), the bench tool (#22), `paradiso-dns` fixes (#23), interface loss
(#27), Windows groundwork (#28), release machinery (#29), late-packet
counting (#30), hostile input (#31), make before break and unambiguous
names (#32), and documentation for testers (#33).

### `paradiso-dns` 0.1.0-alpha.3 (was 0.1.0-alpha.2)

- New module `text`: `shown` and `is_hidden`, to show text from the
  network safely (control characters, the 8-bit CSI, bidirectional
  overrides and marks, zero-width and other invisible characters
  escaped).
- Behaviour: DNS names (`Name`, the wire name type) display those
  characters escaped as `\DDD`, so two different names never print
  alike. The bytes kept are unchanged.
- No API break (semver report: none found).
- Primo Mobile pins this crate too: moving to it is a change there.

### `paradiso-proto` 0.1.0-alpha.4 (was 0.1.0-alpha.3)

- **Breaking:** `ptp::PtpError` is `#[non_exhaustive]`, with a new
  variant `TimestampOutOfRange`.
- Limits: `Sdp::parse` refuses more than `sdp::MAX_MEDIA` (16) media
  sections or a name over `sdp::MAX_NAME_LEN` (1024 bytes);
  `Sdp::streams` leaves out a stream above `sdp::MAX_SAMPLE_RATE`
  (384 kHz, so DXD rates are taken) or whose receive buffer would pass
  `sdp::MAX_RING_BYTES` (64 MiB), and the new `Sdp::left_out` lists
  them; `rtsp::Response::parse` refuses a `Content-Length` that
  overflows.
- Names and text from the network display escaped (`StreamInfo`,
  `RefClock`, `SdpError`); `text` is re-exported from `paradiso-dns`.
- The `dns` module is `paradiso_dns::wire`, re-exported as before. The
  semver report calls it removed; that is a known false finding (the
  tool does not follow a re-export from another crate).

### `paradiso` 0.1.0-alpha.5 (was 0.1.0-alpha.4)

- **Breaking:** `ordinary_clock::ClockConfig` and `ClockStatus` are
  `#[non_exhaustive]`: make a `ClockConfig` with
  `ClockConfig::last_resort`, `preferred` or `follow_only`.
- **Breaking:** `browse::StreamEvent` has a new variant `LeftOut`, and
  `discovery::Session` and `ravenna::RavennaSession` a new field
  `left_out`: a stream over a limit is said, not dropped silently.
- PTP serving when alone: a clock of last resort (priority 255/255) on
  a wired link only (`ptp_service::PtpConfig::serve_if_alone`); events
  through `PtpService::events`; `net::link_kind` says `Wired` only on
  evidence.
- PTP, a master that announces but sends no Sync gives no time and
  claims no lock (`PtpEvent::NoSync`): held if it is the only one,
  otherwise left and barred 10 s, doubling, up to 60 s.
- PTP make before break: a better master must qualify (two Announces)
  and send its first Sync before it is followed; the old master keeps
  the lock meanwhile. A serving clock never stamps a Sync whose send
  took over 1 ms.
- Sleep (`paradiso::sleep`): after the machine sleeps, PTP gives no
  time until it relocks, sends hold until then, and a receive counts
  the missed packets as `slept`, not lost.
- Interface loss (`paradiso::link`): a receive holds and rejoins when
  the address is back, counting `missed away`; a send holds and
  announces again.
- Receive: a sender restarting on a new media clock offset is
  re-anchored; exact delivery counts (`delivery`, `ReceiveCounts`);
  `ReceiveSession::realtime` says whether real-time scheduling was
  granted; a late packet stored while a block is read is counted late.
- Choosing a stream: `Browser::choose` never takes the first of several
  (`Ambiguous` lists them); `NAME@ADDRESS` picks the sender.
- Bounds on everything the network can grow (the SAP directory at
  4 MiB, RAVENNA sessions, the PTP foreign table); see
  `docs/robustness.md`.
- Windows: the library builds, lints and passes its unit tests in CI.
  Windows is planned, not yet supported: never run on a real machine.

### `paradiso-audio` 0.1.0-alpha.5 (was 0.1.0-alpha.4)

- Follows `paradiso` 0.1.0-alpha.5 (its exact pin). No API break
  (semver report: none found).

### `paradiso-cli` 0.1.0-alpha.5, the `paradiso` command (was 0.1.0-alpha.4)

- `ptp`, `receive` and `send` serve PTP as a clock of last resort on a
  wired link when no master is heard; **`--no-serve`** makes them only
  follow, as alpha.4 did. The PTP line says whether this machine
  serves, and why not.
- `receive` ends with a **`Counted:`** line (packets lost, late,
  duplicate, slept, missed away; sender restarts), or **`Played:`** when
  playing, and says when reading from the network fails and recovers.
- `discover` marks a stream over a limit with **`!`**; a `receive` of it
  is refused with the reason.
- Names from the network are printed escaped; `receive "NAME"` refuses a
  name that more than one stream contains and lists them;
  **`NAME@ADDRESS`** picks the sender.
- `ptp` prints PTP events as they happen (took over, yielded, stepped
  or slewed, resumed after sleeping, no Sync, lock lost and regained).
- `send` says when packets fail to send (exit status 1 if all did), when
  real-time scheduling is refused, when the interface goes and comes
  back, and when it holds after a sleep.
- Windows: builds in CI; never run.

### `paradiso-card-bridge` 0.1.0-alpha.5 (never published)

- Its version follows the workspace's, so it moves with it; it is on the
  sound cards' own track (see the README) and its first publication
  waits for `paradiso-card` 0.1.0-alpha.4.

### Not published

- `paradiso-bench` (`publish = false`), new: two machines test each
  other's PTP, sending and receiving, and write one report. Run on
  loopback only so far.
- `paradiso-card-layout` (0.1.0-alpha.3) and `paradiso-card`
  (0.1.0-alpha.4, not yet published): unchanged by this release.

## Earlier

Releases up to 0.1.0-alpha.4 are described in the README's "Changes"
section.

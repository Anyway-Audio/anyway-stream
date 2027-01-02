# Changelog

What a user of each crate will notice, release by release. The long form,
item by item, is at the end of this file ("The long form, release by
release"; it was the README's "Changes" section until 2026-12-19). Versions before
0.1.0-beta.1 are alphas: any release may break the API, and each break is
marked **Breaking**. From beta 1 see "What beta means" below.

Paradiso was renamed Anyway Stream (the library and the `anyway` command)
and Anyway Card (the sound cards) on 2026-12-17. Entries below this note
that name `paradiso`, `paradiso-proto` and the other old names were written
under them and stay as written.

## Anyway Stream 0.1.0-beta.19 (2027-01-02)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.19. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires `anyway-stream-proto` 0.1.0-beta.17 and Anyway Base's other
crates at 0.1.0-beta.16, or any later 0.1, and is built and tested with
0.1.0-beta.17.

- **Windows: the firewall is named first when nothing is heard.** Windows drops
  PTP, announcements and audio for a program without an inbound rule, and says
  nothing: `anyway ptp` showed `PTP no leader` beside a leader. `anyway doctor`
  now reads the rules for this program (before, it said "not checked"), fails
  when none lets it receive, puts that first and prints the command that makes
  one. The notes of `ptp` and `receive` name the firewall first too. Nothing is
  changed by itself. New: `net::windows_firewall_command`.

- **Sender reports (RTCP) to a multicast group, when asked for**: `anyway send
  --rtcp all`, or `SendConfig::multicast_reports`. About one every 5 s to the
  port after the stream's (AES67-2023 clause 6.3). Off as delivered: a receiver
  is to believe a report before the description, and the standards do not agree
  on its time scale
  ([docs/how-it-works.md](docs/how-it-works.md#reports-to-a-multicast-group)).
  Receivers report to no group. Under `--conformance aes67=strict` the AES67
  statement has no open requirement any more: two that no test showed have one.

- **Record a show: `anyway record DIR STREAM...`, or `--all`.** Every channel of
  every stream goes to disk as a WAV file of its own (24 bits, or 32-bit float
  for a float stream, every value as it was sent; RF64 above 4 GB), or each
  stream to one with `--file-per-stream`. Streams on one PTP clock line up to
  the sample; others by when their packets come, and that is said. A gap is
  silence of the exact length, listed in `recording.txt` and marked in the
  files, and so is a jump of the timestamps when a sender restarts. In the
  library: `ReceiveOptions::keep_float_bits`. A crash costs the last second or
  two, a full or slow disk stops nothing, nothing is overwritten. Exit status 3
  when something is missing. Not tried on a Raspberry Pi yet:
  [docs/recording.md](docs/recording.md).

- **A USB sound card opened directly on Linux (an ALSA `hw:` device) can be sent 13 ms
  sooner**, by a program that asks: `Input::open_short` reads it in blocks of about 5 ms,
  not 10, and `Input::capture_delay_ms` says the delay to send it at, 12 ms. A card that
  keeps overrunning so (see the next entry) has failed, as 12 ms covers no longer block, and
  is read as before when it is opened again, until the program ends. Every other input
  stays at 25 ms. Inputs sent at different delays are out of step by the difference.

- **Linux cards that keep running over at 10 ms blocks get larger ones.**
  A raw ALSA card is still asked for blocks of about 10 ms (512 frames at
  48 kHz). After three overruns or underruns within ten seconds it is
  opened again at blocks half as large again (an output up to 50 ms; an
  input only as far as its capture delay covers: 768 frames at 48 kHz
  under the default 25 ms); the audio stops for the time that takes. An
  input that still runs over there stays at it and alerts, naming the
  setting: "the sound card can't keep up at 25 ms: raise the capture
  delay (--capture-delay-ms)", or that the card takes no longer block.
  The capture delay is never changed by itself. On a Raspberry Pi 5
  the loopback card overran 5 to 31 times in 20 s at 512 frames and never
  at 768. New: `Input::block_frames`, `Output::block_frames`,
  `Recorder::block_frames`, `Input::passing_errors` and
  `DeviceError::block_grown`, `DeviceError::capture_delay_short`,
  `Input::alert` and `Input::open_at_rate_within`; an input's report says
  when its block grew.
  Faster machines whose cards keep up stay at 10 ms.

- **A stream timed by PTP plays 4 ms sooner.** `anyway receive --play` allows the network 5 ms
  and the packet's length (`play_allowance_ms`: 6 ms for packets of 1 ms), not 10. Late audio
  raises it, with one short gap, as before. Two legs and recordings keep what they had. A receiver
  of an older version plays 4 ms later than one of this: update those that play together.

- **The macOS command is signed with a Developer ID and notarized by Apple**, so a copy
  downloaded with a browser runs too. A release without the signing secrets fails
  ([docs/packaging/macos-signing.md](docs/packaging/macos-signing.md)).

- **`anyway doctor` on a Mac listens to PTP.** It said the system refused ports
  319 and 320, and named `setcap`, a Linux step, though the ports were usable:
  it bound the PTP group's address, which a Mac refuses an ordinary user below
  port 1024. `net::open_receiver` binds any address there. `setcap` is named on
  Linux only.
- **Fixed in part** A PTP clock that served while its link was gone announced itself to the network for a moment when the link came back, until it heard the leader there. Where the system takes the address away with the link (macOS, and Linux with NetworkManager or DHCP), it now listens first, as at start (IEEE 1588-2019 9.2): from when the address is seen to be back, within about a second, it sends nothing of a serving port for about 6 s, and goes on giving its host its own time, so nothing there stops. `ClockStatus::listening_after_link` says so. **Left:** where the address stays (a fixed one on many Linux systems) it still sends, as before, until it has heard two Announces of the better leader (up to about 4 s at AES67's default rate), and then follows it.

- **Late time messages no longer move the network card's clock**
  (`--ptp-steer-card-clock`, `anyway ptp audio`). Several in a row that were late by
  the same still set it off by as much, up to 12 ms, and back. It now follows the time
  that the rest of the program goes by, which many messages made; while that is in
  doubt it runs on at its last good rate, for up to 40 s. It is stepped at the start
  and when that time has moved by over 1 ms, and else steered by rate, within 200 ppm.
  `card_locked` is now true on a network that scatters the messages by some
  microseconds, where it never was, and false while another leader's time is
  being measured or slewed to.

- **Fixed** a sender that pauses for a second or more and comes back with new sequence numbers and the next
  timestamp: a feed that played it repeated some 60 ms of what it sent before the pause. (With the next
  sequence number too: since beta.16.)

- **Fixed** a feed whose stream brings next to nothing, a packet now and then, took its output from a whole
  stream after 2 s and was almost silent. It takes it now once half of its audio of about the last second has
  come. A whole stream begins as fast as before, and so does one with less loss than that. A feed with more
  loss waits for as long as another is heard on its output.

- **`ptp sys` with software timestamps: "locked" and "ready for the time of day" no
  longer go on and off by noise.** One offset past 2 µs ended the lock, and software
  timestamps pass that every few seconds: on a Raspberry Pi 5 the state changed 36
  times in 5 minutes on a steady clock, and the kernel was told "not synchronised"
  each time. It locks as before, and now stays locked until the last eight offsets
  are usually more than 4 µs off, or one is more than 20 µs off. The estimated error
  given to the kernel is at least what the last eight offsets usually were. The same
  holds for `phc sys`.
- **PTP: a leader whose time runs too fast to follow is not called locked.** The
  rate followed ends at 500 ppm. A leader corrected at that rate, where our crystal
  is off the same way, or at more, left the time behind it, and it said `locked`
  for most of that: 39 s of 60 and up to 1.8 ms off with a Sync a second
  (simulated). It is `unsure` now while the rate is at its end, and streams go on as
  before.
- **PTP: a path delay that has changed for good is shown, as a possible time error.**
  Where one direction alone became longer, the clock was `unsure` for two minutes and
  then `locked`, off by half of it for as long as it lasted: 9.5 ms for 19 ms more, with
  an error of about 50 µs stated. PTP's messages do not show which direction changed, so
  `anyway ptp status` now has a note, `path_delay_changed`, with the path delay before
  and now, when it changed and the largest error that can come of it; also in `--json`
  and `--metrics` (`anyway_ptp_path_delay_change_error_seconds`). The state, "ready",
  `--wait` and the exit status stay as they were. It clears after 128 s at the old path
  delay, with another leader or on restart. In the library: `follower::PathDelayChange`,
  `follower::Status::path_delay_change` and `ptp_condition::Reason::PathDelayChanged`.
- **PTP: a path that keeps changing is no longer taken for noise.** Where the path
  delay went up and down by 1 ms every 5 s, the time was called `locked` while up to
  0.6 ms off (simulated), though the error stated allowed for it. It is `unsure` now;
  every 10 s, where it still says `locked` for a part of the time, for far less of it.
  Noise that differs from one Sync to the next is judged as before; noise that changes
  slowly over many Syncs is called `unsure` more often, and then "ready for audio" and
  "ready for the time of day" can say no for that time. Streams go on as they did.
- `anyway ptp status` with `--interface` or `--domain`: when none of the clocks that
  run is the one asked for, it names those that do, and no longer says that none
  runs.

## Anyway Stream 0.1.0-beta.18 (2026-12-30)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.18. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires `anyway-stream-proto` 0.1.0-beta.17 and Anyway Base's other
crates at 0.1.0-beta.16, or any later 0.1, and is built and tested with
0.1.0-beta.17.

What is in it, what one hears and sees first:

- **The sound is back about a second after a short break of the cable**, also on
  a switch that forgets who wanted a stream when a port's link goes. It could stay
  away for up to 125 s.
- **`anyway ptp status` says in plain words whether the clock is ready**, why not,
  and what to do. `--wait` lets a script or a service start after the clock.
- **"Locked" is no longer said while the time is known to be wrong.** The clock
  says `unsure`, and by how much it may be off. Streams go on.
- **One computer leads several networks** (`--lead-on`, Linux, off unless asked
  for): it follows the clock in one network and gives its time to up to 8 others,
  one time in all. Tried among clocks on one computer only: with real network
  cards, switches or devices of other makers it has not been tried yet.
- **`anyway ptp audio` sets a network card's clock up for audio** (Linux), for
  programs that read that clock, as PipeWire's own AES67 does. Tried with a
  simulated card only.
- **`anyway doctor` tests a network card's time stamps** (Linux), and a card that
  passes over PTP 2.1 is asked to stamp every packet, so that it locks.
- **Clocks are leader and follower in every name.** One option has a new name, and
  the old one still works; words that scripts read and names in the library
  have changed: see "What breaks".

Known limits:

- Real cards and switches: several networks led at once, and `anyway ptp audio`,
  have run on virtual networks and simulated cards only. All that is new here for
  macOS and Windows is untested on real ones, but where an entry says so.
- Several networks: Linux only, with software time stamps, and never said to be
  more exact than within 1 ms. Two of the networks led that are one, by a wrong
  cable, are not recognised. While the time is held its drift is this computer's
  crystal's: 10 ppm is 36 ms an hour. A restart of the program forgets a question
  that stood, and counts as a yes.
  With no clock in the first network for more than a day, a worse clock is taken
  without a question if this computer's crystal could explain the difference.
- `anyway ptp status` shows a question and takes no answer: that is typed where
  `anyway ptp` runs.
- With `--ptp-steer-card-clock`, several time messages in a row that come late by the
  same amount can still make the card's clock jump for a moment, and on a network that
  scatters by more than 1 µs it is never reported as locked; the time given to sound is
  not affected.
- The others are in each entry.

### What breaks

- **Scripts that read PTP's words.** `anyway ptp query`, `anyway ptp sys` and
  `anyway-bench` write leader and follower where they had the old pair of words:
  each name is in the next entry. `--ptp-unicast-leader` is the option's new name;
  the old one is still taken.
- **Programs built on `anyway-stream`.** The same words in its names, with no alias
  (next entry). `follower::LockState` has a new state, `Unsure`, in which there is
  a time: ask `LockState::has_time` where you asked `== LockState::Locked`.
  `phc_tools::ptp_sys::Followed` and `PtpSysStatus` have a new field,
  `time_error_ns`. `ptp_service::ReceiveCounts` counts messages of PTP version 1 in
  `version_1`, and no longer in `malformed`.

### Added: keywords and channel names in a send's description

`SendConfig::keywords` (a session `a=keywds:` line) and `SendConfig::channel_names`
(the media `i=2 channels: Amp L, Amp R` line, as Dante writes it). Refused: names that
are not one for each channel, or not 1 to 31 bytes, or have a comma, NUL, CR or LF
(`SendError::ChannelNames`); keywords of more than 64 bytes or with a NUL, CR or LF
(`SendError::Keywords`). `send_session::check_channel_name` and `check_keywords` ask
first. Without either the description is unchanged. Needs `anyway-stream-proto`
0.1.0-beta.17 (`sdp::Words`, `Sdp::keywords`).

### Added: a send described anew while it sends

`SendSession::describe(name, channel_names)` gives an open send a new session name
and new channel names, checked as at the open (`SendError::ChannelNames`; a refusal
changes nothing). It is a new version of the same session, announced with the next
packet: the `o=` session version rises, and session id, origin, group, port, SSRC,
payload type and keywords stay. The RTP stream is not touched (its sequence numbers
and timestamps run on), and the old announcement is not withdrawn. True if the
description changed. It allocates: call it between packets, on the sending thread.

### Changed: clocks are leader and follower

The old pair of words is gone from every name and text of ours; IEEE 1588's
own roles are timeTransmitter and timeReceiver, as IEEE 1588g has them.
Nothing changes on the wire, nor in what a clock does.

- `--ptp-unicast-leader` is the option to follow a clock by address.
  `--ptp-unicast-master` is still taken; the help no longer shows it.
- `anyway ptp query`, its JSON too, writes `timeReceiverOnly`,
  `offsetFromTimeTransmitter` and the port states `TIME_TRANSMITTER`,
  `PRE_TIME_TRANSMITTER` and `TIME_RECEIVER` for `slaveOnly`,
  `offsetFromMaster`, `MASTER`, `PRE_MASTER` and `SLAVE`. A script that reads
  them has to be changed.
- The status line of `anyway ptp sys` has `leader_port=` for `master=`, and
  other status lines and messages say "leader" (`PTP no leader`).
- The report of `anyway-bench` has `ptp_follower_leader` for
  `ptp_follower_master`. Between two machines it still sends the names that
  0.1.0-beta.17 and before read, and reads both, so versions can be mixed.
  The lock state it reports is `noleader` where it said `nomaster`; a report
  about a peer of 0.1.0-beta.17 or before shows the new word too.

**Breaking** in the library, with no alias. `anyway-stream`:

- `ordinary_clock::Role::Master` is `Role::Leader`.
- `ordinary_clock::PtpEvent::MasterLost` is `LeaderLost`.
- `ordinary_clock::PtpEvent::MasterContested { master }` is
  `LeaderContested { leader }`.
- `ordinary_clock::PtpEvent::AnnounceIntervalDiffers { master, .. }` is `{ leader, .. }`.
- `ordinary_clock::PtpEvent::UtcOffsetDisputed { masters_s, .. }` is
  `{ leaders_s, .. }`.
- `ordinary_clock::ClockConfig::master_capable` is `leader_capable`.
- `ordinary_clock::ClockConfig::unicast_masters` is `unicast_leaders`.
- `ordinary_clock::ClockStatus::master_minor_version` is
  `leader_minor_version`.
- `ordinary_clock::ClockStatus::master_contested` is `leader_contested`.
- `ordinary_clock::ClockStatus::master_syncs` is `leader_syncs`.
- `ordinary_clock::ClockStatus::master_announces` is `leader_announces`.
- `ordinary_clock::ClockStatus::master_sync_log_interval` is
  `leader_sync_log_interval`.
- `ordinary_clock::ClockStatus::master_announce_log_interval` is
  `leader_announce_log_interval`.
- `follower::LockState::NoMaster` is `NoLeader`.
- `follower::Status::master` is `leader`.
- `follower::Follower::master_contested` is `leader_contested`.
- `ptp_service::ClockProperty::master` is `leader_port`.
- `ptp_unicast::MAX_MASTERS` is `MAX_LEADERS`.
- `ptp_unicast::UnicastMaster` is `UnicastLeader`.
- `ptp_unicast::UnicastConfig::masters` is `leaders`.
- `ptp_unicast::UnicastStatus::masters` is `leaders`.
- `phc_tools::ptp_sys::Leader::master` is `port`.

`anyway-card-bridge`:

- `BridgeError::NoMaster` is `BridgeError::NoLeader`.

### Fixed: a stream is back about a second after a short break of the cable

On a switch that filters multicast, forgets what a port wanted when its link
goes, and does not ask again, a stream could stay away until the switch's next
question (up to 125 s) after its cable had been out for about a second or less.

- **Cause:** the system tells the switch that a group is wanted only when the
  last of a program's sockets leaves it and the first joins again. A second
  listener opened beside a stream that had gone silent (Anyway Route opens one
  after a second, to say who sends) did not leave with the others when it was
  opened after the link was back, so nothing was ever told.
  Now it takes its part in every try still to come.
- A link's return is noticed within about 0.15 s, was up to 1 s. On Linux by the
  kernel's count of link changes as before, so no break is too short; on macOS by
  a look every 100 ms and on Windows every 250 ms, untested on a real machine there.
- While the stream stays silent the group is joined again after 1, 2, 6, 14, 30
  and 36 s, was 2, 6, 14 and 30 s: a Linux bridge may take nothing for the first
  second after its link is up, a switch with a spanning tree for 30 s.
- A link that comes and goes makes this start again once a second at most. A
  group that is heard is not left, and nothing is sent where the link stayed up.
- Measured with 600 breaks of 5 to 1,500 ms on a Linux bridge that forgets: back
  after 1.6 s at the latest; with a second listener it was up to 134 s, without one
  3.0 s. `scripts/short-break.sh` measures it, in network namespaces.

### Fixed: a PTP clock that said "locked" while its time was wrong

- **The leader's clock is being corrected.** With a leader that was moved at
  185 ppm our time was 0.5 ms off, and "locked" throughout. The clock now says how
  far off its time may be from the second Sync that shows it, and calls itself
  `unsure` over 50 µs. It is right again after 4 s, not 14 (simulated, 8 Syncs a
  second, quiet network). Streams go on throughout; the time is put right at
  200 ppm, which nobody hears.
- **The way to the leader became longer.** The old path delay stayed in use, for up
  to two minutes or, over 10 ms, for good: locked, and off by the whole change. The
  clock is `unsure` now, by as much as it may be off. If only the way back takes
  longer, the Syncs show that the time is right, and it stays locked.
- Messages that a busy network holds up for a second or more make a clock `unsure`
  too.
- Half of what one direction always takes longer than the other shows in no message.
  It is not in the figure, and the line says so.
- Where the system stamps no departure (macOS, Windows), a send call that was held
  up no longer makes the way to the leader look shorter than it is.
- `anyway ptp`, `anyway receive` and `anyway ptp sys` show it; in the library it is
  `LockState::Unsure` and `Status::time_error_ns`.

### Fixed: PTP 2.1 leaders on cards that pass over PTP 2.1 (Linux)

- On a Raspberry Pi 5, `--ptp-hardware-timestamps required` never locked to a
  leader of PTP 2.1 when the card's receive filter was "PTP version 2 events", as
  linuxptp leaves it: the card then stamps PTP 2.0 alone. The card is now asked to
  stamp every packet, where it offers that. A setting that is on already is kept,
  and widened to every packet when 8 Syncs of the leader in a row come without a
  stamp. A card that offers "every packet" and then stamps none is set to PTP's
  filter instead.
- With `auto`, a card that cannot stamp the leader's Syncs at all is given up after
  8 of them, for software stamps; before, never, if anybody else's messages were
  stamped. So is one whose clock (`/dev/ptpN`) cannot be read any more. `anyway ptp`
  and `anyway ptp sys` say so once, with the reason, and with the command where only
  the right to set the card is missing.
- Leading, on a card that passes over PTP 2.1 whatever is done: a follower of
  PTP 2.1 is answered with software timestamps (with `required` not at all,
  which is said), and the others keep the card's.
- The card's stamp setting is put back as it was when the last clock of the program
  on that card ends, unless another program changed it or may use it. Before, the
  card was left on.
- In the library: `HardwareStatus::why` and `delay_reqs`,
  `HardwareRefusal::ArrivalsUnstamped`, `ArrivalsNotPermitted` and
  `DeparturesUnstamped`.

### Fixed: setting the network card's clock (`--ptp-steer-card-clock`)

- **One time message alone moved it.** A single Sync, forged or late, set the card's
  clock by as much as it was off, and the next one set it back. Now it is stepped
  only by a Sync that agrees with the time followed, which many Syncs made, or when
  4 in a row say the same. While the clock is held to the leader, one that is over
  0.1 ms off is not used.
- **It was called locked after its leader was gone.** `card_locked` of `anyway ptp
  --measure` (`HardwareStatus::servo_locked`) kept its last value when the Syncs
  stopped. It is false once none has measured the card's clock for 5 s.
- It says which other programs run that may set the card's clock too, and
  `anyway phc gnss` refuses beside an `anyway` that does.
- Another user of the computer could keep `anyway phc`, `ptp sys` or this option
  from starting by calling a program of theirs `ptp4l`. Only programs of root, of the
  user they are known to change to, and your own count now.
- In the library: `HardwareStatus::held` (8 Syncs within 20 µs), `measured_age_ns`,
  `passed_over_age_ns` and `last_step_ns`; `PtpService::card_steps`, `CardStep` and
  `holds_card_clock`; `phc_tools::linux::may_run`, `arguments` and `runs_by_name`.

### Added: `anyway ptp status`: is the clock ready, and why not

(`anyway-stream`, `anyway-cli`.)

- **`anyway ptp status`** says in plain words what the PTP clocks of Anyway on
  this computer are doing, whether they are ready for audio or for the time of
  day, what stops them and what to do. `--wait 60` waits until ready, so that a
  script or a service can start after the clock. Exit status 0 ready, 3 not, 1
  when none runs. `--json`, `--metrics` and `--watch` for programs. See
  `docs/COMMAND.md`.
- It says "locked" only where the clock does, and that agreement with a leader is
  not accuracy. Where it is not known why a clock is not ready, it says that.
- Ready for audio is also a clock that is `unsure` by up to 1 ms: streams go on by
  it. It is not ready for the time of day.
- Not ready: a clock that leads while its cable is out or the system refuses what
  it sends; one that follows by a way it has not measured for 128 s, or not since
  the time or the way changed; one whose process has ended; and with
  `--ptp-steer-card-clock` one whose card is not held to the leader.
- Among what it names: devices in another PTP domain; delay requests that are no
  longer answered while the clock stays locked on the old delay; peer to peer
  against end to end; two clocks that both lead; only PTP version 1, PTP straight
  over Ethernet, or gPTP; Syncs without the Follow_Up they promise, or without the
  network card's stamp; a leader that is 37 s or 36 s behind, or stands in 1970; and
  with `ptp sys` that the leader's date was not checked, where the computer did not
  know the time itself.
- `anyway ptp` prints the same, on standard output, when it changes, and
  `anyway ptp sys` on standard error, beside the lines they had.
- `anyway doctor` names PTP version 1, PTP straight over Ethernet (looked for with
  root), gPTP and a clock that never announces in the same words.
- In the library: the module `ptp_condition` (`Watch`, `Condition`, `Reason`),
  `phc_tools::run::run_ptp_sys_watched` and `PtpService::interface`.
- Tried in network namespaces on one computer, against linuxptp's ptp4l and a
  sender with one planted fault at a time (`scripts/ptp-status-lab.py`). Not
  tried: switches and Dante devices, Wi-Fi, a Mac or Windows clock, and `ptp sys`
  steering a real clock (it steered a pretended one).

### Added: `anyway ptp audio`: the network card's clock follows the audio leader

(`anyway-stream`, `anyway-cli`.) For programs that read the clock in the network
card: PipeWire's own AES67, and Inferno. Anyway Route, `send` and `receive` do not
need it. Linux with systemd, and a card with a clock. See `docs/ptp-audio.md`.

- `anyway ptp audio` looks, says what it would do and changes nothing. `sudo
  anyway ptp audio on` asks and sets up a service that follows from every start,
  `status` says how it stands in the words of `anyway ptp status`, and `off`
  takes back what `on` did, also when that was broken off, and names what it left.
- NTP keeps the time of day: the service has no right to set the computer's clock.
- It refuses beside chrony where that uses the card, beside another PTP program that
  may set the card, and on a card without a clock.
- A local socket, `/run/anyway-ptp-audio/management`, answers PipeWire's question
  whom the clock follows (its `ptp.management-socket`), in every PTP domain and at
  once. It names the leader only while the card's clock is held to it.
- Other users of the computer cannot stop the service, change its program or keep
  PipeWire waiting, and an update that does not work leaves the one that did.
- Tried in virtual machines with a simulated network card (Fedora 45, Debian 12
  and 13), with PipeWire 1.6.12's AES67 on it. Not tried: a real card, a Raspberry
  Pi, a Dante device, Inferno, a real sleep.
- In the library: `PtpService::answer_management_here`, `ptp_service::Standby` and
  `run_identity`; `ptp_condition::CardClock`; `timestamping::check::inspect_named`,
  `clock_of`, `put_setting_back`, `clock_time`, `clock_rate` and `set_clock_rate`;
  `net::system_clock_synchronised`.

### Added: `--interface` takes a name

- `--interface eth0` is taken as well as the interface's address, by every command.

### Added: `anyway doctor` says what the network card does with PTP's stamps

- A new check, `stamps`: whether the card stamps PTP packets going out and
  coming in, has a clock of its own, takes PTP 2.0 and 2.1, whether its setting
  is on and a PTP program runs on it, which right is missing and the command that
  gives it, and the driver and kernel. It sends nothing and sets nothing. In the JSON the check
  has the same facts as a `data` object.
- `anyway doctor --stamp-test` (Linux) sends 160 Delay_Reqs on a domain nobody
  uses, and says how late the slowest stamp came and how many did not. It
  refuses while a PTP program runs on the card, or may, and while the card's
  stamps are on; it puts the card's setting back.
- `anyway-stream`: `timestamping::check` (`inspect`, `listen`, `live`).

### Added: one clock for two networks

For a computer that stands in two networks (`anyway-stream`, `anyway-cli`).
Linux so far: elsewhere it is refused, and says so. Off unless asked for;
without it nothing changes on the wire.

- `anyway ptp --interface A --lead-on B` gives the time of A's network to B's.
  It names A's grandmaster only while it gives that clock's time. When that is
  lost it goes on with the time it had, in its own name; when it jumps, B
  follows after 16 s, or after a yes with `--lead-ask`. It is quiet for a better
  clock at B, never follows there, and says no better than "within 1 ms", or
  than it knows its own time to be. A yes
  is for the one jump that was shown: when it is another one, it is asked again.
- It sends nothing before it has listened for 6 s and the clock at A has been
  locked for 16 s.
- In the library `PtpService::lead_on`, `LeadingPort`, and the module
  `leading_port`. The rules, and where they depart from IEEE 1588-2019, are in
  `docs/how-it-works.md`.
- Tried among linuxptp 4.4 clocks in network namespaces on one computer. Not
  tried: real cards and switches, other makers' devices.

### Added: one clock for several networks

- `--lead-on` can be given more than once (`anyway-stream`, `anyway-cli`): one
  computer follows the clock in one network and leads up to 8 others. All get
  one time under one name, also while it is held after the clock is lost, and
  step together. A pulled cable, a rival, a flood or a sending that hangs in one
  network changes nothing in the others. Linux so far, software timestamps.
- A question about a jump of the first network's clock is asked once, and one
  yes is for all. A line for each network says what it gets.
- Changed for one network too: when the first network's clock comes back worse
  than it was *and* more than 1 ms away, or jumps for the third time within 10
  minutes, a person is asked before the other networks follow. With
  `--lead-unattended` they follow by themselves after 16 s, as they do after any
  other jump. Until somebody answers, the networks led keep the last good time
  together. But for these two cases one leading port sends byte for byte what it
  did, where nobody is asked.
- A question that stands is printed once an hour, not each time its figure moves
  by 1 ms, and a yes counts while it drifts. A port that asks about a jump goes
  on by itself when that jump is over. `Question::is_as_shown` says when a
  question is to be shown again.
- A question that stands is not answered by waiting: a worse clock is not taken
  because the computer's crystal may have drifted that far meanwhile.
  After a third jump it ends by itself once the clock has been steady for an hour,
  is no worse than before, and differs by no more than the crystal explains.
- "Worse" is measured against the best clock that led the first network with this
  time. It is forgotten after 24 h in a row on a lesser clock, or on this
  computer's own, so that a good clock that was there for a minute does not make a
  site ask months later.
- `anyway ptp status` shows each network led and a question that waits: what is in
  doubt, by how much the time would jump, for how long it has been asked, and how
  to answer. It says, as the screen and the question do, which networks get no time
  until then, because their cable was out or they were joined meanwhile. With
  `--json` these are `leads` and `questions`, with `--metrics`
  `anyway_ptp_lead_gets_time` and `anyway_ptp_question_age_seconds`. `--watch` tells
  of a question when it is asked and when it is over, with `--json` also of one that
  was open when it started.
- With standard input closed, as in a service, nobody can answer, and `anyway ptp
  --lead-on` says so: a restart counts as a yes to a jump, or start it with
  `--lead-unattended`.
  An address that no interface has yet does not end it: that network is joined
  when it is there. Another address in the same subnet ends nothing either.
- In the library `PtpService::leads` has a line for each port and each question
  once; `LeadConfig::unattended`, `Jump::doubt`. `LeadStatus::stands_still_ns`
  names a port whose thread hangs.
- Tried in simulation and among linuxptp clocks in network namespaces. Not
  tried: real cards and switches, other makers' devices. Two of the networks
  led that are one by a wrong cable are not recognised yet.

### Added: a look at the clocks of two networks

For a computer that stands in two networks (`anyway-stream`, `anyway-cli`).
Linux so far: elsewhere it is refused, and says so.

- `anyway ptp-look --interface A --lead-on B` listens in both and says who
  leads in each, how far their times are apart, and which clock the second
  network would follow if it were given the first's time. What it compares is
  what would be sent: one step more, and no better than within 1 ms. It sends
  no PTP message.
- In the library: `foot::Foot`, an interface with sockets held to it, so that
  two networks with the same addresses are not mixed up; `ptp_look::PtpLook`,
  `LeaderSeen` and `Winner`; `ravenna::describe_url_through`, which fetches a
  description through one interface.

## Anyway Stream 0.1.0-beta.17 (2026-12-26)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.17. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.16 of its crates, or any later
0.1, and is built and tested with 0.1.0-beta.16. Nothing breaks (checked
with `cargo semver-checks` against 0.1.0-beta.16: no break found). Update
from 0.1.0-beta.16 as it is.

What is in it, what one hears and sees first:

- **PTP by address (off unless asked for).** For a machine that no PTP
  multicast reaches, as behind a router: `--ptp-unicast-master ADDR` asks a
  clock at an address for its time, and `--ptp-unicast-serve` gives this
  machine's time to those that ask. Without the flags nothing changes on the
  wire. Limits: IPv4 only; tried between two subnets against linuxptp 4.4 on
  one computer, not against a grandmaster of another make; with a route that
  changes every 5 s and one Sync a second, the time was (in simulation) over
  1 ms off for 9 % of the time and 9 ms at worst, with 8 Syncs a second for
  0.6 % and 3.6 ms (`docs/how-it-works.md`).
- **A unicast send stops when its receiver is gone** (AES67-2023 6.3), and
  goes on by itself when it is back. Both ends send RTCP reports on unicast
  streams about every 5 s. `--keep-alive watch` never stops, `--keep-alive
  off` is as before. A machine that is there but never says a port is closed
  (many firewalls) is sent to on and on.
- **A link over a long line follows the other end to a new address.** A
  round trip of 50 ms or more used to lose the sound one way for 2 to 31 s
  when a router gave a new port; that needs Anyway Base 0.1.0-beta.16. A link
  that has just begun asks for a lost packet after 3 to 4 ms, not 160 ms.
- **A change of a relay's taps has no gap** when the source runs.
- **A sound thread is never held by a terminal:** the sound libraries print
  nothing from a device thread.
- **A debug build of `anyway.exe` runs on Windows.** It overflowed the main
  thread's 1 MiB stack before it read an argument (even `--version`); the
  command now runs on a thread with 16 MiB. The release build, which is what
  is published, was not affected.

Known limits are given in each entry, as the branches say them.

### Added: PTP by address

For a machine that no PTP multicast reaches, as behind a router
(`anyway-stream`, `anyway-cli`). Off unless asked for; without it nothing
changes on the wire. Needs `anyway-stream-proto`
0.1.0-beta.16 (`ptp::signaling`).

- `anyway ptp`, `receive` and `send` take `--ptp-unicast-master ADDR`, up to
  8 times: the clocks at these addresses are asked for their time (IEEE
  1588-2019 16.1, 17.4) and the best is followed. The machine then gives no
  time to others, and says so as it starts. `anyway ptp` says of each address
  what it does. IPv4 only.
- The same commands take `--ptp-unicast-serve`: while this machine's clock
  leads, it gives its time to machines on its own subnet that ask by address,
  and to those listed with `--ptp-unicast-client ADDR` beyond it. Multicast
  goes on beside it, message for message as before.
- A clock that stops answering Delay_Reqs, one over 10 ms away, and one the way
  to which changes, do not keep the lock on a path delay that no longer holds,
  and are left for another that is there. The rules are in `docs/how-it-works.md`.
- Clients get the time at which a Sync left, also when it waited in the queue of
  a busy link (Linux, where the driver stamps). What somebody can make the clock
  send by forging an address is in `docs/trust-and-the-network.md`, with figures.
- In the library `PtpConfig::unicast`, `PtpService::unicast_status()` and
  `unicast_serving()`; new module `ptp_unicast`; `Transmit::to`;
  `Sent::UnicastSync`; `timestamping::Refusal::ByAddress`.
- `anyway ptp --measure` has `minus_system_tai_ns`: the time given less the
  system's own.
- Tried between two subnets against linuxptp 4.4 (`scripts/unicast-ptp-lab.sh`),
  on one computer. Not tried: a grandmaster of another make, macOS, Windows.

### Fixed: the libraries print nothing on a sound thread

- **Fixed** (`anyway-stream-audio`): the error callback of a capture started by `start_capture` wrote the device's error on stderr, on the device's thread. A terminal that is full or paused held that thread up, and a closed stderr made `eprintln!` panic. The error is counted for the input's priority watch, as before, and written nowhere.
- **Fixed** (`anyway-card`, macOS): the sound card library wrote "Core Audio answered ... requests for the card's memory with values meant for other requests" on stderr once per process. It no longer writes; the caller has `AccessError::AnswerNotForUs`, and `AttachError::AnswerNotForUs` says the same words when displayed.

### Fixed: a change of a relay's taps had a gap of a packet or two

- **Fixed** (`anyway-stream`): `RelayControl::set` took a source that runs for one that had stopped, until its next
  packet: the channel fell to silence for about 2 ms, up to 7 ms with packets of 4 ms. A tap taken less than a
  second before it is set, whose source has brought something since, is now heard at once. So take the new
  tap the shift and a packet before you set it. One set later than that, or whose source brought nothing, is
  silent until something new comes, as before.

### Fixed: a link that had just begun could ask late for what was lost

- **Fixed** (`anyway-stream`): in the first moments of a link its round trip is not known yet, and 100 ms was
  taken for it. On a line that is quicker than that, a copy of a lost packet could be taken for a packet out of
  order. The link then waited up to 160 ms before it asked for a lost packet, for the next 10 to 20 s, and a
  copy that was lost too was not asked for in time: a break of a millisecond or more in the audio. It asks
  after 3 to 4 ms now, as it does later.

### Added: a unicast send stops when its receiver is gone (AES67-2023 6.3)

- **Changed** `anyway send --dest <unicast address>`: it watches the receiver,
  stops within 60 s when it can tell that it is gone, asks for it every 2 s,
  and goes on by itself when it is heard. A machine that is there but never says
  that a port is closed (many firewalls) is sent to on and on. Before, it sent for ever. A receiver never heard is still sent
  to, now with a warning; `--conformance aes67=strict` gives it up.
  `--keep-alive watch` never stops, `--keep-alive off` is as before.
- **Added** RTCP reports on unicast streams, both ways, about every 5 s, on the
  port after the stream's (`--rtcp off` on `send` and `receive`). None on
  multicast streams. A receiver's firewall has to let that port in; without it
  the sender goes by pings and refused ports.
- **Added** (`anyway-stream`) the module `keepalive`; `SendConfig::keep_alive`
  and `reports`; `SendSession::keep_alive`, `stopped` and
  `leg_stopped_packets`; `Sent::stopped`; `ReceiveOptions::no_reports`. A
  unicast `SendSession` now has a thread of its own for each leg. In the
  library nothing stops unless asked: `KeepAlive::Watch` is the default,
  `KeepAlive::Stop` is what the command uses.
- Tried on Linux, between Anyway Stream programs. On one real Windows 11 machine,
  pings and refused ports within the machine itself. On macOS they are built and
  not tried.

## Anyway Stream 0.1.0-beta.16 (2026-12-26)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.16. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1, and is built and tested with 0.1.0-beta.15. Nothing breaks (checked
with `cargo semver-checks` against 0.1.0-beta.15: no break found). Update
from 0.1.0-beta.15 as it is.

What is in it, what one hears and sees first:

- **A stream that plays goes on playing until the one that replaces it is
  there.** A stream added to an output no longer cuts off what plays while
  its own audio is not there yet, and a stream that is already being
  received sounds in the next block. A program that took a young feed for
  an unheard one has to ask `PlayerStats::start()` instead, and Anyway
  Route needs its next version for that (see "Changed: a stream switched to
  sounds at once").
- **A computer in two networks hears only the network it listens in.** With
  the same multicast group in both, a receive could play, or list, a device
  of the wrong one. Linux; Windows and macOS keep the networks apart by
  themselves.
- **A moved or replugged network port is followed.** A receive or a PTP
  clock whose interface was made again within a second, or whose address
  moved to another interface, goes on within about a second.
- **A stranger on the second path of a redundant pair is not played** when
  the true sender is silent for a moment; a pair goes by the address the
  packets come from.
- **A full list of streams (SAP) leaves room for new devices:** one sender
  with very many announcements no longer keeps every new device off it.
- **A sound input's thread asks for real-time priority** (Linux), so a busy
  computer holds it off less: fewer late stamps and double clicks.

Known limits are given in each entry, as the branches say them.

### Changed: a stream switched to sounds at once, and what plays goes on until it is there

- **Changed** (`anyway-stream-audio`): a feed added to an output that has run for 200 ms no longer listens to
  the sound card for 200 ms first. The mixer remembers what the card asked for in the last 200 ms, and the feed
  starts from it, at the delay it had before. It also counts what was received before it was added. On a
  simulated card, a stream received already sounds in the next block (190 to 200 ms before), and a new one
  timed by PTP once its delay's worth has come: 10 ms and the card's delay. A new one timed by its own packets
  is still listened to for 200 ms, because its clock is new too.
- The feed listens as before when the card has just been opened, and for what is missing of 200 ms after an
  underrun, a sleep, another buffer size, or a delay that moved by more than 5 ms.
- **Changed:** a feed takes an output that another is heard on only when its own audio is there, however long
  that takes. Before, 200 ms after it was added it took the output, silent or not: a stream that had stopped,
  or was in a gap, cut off what played. A stream that is never whole (it loses packets all the time, or comes
  later than a pair's allowance) takes it once its packets have come for 2 s with no gap, holes and all; most
  with some loss do after 200 ms. One of which nothing comes, or all
  of it too late to be heard, never does. A gap that began less than some 5 ms
  before cannot be seen yet: with short blocks a feed may still begin just before it.
- A feed whose stream has brought nothing for 5 s gives its outputs up after 200 ms to one that has packets.
  A feed whose stream has brought no packet since it was added counts as gone at once, not after 5 s.
  Alone on its output a feed begins after 200 ms as before.
- What is counted begins at the stream's last restart and at the channel's own first audio. A new feed plays
  nothing of a sender while another sends in its place, nor of what was sent before a pause.
- **Fixed** a sender that pauses for a second or more and goes on with the next timestamp: a feed that played it
  repeated some 60 ms of what it sent before the pause.
- **Fixed** a feed removed in the block in which another takes its output: it faded twice, and the sound dipped
  by 2.5 dB for some milliseconds.
- **`LinkOffset::SETTLES_MS` no longer says how long a feed is silent.** A program that took a feed younger than
  that for unheard has to ask instead: **Added** `PlayerStats::start()` (`FeedStart`: waiting, began, never),
  `Output::remove_unheard()` and `MixerCommand::RemoveUnheard`, which take a feed back only if nothing of it
  has been heard. Began is said when the change is over: from then on the old feed and its channels can go.
  A feed that waits is played unheard, and its `PlayerStats` count that; if its output is closed, it says never.
- **Added** (`anyway-stream`) `LinkOffset::card_was()`, `RingReader::stream_from()`, `RingReader::held_from()`,
  `ClockSource::began_ns()`, `StreamClock::began_ns()` and `SharedStreamClock::publish_from()`.

### Changed: the thread that takes a sound input's audio is real-time (Linux)

- It had ordinary priority, so a busy computer could hold it off: late stamps, and audio lost once the
  card's buffer ran over. Now it asks for real-time priority itself, some three seconds after the input is
  opened, below the threads that send, play and keep the clock. Where the system refuses, and on a computer
  with one processor, everything is as before.
- Only a thread that is seen to wait for its device is promoted. One that goes round without waiting
  (ALSA's `null` device) would keep a processor for itself: it never is, and a promoted one that begins to
  is put back within a second, also when the device gives neither audio nor an error (for good then). After
  three errors in a row, or a lump of audio after a stall, it is tried again after ten good seconds.
- **Added** (`anyway-stream-audio`) `Input::priority()` and `Recorder::priority()` with `InputPriority`;
  (`anyway-stream`) `realtime::current_thread_use()` with `ThreadUse`,
  `realtime::promote_current_thread_below()` and `realtime::demote_current_thread()`.
- Not yet tried with a real sound card.

### Fixed: a redundant pair, one path of which comes in another format

- A path in another sample format than described (other channels, or 16 bits for 24) is not played while
  the other path brings the same stream (the same SSRC, as a true pair has) as described. Before, the pair
  was silent when the wrong path's packets came first, and the wrong path showed as active when they came
  second.
- Such a path is said to disagree after a second, and does not count as protection.
- With no such path, the stream is silent and counted in `misframed`, as before: a right path under another
  SSRC is not taken, as nothing tells it from another sender.
- **Added** (`anyway-stream`) `LegCounts::format_differs` and `LegDisagreement::Format`.

### Fixed: a stranger on a path of a redundant pair was let in by a silence

- When another sender used the address of a pair's second path, or of both, a short silence of the true
  sender let it in, and it stayed after the true one was back (beta.14 and 15 too). A pair now goes by the
  address the packets come from: only one that has brought the stream, or that is named for it (source filter,
  origin, the program), can restart it. Another sender's packets are not played, however long the silence.
- The true sender plays at once when it is back, also under a new SSRC. When a stranger was heard first, it
  gives way as soon as the origin's address brings the stream.
- An address named with `follow_sender()` (or the origin) stays the one played: the device before it is a
  stranger from then on, also on the other path and after a pause; so is one whose name was taken back.
- **Changed:** some pairs that played by themselves are silent now, and it is said: a device back with another
  address and another SSRC (or its numbers from the start again), a spare with an address of its own, and, once
  the first path is gone, two cards with another SSRC on each path, a second card not heard before, or a restart
  behind a relay that changes the bytes. And a step back: a stranger heard first, with nobody named, plays until
  it stops, where the true pair took over before.
- What helps is a source filter or an origin that sends, or `follow_sender()` for every path. Picking the
  stream again plays whoever is heard first, so only while no other sender is there. Single paths are as before.
  So are senders behind one gateway, which have one address.
- **Added** (`anyway-stream`) `ReceiveSession::leg_senders()` with `LegSender` and `RefusedSender`,
  `ReceiveSession::follow_sender()` to name an address, `LegCounts::strangers`, `LegDisagreement::Sender`, and the events `StrangerRefused`, `StrangerGone` and
  `OnlyStrangers`, which also says whether several devices send there.

### Fixed: one sender could keep every new device off the list (SAP)

- The list has 1,024 places (4 MiB), and they went to the first who came: one host with that many
  announcements kept every new device out. Now there is a quarter more for senders with few sessions, while
  another has many. Nothing that is listed gives way.
- One sender takes at most half of what is left of that quarter, so it takes about ten addresses to fill it.
- A new version of a listed session, of up to 2 KiB, is always taken; it was refused, and the old one
  dropped, when the 4 MiB were full.
- So more is held than `MAX_SESSIONS` and `DirectoryLimits` say: **added** `MOST_SESSIONS` (1,280),
  `DirectoryLimits::most_sessions()` and `most_bytes()`. A program that keeps a list of its own of what is
  announced needs room for that many: what it leaves out is not told again.
  With `usize::MAX` for "no limit" in `DirectoryLimits`, both add up with saturation (they overflowed).

### Added: two sends of one program to the same multicast group are said

- The default group is 16 bits of a hash of the sender's address and the stream's name, so two streams get
  the same one now and then (of 64 streams, in 3 of 100 programs). When another stream of the program is
  sent from the same address to the same group and port, `SendSession::warnings()` names it (for programs
  that embed the library), for a person to give one of them another group. No address changes by itself.
- Not looked at: the streams of other programs and devices. Anyway's receivers take only the packets of the
  sender that the stream's description names.

### Fixed: `anyway send` and `receive` hung when standard error was not read from the start

- What they say as they start waited for a paused terminal, or a pipe that nobody reads, before anything was
  sent or received. It is written by a thread of its own now, like what they say later, and the errors of a
  sound input too. So are the first lines of the other commands. Not what the system's sound library writes
  there by itself (ALSA, when an input cannot be opened).

### Fixed: a double click in a send at each hold-up of the same length

- Blocks of a sound input held off alike, two or three in a row by the same time, passed for a loss each time
  and made a double click. After one that was taken back, that input waits for the fourth block. So it comes
  once as a rule; on a busy computer now and then a few times.

### Added: what passes sound from one network to the other

- **Added** (`anyway-stream`) what a computer in two networks needs to pass sound from one to the other; nothing in the `anyway` command uses it yet, and nothing changes for a stream that does not ask for it:
  - `ReceiveTarget::by_its_interface_only()`: a stream sent to this computer's own address is taken only as it comes in on that interface, not through the other network's; by any interface that holds the address, and refused with no interface named (0.0.0.0). Linux and macOS (tried on Linux); refused on Windows for now.
  - `SendConfig::passed_on` and the module `passed_on`: a mark in a stream's description, `a=anyway-passed-on:NETWORK`, that says which network it was passed on from, and `is_passed_on()` to leave such a stream out, so that none goes round for ever. Without it descriptions are byte for byte what they were.
  - `ReceiveSession::transit_seen()`: how long the packets of the last second were under way by our clock. A sender on another clock is told by it, also one whose description says only that its time is traceable.

### Fixed: a computer in two networks, interfaces that change, and sockets of one user that share a port (Linux)

- **Fixed** a computer in two networks (two cards, or two VLANs) that could play, or list, a device of the wrong one (`anyway-stream`, `anyway`): when both networks use the same multicast group, and another stream, session or program on the computer listened to that group in the other network, a receive was given that network's packets too. It played them unless the stream's description names its sender, and then too if the wrong device has the same address in its network. A stream on two paths with a group for each could take a wrong device's packets in the same way, and streams announced over SAP in one network were listed in both. Now each hears only the interface it was started on. Seen and mended in network namespaces with two cards, two VLANs and two bridges. Linux only: Windows keeps the networks apart by itself (seen on one real Windows 11 machine with two network ports, with packets it sent itself), and macOS too (read in its source, not tried). With interface 0.0.0.0, every network is heard as before.
- **Fixed** on Linux, sockets of one program, or of two run by the same user, that listen to one group and port, and of which only one is to have a packet: the system could hand it to another of them, which dropped it (`SO_REUSEPORT`; Linux 6.9 and later, read in its source; measured on 6.12 and 7.2, and not so on 5.15 and 6.6). Of two streams on one group told apart by their senders, one stayed silent in 4 starts of 8. Two PTP services on two interfaces of one computer went deaf by the same cause (12 of 16 clocks started). A group's sockets share the port by `SO_REUSEADDR` now. Another program of the same user that shares the port by `SO_REUSEPORT` alone can still be there first, and is kept apart too; it can no longer start while one of ours listens to that group and port.
- **Fixed** a receive that fell silent for good when its interface's address moved to another interface within a second (a card put in a bridge, an adapter plugged in again quickly): it joins its group there within about a second.
- **Fixed** on Linux, a receive that fell silent for good when two interfaces held its address at the start and the one the system had joined its group on went away: it goes on by the other within about a second (`anyway-stream`).
- **Fixed** a PTP clock that served nobody any more, though its status said that it serves, when its interface was made again within a second (an adapter plugged in again) or its address moved to another interface. It serves again within about a second, and counts it in `interface_resets()`.
- **Fixed** on Linux, of two PTP services of one program that serve in two networks, only the one started last got what followers ask by unicast ("hybrid" followers), so those of the other had no answer. Each now gets its own network's while it serves, from Linux 5.7 (before that only with the right `CAP_NET_RAW`). One that only follows, or is quiet because a better clock serves, or runs beside another program with a PTP service (ptp4l, or a second one of ours), leaves them as before. A PTP event message sent by unicast that comes in by another interface is no longer counted in `off_link_discarded` while the service serves: the system does not give it to the service any more. That no other program has port 319 is believed only after two looks in a row (a look of the system's list can miss a socket when sockets are crowded).
- **Added** `ClockStatus::another_program`: another PTP program (ptp4l, say, or a second one of ours) runs on this computer. `anyway ptp` says when one comes and when it goes: let only one of them serve, as they may not hear each other. Linux only.
- **Added** `Membership::moves()` (`anyway-stream`): how often the interface that holds the address was found to be another one, for a program that has more set up for it than the group.

## Anyway Stream 0.1.0-beta.15 (2026-12-25)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.15. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1, and is built and tested with 0.1.0-beta.15. Nothing breaks (checked with `cargo semver-checks` against 0.1.0-beta.14: no break
found). Four entries change what a user hears or sees: the crossfade
between streams, how a send follows a card that lost audio, `anyway
receive NAME`, and the new list of sound outputs ("Changed" and "Added",
below). Update from 0.1.0-beta.14 as it is.

What is in it, what a user hears first: a cleaner change from one stream to
another on an output, no double click in a send when the sound card's thread
was held off, a stream on two paths that keeps its pitch when a path is lost
or comes back, and cable-out and sleep cases that no longer leave silence or
a held place. Known limits are given in each entry, as the branches say them.

- **Fixed** the licence notices of the prebuilt programs (`scripts/third-party-notices.py`): a crate's licence files are read from below its top folder too (a vendored part under its own licence was missing), each text once; the Rust standard library is named, and, for a musl target (no release builds one yet), musl libc with its licence text.
- **Changed** how one stream changes over to another on an output, and how a stream starts and stops (`anyway-stream-audio`, every take, no setting): a smooth 5 ms crossfade (a raised cosine) in place of a straight 10 ms. Between two tones, what the change adds above 5 kHz is 106 dB below full scale at worst, where it was 85 (measured in the mixer, no sound card). The two gains add up to 1, as before: the same programme on both is heard unchanged, unrelated sounds dip by 3 dB for a moment.
- **Fixed** a change within the fade of the one before it (`anyway-stream-audio`): the sound swelled for some milliseconds. Now each change goes on from what is heard.
- **Fixed** a feed removed while its stream was held, its interface away or the machine just back from sleep (`anyway-stream-audio`, a feed with an anchor): it kept one of the mixer's 64 places until its stream sounded again, or for good. It is let go at once now; one that is heard still fades out first.

### Fixed: a double click in a send when the sound card's thread was held off

- A sound input's block is stamped by the thread that takes it. Held off for more than 2 ms just before
  that (a busy computer), it stamped one block late, and the send jumped back in the audio and forward
  again 10 ms later: two clicks at every receiver, and nothing counted them. Now a stamp more than 1 ms
  from where the blocks before put it is not believed until the next ones agree with it.
- **Changed:** when the card really lost audio (its buffer ran over), that is followed a little later than
  before, and a send is silent for longer. At the default delay of 25 ms, 22 ms lost are 16 ms of silence
  instead of 8 with blocks of 10 ms, and 36 instead of 18 with blocks of 20 ms; on a computer that was busy
  just before, 32 and 72. A loss of 8 ms or less is followed at the fourth block and 30 ms after it at the
  soonest: silent only with long blocks (5 ms lost, blocks of 20 ms: 4 ms instead of 1).
- A card that gives too much, or a clock set back, is followed 30 ms after it with punctual stamps, and
  under load at the first punctual stamp from 250 ms on.
- **Added** (`anyway-stream`) `CaptureReader::stamp_counts()`: how many late stamps were not believed
  (`late`), and how many steps were (`steps`), since the input was opened.

### Added: the list of sound outputs, and opening one by its ID

`anyway-stream-audio`. `outputs()` gives the computer's sound outputs (the
system's ID, name, channels and rate of each), `default_output()` the ID of
the one the system uses, and `Output::open_id()` opens one by its ID. What is
opened so stays on that device: it does not move with the system's default
output, and when the device is unplugged it fails and is silent.
`Output::open(None)` still follows the default on macOS and Windows.
`output_holds()` says whether a combined output (macOS) plays on a device
among others. Not yet tried on macOS or Windows.

A wrong device never plays, and an opened output is that device and no other.
With ALSA (Linux) there is no such ID, so `outputs()` lists nothing,
`default_output()` is `None` and `open_id()` refuses ("choosing an output by ID
isn't possible with ALSA: its names follow whichever card has them"): an ALSA
card's name comes from the product's name, so another product can take it.
Two outputs with one ID are both listed, but opening by that ID is refused
with an error that says why, and `output_holds()` is `None` for it. Names have
no control characters and at most 128 characters. A panic inside the system's
listing (a risk on Windows) is caught per device and comes back as an error or
a shorter list, and `open_id()` catches one while opening. `OutputInfo::id`
says what an ID promises and what is not verified (USB devices without a
serial number, two identical ones, iOS). `Output::open(Some(..))` stays as it
was; `open_id()` is the strict one. Tests no longer open real sound devices
or the microphone by default.

### Changed: `anyway receive NAME` plays only the sender the stream names

`anyway-cli`. A stream found by name was taken from any address that sent to
its group, also where its description names the sender (`a=source-filter`), as
`--sdp` and `--rtsp` already kept to. It is now taken from that sender only, as
`anyway card` does from this release, and so is each leg of a stream sent
twice. When nothing comes from there and another host sends to the group, one
line says who: "Packets come to 239.69.1.1:5004 from 192.0.2.9, but the
stream's description names 192.0.2.5 as its sender: they are not played." (Not
on Windows, nor for a unicast stream.) A stream that goes through a gateway
which passes its announcement on unchanged was heard before and is not now:
receive it from a description file without that line
(`docs/linking-sites.md`). A stream without a source filter is received as
before. Tested on loopback on Linux.

### Fixed: card sends without audio that were not counted

`anyway-card-bridge`. When the card's outputs were given nothing more (after a
restart of PipeWire, say), its sends went on with silence and
`SendState::without_audio` stayed where it was: only the card's trouble told.
Those packets are counted now, though not while no program uses the card. The
audio does not change. On Linux a card that no program plays to misses nothing
(measured in PipeWire 1.6.12: 144,000 of 144,000 frames), so nothing is
counted then. The rest is tested with the fake card, not with a restart of
PipeWire or on a Mac.

### Fixed: a full disk ended `anyway receive`, and the sound with it

`anyway-cli`. When a recording (`--wav`) could not be written any more, `receive
--play --wav` ended, and the loudspeakers fell silent. It now says once that
the recording stopped, and why, and plays on; the command ends with an error
when the stream or its time is over. The file reads up to its last second or
so. `anyway link --wav` does the same.

### Fixed: `anyway send` stopped when its terminal was paused

`anyway-cli`. The thread that sends the packets also printed the status line.
Ctrl-S in the terminal, or a program that stops reading the command's output,
held it up, and the stream stopped at every receiver without a word. `send`
and `receive` now print from threads of their own: while the output is not
read the stream goes on, and when it is read again the newest status line
comes, not one for each second missed. More than 256 messages held up are left
out, and counted. Told to end (Ctrl-C), a command whose output is not read
does so within about a second or two. An output that is closed still ends the command, now with
the stream withdrawn, and a log on a full disk no longer does. Tested on
Linux; selecting text in a Windows console was not tried.

### Fixed: more than a second of silence with many card sends when PTP takes over

`anyway-stream`, `anyway-card-bridge`, and `anyway card`. When PTP locked
after the card had started, its streams were withdrawn one after another, 40
ms each, before the first was sent again: with 32 of them each was silent for
1.3 to 1.4 s. They are withdrawn together now: 90 to 170 ms (measured on
loopback). Stopping the card, and removing many sends at once, is faster in
the same way (32 streams: 50 ms, from 1.3 s). A program that sends without the
bridge has `SendSession::withdraw_all` (new).

### Fixed: a card said to be on PTP after PTP was gone

`anyway-card-bridge`, and `anyway card`. With the PTP lock lost, the card ran
on from its last time, and its state went on saying PTP, with a grandmaster
of zeros and a jitter of 0: the best reading there is. The state is now
`ClockState::Held`, and the loss and the return are told (`Told::PtpLost` and
`Told::PtpAgain`, new). What is heard does not change.

### Fixed: "traceable time" said on after the grandmaster was gone

`anyway-stream`, `anyway send`. When the PTP grandmaster disappeared and no
other took over, a stream ran on, on the computer's own clock, and its
description went on saying that its time is traceable (to GPS, say). It now
drops that line at once, as a new version, announced again. The last
grandmaster is still named: the time was taken from it. Tested between two
processes on loopback; no real traceable grandmaster has been tried.

### Fixed: a stream missing from the list on a host with many

`anyway-stream`, and everything that lists streams. Announcements (SAP) carry
a 16-bit number that is to tell a host's sessions apart. Two may have the same
one: by chance (in 34 of 400 simulated hosts with 100 streams each), or
because an older device writes 0 in all. The second stream was then never
listed, its changes were not seen, and its withdrawal took the first off the
list. Sessions are now told apart by what their description says (the origin's
address and the session's number). A program that sends several streams also
gives each a number of its own now, for receivers that go by it; two programs
on one computer do not know each other's. A device that writes 0 and gives all
its streams one session number as well still shows one of them. No device that
writes 0 has been tried.

### Fixed: another sender's audio on the card under the wanted stream's name

`anyway-card-bridge`, and `anyway card`. A description may say which address
its stream comes from (`a=source-filter`). The card took packets from anybody
who sent to the same group, so when the wanted sender stopped, another on the
group was heard in its place. `anyway card` now takes packets only from the
addresses the description allows; without a filter it plays any sender, as
before. A program that uses the bridge gives it the addresses:
`FeedSpec::sources`, `Bridge::describe_feed_from` and
`Bridge::remember_description_from` (new); with the calls it uses now, nothing
is filtered. A sender that moves to a new address is followed half a second
after the old one falls silent, once its new description is known.

### Fixed: a card input silent for good after its sender came back on another offset

`anyway-card-bridge`, and `anyway card`. A device or program that restarts
within 5 s may come back with another media clock offset (`a=mediaclk`). The
card's inputs were silent from then on, while the feed said it was receiving.
Now the feed is joined again as soon as the new description is known, and
until then it says that it waits for one (`Silence::AwaitingDescription`, new).
A host that gives descriptions with `Bridge::remember_description` or
`Bridge::describe_feed` has nothing to change. A new format after a restart is
followed in the same way. Tested on loopback with the fake card, not with the
card of a Mac. An offset less than a second from the old one is followed too,
if the new description comes within 10 s of the restart; until then only the
count of late packets may tell.

### Fixed: a path lost or back bent the pitch of a stream on two paths

`anyway-stream`. A stream sent twice (SMPTE ST 2022-7) and timed from its own
packets (no PTP), whose paths are up to 20 ms apart, played up to 0.05 % too
fast or too slow for some seconds after a path was lost or came back, most in
its first minute, and could end in a jump of a few milliseconds. The clock
recovered from the packets took the difference between the paths for the
sender's rate. The last measured difference is now taken off while the earlier
path is lost, and put back when it is there again (for paths no further apart
than the receiver class allows). Nothing changes while no path is lost, nor for
a stream on one path. The delay is as before; where a host lowers it
(`MixerCommand::LowerNetwork`), it now stays long enough for the slower path.
How it behaves, and what a second path costs in delay:
[docs/st2022-7.md](docs/st2022-7.md).

### Fixed: up to half a minute of silence after a cable was out for a moment

`anyway-stream`. A switch that sends multicast only where it is asked for
forgets, when a cable is pulled, what was asked for there, and the system asks
again only when the switch next wants to know. A group that stays silent after
its link returned is now left and joined again, at once and up to four times
more in half a minute; one that is heard is left alone. With hundreds of
groups they take turns, within two seconds. Announcements and PTP do the same. A returned link is told
by the kernel on Linux; on macOS and Windows a pull under a second can be
missed, and neither is tested on a real machine. New: `Membership::heard`
and `Membership::seldom`, for a program that keeps a `Membership` of its own.

## Anyway Stream 0.1.0-beta.14 (2026-12-24)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.14. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1. Nothing breaks (checked with `cargo semver-checks` against
0.1.0-beta.13: no break found), and one entry changes what a program sees:
who a stream announcement is taken to come from ("Changed", below). Update
from 0.1.0-beta.13 as it is.

What is in it, what a user hears first: silence that stayed on Wi-Fi after
a slower output, silence in place of noise when a sender changes its format,
and outputs with a long delay (Bluetooth, AirPlay). Known limits are given
in each entry, as the branches say them.

### Fixed: silence for good when an output becomes slower and then the network later

`anyway-stream`. A stream timed from its own packets (as on Wi-Fi) fell silent
and stayed so when its output came to play later than when the stream began
(from 5 to 40 ms after it is asked, say), and its packets ran later too, in
either order: the delay was made for the output as it was at first. 0.1.0-beta.13
has it. Now the delay covers both as they are: the stream sounds again within
0.2 s of a slower output, or of the network being found later (about a second
after it is). A single odd block changes nothing, nor is any delay added where
the output stays as it was, or for a stream timed by PTP. Not covered, as
before: more than half a second for the network and the first 100 ms of the
output together. Tested with a mixer that has such delays, not on Wi-Fi.

### Fixed: silence on an output with a long delay, such as Bluetooth or AirPlay

`anyway-stream`, `anyway-stream-audio`. An output that plays more than about a
quarter of a second after it asks for audio never played a stream timed by PTP
(half a second for one timed from its own packets): the delay was capped with
the card's part in it, and what the output asked for had not been sent yet. The
card's delay beyond 100 ms is on top of the cap now, up to 5 s: once it has
lasted for 0.2 s, and until the card has needed less for a second, as when
another output takes over. Outputs that need 100 ms or less play as before.
Tested with a mixer that has such delays, up to 2 s, not with a Bluetooth or
AirPlay output.

### Fixed: silence, not noise, when a sender changes its channels or encoding before its description

`anyway-stream`. A receiver went on reading the packets as the old format:
noise for 22 to 43 ms with this library's own sender, and for good with a
device that never lists its changed session again. Such packets are silence
now, from the first one if the link offset is more than two packets longer
than the way through the network, and counted in the new
`ReceiveCounts::misframed`. A program that sees it go up should read the
description again. Lost, doubled and late packets, restarts and changes of
the packet time never count. Not found: a format whose frames are as long
in bytes (6 channels of L16 for 4 of L24), and another sampling rate. See
"When a sender changes its format first" in `docs/how-it-works.md`.

### Fixed: a stream on two paths fell silent for as long as its sender's clock stepped back

`anyway-stream`. Only with a sender that numbers its packets from its clock,
which this library's does not: after a step back it sends numbers it has sent
before, and a stream received on two paths (SMPTE ST 2022-7) dropped them all as
known, for as long as the step was, up to 12 hours. It is followed now within
0.1 s, as on one path. Earlier releases have it since they receive on two paths.

### Changed: one packet from any computer could replace or withdraw a device's stream, now it cannot

`anyway-stream`, `anyway-cli`. A SAP announcement was taken for the host it
names, whoever sent it. Now `Browser` keeps each sender's sessions apart:

- one sent from another address than the origin it names has a key of its
  own, `SessionKey::SapBy`, with the `sender`
  (`SessionKey::announced_by_another`), and `anyway discover` says
  "announced by" with that address;
- a deletion of a session its sender did not announce removes nothing, and
  is told as `StreamEvent::WithdrawnByAnother`; `Browser::forget` lets go
  of the session for a program that believes it;
- `NAME@ADDRESS` takes what that address sent before what others sent in
  its name.

Which of them to believe is the program's choice, since gateways and
controllers rightly announce for others: see "Who sent an announcement" in
`docs/how-it-works.md`. **A device that announces from two addresses, or a
gateway, is now found under the new key.** A program with its own socket
must call `Directory::handle_packet_from` instead of `handle_packet`,
which is not told the sender and works as before, and can use
`StreamEvent::sap_lost` for the sessions `Directory::expire` returns.

### Added: packets numbered from the clock

`anyway-stream`: `SendConfig::numbered` gives a stream its SSRC and numbers its
packets from the media clock. Several computers that follow one PTP leader and
send the same audio then make the same packets, byte for byte, and a stream
opened again goes on as the same one, with the packets between counted as lost.
Without it nothing changes: both start at random, as before. See
`docs/how-it-works.md`, "Packets numbered from the clock", also for what a
clock that steps back does.

### Added: a relay that leaves out what it doesn't have

`anyway-stream`: `RelayControl::leave_out_holes`, off unless asked for, makes a
relay leave a packet out where a source's audio is missing, instead of sending
silence, for a stream that several computers send alike. A `PacketSource` says
so with `left_out` (by default never; a source that wraps another passes it
on), and `SendCounts::left_out` and `Sent::left_out` tell how often. For a
program that uses the library's relay (`RelaySource`); the `anyway` command
does not.

## Anyway Stream 0.1.0-beta.13 (2026-12-23)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.13. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1. Nothing breaks: what is new is added (`RingReader::oldest`,
`LinkOffset::SETTLES_MS`), the rest is inside; update from 0.1.0-beta.12 as it is.

What is in it, the fault first. Updating cures it.

### Fixed: on Linux, all sends from a sound device could fall silent for a second

- **Who is affected:** a program on Linux that may use real-time priority (run as root, with
  `CAP_SYS_NICE` or an `rtprio` limit, as Anyway Route's system service is), and sends what a
  sound device captures. Every send stood still at once for about 950 ms, some 950 packets never
  sent; on a Raspberry Pi 5 with six sends this came about every five minutes. The more sends for
  each processor core, the likelier it is. Every release with
  `CaptureSource` has it: in the files of every tag from 0.1.0-alpha.4 on
  (`CaptureSource` came in on 2026-12-13).
- **Why:** each packet reads when the device's last block was captured, from a record the
  device's own thread writes. That thread has ordinary priority. A send that came in the middle of
  its write waited for it to finish, and with a send waiting on every core it could not, until
  Linux took the real-time threads off after 950 ms. The device's buffer ran over meanwhile.
- **Now** the record (`anyway_stream::ring::Snapshot`) has two places, written in turn: there is
  always a finished one, and no reader waits for a writer, whatever the priority of either. Everything
  else kept in one (clock models, counters, delivery logs) has it too. `try_read` gives `None` only
  when a whole write was made while it looked.

### Fixed: PipeWire card, a block read as the writer wrote over it is counted

`anyway-stream`, `anyway-card-bridge`. On PipeWire the oldest frame the card
still had came from the ring's head, which the writer moves after it has
written over a block: a block read at that very moment could go out silent
and not be counted in "without audio". It comes now from what the writer
moves before it writes (new in the library: `RingReader::oldest`, the oldest
frame the ring still holds). On macOS `anyway-card-bridge` now depends on
`anyway-card-layout` directly, and the card takes the size of its ring from
it in place of a copy; nothing else changes there.

### Changed: a lane's memory is waited for by time

`anyway-stream`. When channels change, the wait for a lane that is busy was
counted in sleeps of 100 us; it is now a time. Fifty such sleeps are 5 ms on
Linux but up to 0.8 s on Windows, whose sleeps may take 15 ms: on GitHub's
Windows machine a change of channels took 107 ms on average with readers
and a writer spinning.

### Added: how long a new playout is silent

`anyway-stream`: `LinkOffset::SETTLES_MS`, 200, for a program that has to know
whether a feed it has just added can be heard yet.

## Anyway Stream 0.1.0-beta.12 (2026-12-23)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.12. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1.

**0.1.0-beta.11 was tagged and never published on crates.io** (its crates
were withdrawn for the fault below), so this release carries all of it: read
its notes, which are below, as well as these.

What is in it, the fault first:

- **Fixed, old and serious:** a stream that was silent for more than 12.4
  hours at 48 kHz (6.2 at 96, 3.1 at 192) and came back could stop all sound
  on that card for 2 to 5 seconds, once. In every version since
  0.1.0-alpha.5. Anyway Route was not affected.
- A stream that dnsmasq serves is found with `--dns-domain`.
- A send at a high rate goes silent less easily on a busy machine, and the
  silence for what the card lost is counted.
- socket2 0.6.
- And everything of 0.1.0-beta.11: sound passed on, only the channels used
  take memory, playing in a quarter to a half of the processor time, a
  playout delay that comes down without a gap, security (DNS answers
  checked, no forged ICMP into fragments), more of IEEE 1588 and ST 2059-2.

Moving from 0.1.0-beta.10: everything under 0.1.0-beta.11 below applies,
and above all its **Breaking** line: `log_min_pdelay_req_interval` of
`PtpConfig` and `ClockConfig` is an `Option<i8>` (`-3` becomes `Some(-3)`,
`None` for the profile's own rate), with Pdelay_Reqs 8 a second under
ST 2059-2 and the DF bit not set by default. Moving from 0.1.0-beta.11
(for those who built it from the tag): nothing Breaking.

### Fixed: a stream back after half a day stopped all sound for 2 to 5 s

`anyway-stream`. A stream that had been silent for more than 12.4 hours at 48
kHz (13.5 at 44.1, 6.2 at 96, 3.1 at 192), its receive session running on,
and then came back held up the audio callback for 2 to 5 s, once, and with it
everything else on that sound card. As a silence ends, the callback counts
how much of it came late; it went through 2 billion frames there, and never
goes through more than the receive buffer holds now. It did so for silences
up to twice as long, then not, and so on in turn. Playback that ran late by
all the buffer holds, and caught up, did it too: that takes a card that plays
all it missed, and the cards here skip to the present. In every version from
0.1.0-alpha.5 to 0.1.0-beta.11. Anyway Route joins a silent stream again
every 30 s, so it does not come to this.

### Fixed: sessions that dnsmasq serves are found with `--dns-domain`

`anyway-stream` and `anyway`. A record from a DNS server with a time to live
of 0 was taken for "gone", which it means in multicast DNS only. dnsmasq as
it comes gives it to all names of its own settings, so that none of its
sessions was found, in 0.1.0-beta.11 and before; the line `local-ttl=60` in
its configuration is not needed any more. And a session of which only the
address is missing is asked about in turn with those of which all is, so that
it does not wait behind names that nobody answers for.

### Fixed: a send at a high rate goes silent less easily on a busy machine

`anyway-card-bridge`. The bridge kept the last 9,600 frames the card played,
whatever the rate: 200 ms at 48 kHz, 50 ms at 192 kHz. When its thread was
held off for longer, the sends carried silence for what was gone. It keeps
100 ms and a little more at every rate now (a send further behind than that
skips to the present), and at least 9,600 frames as before. How much of it
helps depends on the card, which keeps what was played until the bridge reads
it: 85 ms at 192 kHz on Linux (PipeWire), and 43 ms on the Mac, where the
sound is as it was. At 192 kHz a card of 2 channels takes 0.17 MB for it
(0.08 before), one of 64 takes 5.3 (2.5); to 48 kHz nothing changes.

### Fixed: silence for what the card itself had lost is counted

`anyway-card-bridge`. When the bridge came so late that the card's own memory
had been written over, it read silence and took it for what was played, so
part of the packets that went out silent were missing from "without audio".
Each of them counts now. New in the trait `CardIo`, for hosts of cards of
their own: `oldest_output`, the oldest frame the card still has (by default 0:
it keeps everything, or does not say).

### Changed: socket2 0.6

`anyway-stream`, `anyway-bench` and `anyway-cli` use socket2 0.6.7 (0.5.10
before), and so does the fuzz workspace. No type of socket2 stands in a
public signature of any crate here, and what the sockets are told is the
same: the calls only changed names (`set_tos` is `set_tos_v4`, `set_ttl` is
`set_ttl_v4`, `ttl` is `ttl_v4`). The lock files lose the old socket2 and
`windows-sys` 0.52.

## Anyway Stream 0.1.0-beta.11 (2026-12-23)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.11. The Mac card crates stay at
`anyway-card-layout` 0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This
release requires Anyway Base's 0.1.0-beta.12 of its crates, or any later
0.1.

What is in it:

- Sound passed on: a received stream's channels can be sent on as they
  arrive (relay on lanes).
- Only the channels that are used take memory, and a channel that is let go
  of gives its memory back.
- Playing a stream takes a quarter to a half of the processor time, with
  the same bits.
- Channels can be added or let go of while a stream plays, with nothing
  allocated or waited for on the receive and play threads, and a playout
  delay comes down without a gap.
- Security: answers of a DNS server are checked by number and question, and
  a forged ICMP message can no longer make a stream go in fragments.
- More of IEEE 1588 and ST 2059-2.

Moving from 0.1.0-beta.10:

- **Breaking** (library, `anyway-stream`): `log_min_pdelay_req_interval` of
  `PtpConfig` and `ClockConfig` is an `Option<i8>`, `None` for the profile's
  default. Change `-3` to `Some(-3)` where you set it, and `None` where you
  want the profile's own rate (see the entry on IEEE 1588 and ST 2059-2).
  It is the only entry marked Breaking in this release, and `cargo
  semver-checks` against 0.1.0-beta.10 reports no break at all (it did not
  flag this one). `RavennaEvent` is `#[non_exhaustive]`, so its new
  variants (`ServerUnreachable`, `ServerReachable`) are no break.
- Under ST 2059-2 with peer delay, Pdelay_Reqs go 8 times a second by
  default where they went once; set `log_min_pdelay_req_interval` to change
  it.
- Streams are sent with the DF bit not set by default now: a router may cut
  a packet its next link does not take, where it used to drop it. Read the
  Security entry on fragments below.

### Changed: playing a stream takes a quarter to a half of the processor time

`anyway-stream` (the resampler, so capturing from a sound card too) and
`anyway-stream-audio` (the mixer).

- The audio is the same to the bit (but for the payload of a NaN), and so
  are the counts: tests compare it with the loops of before, which they keep.
- 31 stereo streams played to 32 outputs take 0.78 ms of each 10 ms block,
  2.96 ms before; one of 8 channels takes 28 us where it took 86. Measured
  on x86-64 (AMD Ryzen AI 5 340, Fedora, an ordinary release build, the
  fastest 2 % of the blocks, best of 5 rounds, the machine at a load of 5 to
  8 on 12 threads), with the card 40 ppm off the network.
- How much is saved depends on the processor: on an Intel Xeon W-1290P a
  stream of 1 to 8 channels takes 40 to 48 % of what it did (2 channels: 33
  us of each 10 ms block, 81 before).
- On ARM, a Raspberry Pi 5 (Cortex-A76 at 2.4 GHz, Linux 6.18, nearly idle),
  it takes 33 to 48 % (2 channels: 60 us, 164 before), and 31 stereo streams
  played to 32 outputs take 2.43 ms of each 10 ms block, 6.21 ms before:
  0.1.0-beta.10 against 0.1.0-beta.11, the fastest 2 % of the blocks, three
  rounds, the same audio to the bit.
- A feed that plays more than 8 channels of one stream costs about what it
  did.

### Security: answers of a DNS server are checked

`anyway-stream` and `anyway` (`--dns-domain`: RAVENNA sessions found through
a DNS server; browsing by multicast DNS is not concerned).

- The questions were numbered 1, 2, 3, and of an answer about a service or an
  address the number was not looked at. Somebody who could send packets in
  the DNS server's name and guess the port could so put sessions, and the
  address their description is fetched from, into the list.
- Each question has a random number now, and goes out from a port of its own.
  An answer is taken once, within 2 s (3 s over TCP), by that number and the
  question it repeats, and only from the server that was asked, as before.
- An answer is believed about what was asked and nothing else. One about a
  session could say where another is, or add one that the list does not have.
  What a server adds of its own accord is asked for now.
- One question about a name is open at a time, and at most 16 in all; one
  that is not answered is asked again after 2 s, 1 s before.
- No way to the server is said now (`RavennaEvent::ServerUnreachable`, then
  `ServerReachable`; `Browser::ravenna_unavailable`; the command line prints
  it once). As before, the browser starts without one and goes on asking, so
  that a computer that starts before its network finds its streams later.
- DNSSEC is not checked: somebody who sees the questions can still forge the
  answers.

### Fixed: old audio after a restart

- `anyway-stream`: after a sender restarted and went on at the same
  timestamps, a late packet from before its first could make up to one
  packet of the old stream's audio readable, on the same channels (44
  frames in the case found). It now reads as lost.

### Added: only the channels that are used

- `anyway-stream`: a received stream may keep only the channels a program
  uses, and takes memory for these only: `ReceiveOptions::used` at the
  start, `ReceiveSession::use_channels` while it plays (`ReceiverConfig::used`
  and `Receiver::channels`, `ring::ring_of` and `RingChannels` below it).
  The others read as silence. A channel added is silence until the next
  packet, which is no loss; the ones already kept play on untouched. **The
  default is every channel, as before.**
- The memory of a channel no longer used goes to one added in the same
  call, or is given back while the stream plays, by the thread that asked:
  the threads that receive and play neither allocate, free nor wait for
  it. `ReceiveSession::buffer_bytes` (`RingChannels::bytes`) says what a
  stream takes.
- `ring::set_buffer_limit` bounds what all receive buffers of the program
  take together, `ring::buffer_bytes` says what they take. Past the limit a
  stream or a channel is refused, with the numbers, and nothing changes.
  Not bounded unless set. `Receiver::try_new` says why where
  `Receiver::new` panics.
- `anyway-stream-audio`: a feed reads and resamples only the stream channels
  its map plays, and takes memory for these only; what is heard is the same,
  bit for bit. `RingReader::of_channels` is a reader of some channels.
- `discovery::DirectoryLimits`, with `Directory::set_limits` and
  `Browser::limit_announcements`: a program with little memory holds fewer
  SAP sessions than the 1,024 (and 4 MiB) that stay the default.
- Every stream played at the same rates reads one resampling table: 256 KiB
  less for each stream after the first.

### Added: a received stream's channels sent on

- `anyway-stream`, the new module `relay`: `ReceiveSession::tap` gives a
  channel of a stream being received, and `relay` a source for a
  `SendSession` that carries up to 8 of them. Each sample leaves with the
  bits it came with and its own timestamp plus a fixed shift (1 to 500 ms).
  Nothing is converted, so both streams have to be at 48 kHz and timed by
  one PTP leader; a tap is refused for a stream not timed by PTP.
- The routes can change while it sends (`RelayControl::set`): a channel
  that changes fades over one packet, the others are untouched. On the
  send thread nothing is allocated, freed or waited for.
- Audio that is not there is silence with a ramp of 1 ms either side. A
  stream that brings nothing new for longer than the shift and 100 ms is
  not read again until something new comes, and a new tap is silent until
  its source brings something (a packet time at most while it runs).
- A tap keeps its channel in the receive buffer for as long as it lives,
  whatever `ReceiveSession::use_channels` says: a program need not count
  what it sends on among what it uses. One not kept yet takes memory, and
  the tap is refused if there is none (`TapError::NoRoom`).
- `PacketSource::format` names the only format a source can fill (`None`
  by default), and `SendSession::accepts` refuses one that does not fit.
  `send_next` sends silence for it, and a link refuses it when opened.
- `RelayCounts` says, for each channel, what was sent with its audio, what
  came too late for the shift, and what was lost.
- No command uses it yet. Tested on loopback only.

### Added: a probe for how soon a sound card hands over its input

- `cargo run --release -p anyway-stream-audio --example capture_margin`:
  for an input named by its id, at each block size asked for, how old a
  block's first frame is when the card hands it over. That is what a
  capture delay has to cover. It keeps no audio.

### Fixed: two feeds that start at once on one output no longer swell

`anyway-stream-audio`, the mixer.

- Two feeds that began to sound in the same block on an output another feed
  was playing (two map changes of one stream in quick succession, or after a
  block the card missed) raised it by up to 1.9 dB for 10 ms. The first of
  the two is now silent there at once, and the second alone takes over.

### Security: nobody on the network can make a stream go in fragments (Linux)

`anyway-stream`, and so `send` and `card`.

- With the DF bit no longer set by default, a router may cut a packet its
  next link does not take, where it used to drop it.
- Linux believed a message that says a link on the way takes less (ICMP
  type 3, code 4) from anybody who named the stream's addresses and ports:
  for ten minutes every larger packet went in fragments, which many
  receivers ignore, of that stream and of new ones to the same place. The
  sends now go by their own interface's MTU and by nothing else, on every
  setting. **So a stream does not stop at such a message**, which AES67-2023
  6.1.2 says a sender should: nobody on the network may stop a show.
- macOS and Windows: what they make of such a message has not been tried,
  and we know of no setting there against it for a stream that may go in
  fragments.

### Fixed: PTP messages from before a sleep could be missed on Windows

- After a sleep the PTP clock throws away what was queued before it. On
  Windows it asked how many bytes were waiting (`FIONREAD`), which said 0
  while messages were there, for 5 of 150 runs of its test on a real Windows
  11 machine; those were then read as new. It asks `WSAPoll` now: 590 runs,
  none missed.

### Added: no fragments under strict, and the time looked at as a packet leaves

`anyway-stream`, `anyway-card-bridge` and the `anyway` command.

- **A stream too large for its interface is said** (`send` and `card`): a
  warning names the interface, its MTU and what would fit, a shorter packet
  time or fewer channels. It was sent in fragments with nothing said, and
  many receivers ignore those (AES67 lets them). As for a VPN with an MTU
  of 1,420 and a stream of 80 channels in 125 µs packets.
- **With `--conformance strict` such a stream is refused** (SMPTE ST
  2110-10 clause 6.3), and on Linux and Windows no router cuts its packets
  either (DF). `SendConfig::fragments` and `SendSpec::fragments`, on by
  default; `SendError::TooLarge`.
- Strict looks at the time again as a packet leaves, not only when its
  thread wakes: one held up while it was made is skipped when it is past
  AES67 7.5's limit. After one it goes on from three quarters of the limit
  back, not from the limit itself, so that the next wake is not late too.

### Added: the AES3 channel group

- A channel order can have `AES3`, the group SMPTE ST 2110-31 adds for one
  AES3 signal, PCM or not, on an AM824 stream; on any other it is refused.
  It was refused on every stream, and a description that had it was read
  as having no channel order. Needs Anyway Base 0.1.0-beta.12.

### Added: closer to IEEE 1588 and SMPTE ST 2059-2

`anyway-stream` and the `anyway` command. Without
`--conformance strict` three things change: the leap second, `--grandmaster`
under IEEE 1588's own profiles, and the Pdelay_Req interval under ST 2059-2.

- **priority2 can be set** (IEEE 1588-2019 7.6.2.4): `--priority2`, 0 to
  255, 128 by default (`PtpConfig::priority2`).
- **`--grandmaster` under `--ptp-profile 1588-e2e` or `1588-p2p` announces
  priority1 128**, the profiles' default (I.3.2, I.4.2), unless
  `--priority1` is given. It announced 250. Under `aes67` it stays 250.
  **So it now leads a Dante unit**, which announces 249 in AES67 mode and
  led it before.
- **A leap second is announced ahead** (9.4): when this machine's time
  service or leap second list knows of one, a clock serving its own time
  says so from 12 h before, and changes its UTC offset at that midnight.
  One is believed for 30 June and 31 December only, also when a lost
  grandmaster announced it, and not against a leap second list that has
  not expired: one NTP server that is wrong makes none. Where the sources
  conflict, no leap second is announced and the UTC offset is not
  announced as valid. While a lost grandmaster's time is carried on and only
  this machine knows of the leap second, the offset changes up to 60 s
  late. Tested in simulation; no clock has been taken through a real one.
- **Strict keeps to four more clauses.** With `--conformance strict` or
  `ptp=strict`: masters weighed and not chosen are forgotten and a full
  list takes no new one (9.3.2.3, 9.5.3); time-outs count this clock's own
  Announce interval, not the master's (17.8 is off, I.3.3), so every clock
  of the domain must have the same one; a clock that starts listens for its
  receipt time-out, not 6 s at least (9.2.6.12); and a master that allows
  few Delay_Reqs gets no more before a path delay is known (9.5.11.2). Each
  is switched by itself, as `strict,ptp.records-kept=on`.
  **What it costs:** when a master goes, the next one has to qualify again,
  and a flood of made-up masters can keep a real one out while it lasts.
  **Beside a better grandmaster that announces less often than this clock
  expects, a strict clock flaps**: it loses it, serves, and yields again
  (62 changes in 500 s beside one that announces every 8 s, simulated). The
  standard has it so; a warning says when a grandmaster's interval is
  another (`PtpEvent::AnnounceIntervalDiffers`).
- **ST 2059-2's values can be set over their ranges** (6.5.2):
  `--ptp-announce-interval` -3 to 1, `--ptp-sync-interval` -7 to -1, and
  `--priority1` and `--priority2` for a clock that only follows.
- **Under ST 2059-2 with peer delay, Pdelay_Reqs go at the Sync interval**
  (8 a second) by default, and can be set from there to 32 times slower.
  They went once a second.
- **Breaking** (library): `log_min_pdelay_req_interval` of `PtpConfig` and
  `ClockConfig` is an `Option<i8>`, `None` for the profile's default.

### Added: a playout delay that comes down without a gap

`anyway-stream` and `anyway-stream-audio`. No default changes, and no
command uses it yet.

- `Playout::glide` changes a playout's delay by reading 0.05 % fast or
  slow, 1 ms in 2 s: no gap, no jump, and under a cent of pitch. Until now
  every change was a restart, which is heard. `PlayoutStats::glide_frames`
  says how much is left.
- `LinkOffset::lower_network` shortens an automatic link offset, but never
  below what the card has needed and 2 ms, nor below how late packets are
  known to run and 5 ms.
- `MixerCommand::LowerNetwork` does both for a set of feeds that are
  playing (`FeedSet`): all come down by the same time, the most that every
  one can, and stay in step on the way.
- A delay that proves too short is still raised at once, with a restart. A
  raise during a glide that the delay of the moment covers only moves the
  glide's end.

## Anyway Stream 0.1.0-beta.10 (2026-12-23)

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.10; the Mac card crates `anyway-card-layout`
0.1.0-alpha.6 and `anyway-card` 0.1.0-alpha.7. This release requires Anyway
Base's 0.1.0-beta.11 of its crates, or any later 0.1.

Moving from 0.1.0-beta.9:

- Under `--conformance strict`, a sender no longer sends a packet later
  than 17 packet times (`aes67.late-burst`; the default is unchanged), and
  the election weighs masters by their Announces alone. A standard made
  strict by itself (`aes67=strict`) is taken.
- The Mac card's memory goes to the console user's engine only: the card,
  its plug-in and the engine must all come from this release (layout 3,
  **Breaking** for the alpha card crates).
- The statements for the other standards are in `docs/conformance/`.

### Added: statements for six more standards

- Statements for ST 2110-10:2022, ST 2110-30:2025, ST 2110-31:2022,
  ST 2022-7:2019, IEEE 1588-2019 and ST 2059-2:2021 (as a follower), in
  docs/conformance beside the one for AES67-2023. They are self-assessed:
  no outside body has tested or certified anything here. A requirement
  that only the code shows is answered "not verified", and one half kept
  "partial", with the reason.

### Changed: the sends of `anyway card` are stamped when they are sent

`anyway-card-bridge` and the `anyway` command (the Mac's sound card, and
PipeWire's through the bridge).

- **Changed: each packet a card's send carries has the time it is sent.** It
  had the time the card's output was taken, 3 ms before on the Mac's card
  (7 ms on a PipeWire card with 5 ms cycles), and so arrived 4 ms after its
  timestamp: past the 2 ms a Dante device in AES67 mode has. It is a packet
  time (1 ms) now, measured on loopback. A receiver timed by PTP plays such
  a send that much later than before. **Not yet run on a Mac, nor tried
  with a Dante device.**

### Added: captured audio stamped when it is sent, and a session's origin

`anyway-stream`. Nothing changes unless it is asked for.

- `CaptureSource::stamped(CaptureStamp::Sent)` stamps each packet of a
  sound card's audio with the time it is sent, not the time it was
  captured. By default (`CaptureStamp::Captured`, AES67's meaning) a
  packet arrives 26 ms after its timestamp, and a receiver with a shorter
  fixed delay, such as a Dante device in AES67 mode with its 2 ms, cannot
  play it; stamped as sent it is 1 ms (both measured on loopback).
  **Not yet tried with a Dante device.** The audio is the same, bit for
  bit. `anyway send --input` stays as it was; `send --card` has always
  stamped its packets as sent.
- `SendConfig::origin`, the address in the session's `o=` line, for a
  computer that takes over a stream another one sent. The source filter
  and the SAP packet still name the sender. `Browser` knows an announced
  session by who announces it, so for our own receivers a stream taken
  over is still another one. `SendError::Origin` for an address no
  computer can have.

### Added: a sender that keeps AES67-2023 7.5's limit

`anyway-stream` (`SendConfig::late_burst`), `anyway-card-bridge`
(`SendSpec::late_burst`) and the `anyway` command.

- By default nothing changes: a sender woken late sends every packet that
  fell due, up to 100 ms late, because a receiver with a deep enough
  buffer then loses nothing. This is now a declared departure,
  `aes67.late-burst`, in the AES67 statement, with what was measured.
- With `--conformance strict` or `aes67=strict` (`late_burst` off), for
  `send` and for the sends of `card`, no packet is sent that is later than
  17 packet times, or 17 ms if that is less.
  Later ones are skipped with their sequence numbers, so receivers count
  them lost, and those still within the limit are sent. The status line of
  `send` says how many and how often (`SendSession::stalls`): often means
  that the machine wakes the sender too late for this packet time.
- `anyway-stream` and `anyway-cli` require Anyway Base's crates from
  0.1.0-beta.11.
- The AES67 statement names more departures than before (25 as delivered,
  15 under strict): eight that were always there are now written down in
  Anyway Base's registry, most of them of IEEE 1588. Nothing in the
  program changed with them. `strict,ptp.sync-required=on` is now
  obeyed: it was taken, and a better master was followed without its
  Syncs all the same.

### Added: levels

- `anyway_stream::levels`: the peak and the mean square
  of each channel of the audio a thread handles, measured on that thread
  while somebody holds a `LevelWatch` and at no other time. On the audio
  thread it allocates nothing, takes no lock and makes no system call; with
  nobody watching it loads one flag a block. `anyway-stream-audio`:
  `Output::levels` gives those of what the card is given, by output, after
  the guard. Nothing else changes: an output nobody watches plays as before.

### Added: whether an interface has a link

- `anyway-stream`: `link::link_up(address)` and
  `link::link_up_on(name, address)`, whether the interface that holds an
  address has a link (a cable with something at its other end, a Wi-Fi
  network joined), on Linux, macOS and Windows. `None` when the system
  cannot say: a virtual interface never reads as down for having no
  carrier. An address that is gone, or with `link_up_on` held by another
  interface now, is `Some(false)`. Not for a real-time thread.

### Fixed: `--conformance` for one standard

`anyway` command, and `anyway-stream` (`Election`).

- `--conformance aes67=strict` is taken: overrides alone are over the
  default, the same as `anyway,aes67=strict`. It was refused, though the AES67
  statement prints it. A test tries every setting that the statements,
  their facts and the documents print, with each command.
- Every standard can be made strict by itself. `ptp`, `st2059-2`,
  `st2110-10` and `st2110-31` were refused, because
  `ptp.foreign-window-floor` switched only together with three AES67 rows.
  It switches by itself now (`Election::foreign_window_floor`, `None` for
  what the profile has). `Election::STANDARD` turns it off under
  `PtpProfile::Aes67Media` too. The consequence, which is what IEEE
  1588-2019 9.3.2.4.5 asks: a leader that states an interval of 1 s and
  announces more slowly than every 4 s, or loses most of its Announces,
  never qualifies, and a clock that may serve then serves beside it.
- Strict for `st2059-2` or a standard of ST 2110 needs
  `--ptp-profile st2059-2` as well. Without it PTP stays under the AES67
  profile, with this program's values or, where AES67 is strict too, Annex
  A's; a warning at the start says so. A plain `strict` makes ST 2110
  strict, so it has the warning too.
- A strict standard over one set to depart (`aes67=strict,ptp=anyway`) is
  no longer called strict and nothing more: a warning at the start and the
  status line say "but its PTP departs".
- `aes67.priority1`, `aes67.announce-interval` and
  `aes67.announce-timeout` still switch together. A mix of them is refused
  with the two settings that work.

### Fixed: the UTC offset of a clock that took over, at a leap second

- A clock that carried on the time of a master it had followed kept
  announcing that master's currentUtcOffset for good, so after a leap second
  devices that show UTC by it were 1 s off (PTP time and audio were not).
  The offset now changes when the host's known one does, and at the midnight
  for which the master had announced a leap second, which the clock then
  announces too (leap59, leap61). A host that knows another offset than the
  master gave does not replace it: `PtpEvent::UtcOffsetDisputed` says so
  once, and the offset is not announced as valid.
- **Added:** `OrdinaryClock::set_known_utc_offset`.

### Fixed: a PTP-timed stream could stall while a sleep was being recorded

- Where another thread is held up in the middle of noting that the machine
  slept, the receiving thread waited for it anew with each packet. With no
  real-time priority on a busy machine that stalled the stream: 1 packet of
  500 was taken in half a second, on two processors shared with four busy
  loops. It waits once now, a millisecond at most, and takes every packet.

### Fixed: links in the documents

- `docs/COMMAND.md` and `anyway --help` pointed to
  `docs/design/conformance.md`, which is in Anyway Base, not here. They
  now point to `docs/conformance/README.md`, which lists each departure
  with its switch; COMMAND.md links to the design in Anyway Base too.
- CI: `scripts/check-doc-links.py` fails when a Markdown file links to
  a file that is not in the repository. It does not check headings
  (`#...`) or addresses outside the repository.

### Changed: the PTP clock wakes for what it has to send, not every 2 ms

- The thread that sends sleeps until the next message is due, 10 ms at most
  (time-outs, a new role and a wake from sleep are seen that much later than
  before, 2 ms). Processor time of `anyway ptp sys` following at 8 Syncs a
  second on a desktop: 3.6 ms a second, 7.7 before.
- **Added:** `OrdinaryClock::next_due_ns`, for a program that drives the
  clock itself.
### Changed: `--conformance strict` weighs masters by their Announces alone

- Under the standard election (`Election::STANDARD`) a better master that has
  qualified is followed at once, not at its first Sync, and one that sends no
  Sync is not left alone for 10 to 60 s (IEEE 1588-2019 9.3.2.3). While it
  sends none there is no time. The default stays as it was
  (`Election::needs_sync`, new).
- `--ptp-announce-timeout` is taken under `st2059-2`, 2 to 10 (ST 2059-2
  6.5.2); it was refused.
- **In every mode:** a clock that only follows reports priority1 and
  priority2 as 128, the default of the profiles, not 255: in its management
  answers and in `ClockConfig::follow_only`. It never competes, so it follows
  whom it did; and it measures its steadiness against the master it follows
  whatever that one's priority1.

### Changed: the Mac card's memory goes to the console user's engine only

`anyway-card` 0.1.0-alpha.7, `anyway-card-layout` 0.1.0-alpha.6 and the Core Audio plug-in
0.1.1 (its `pdVr` says `0.1.1 layout 3-3`). **Breaking** (layout 3; `UNKNOWN_FOR_A_CHANGE_NS` is
gone and `ConsoleWatch` keeps no state). Route ships with these (see its pins).

- The plug-in no longer shares the card's memory under the fixed name
  `/anyway-card`. It makes it under a new secret name (96 random bits,
  created exclusively and checked) each time it starts, and gives that
  name, through the new device property `pdAc`, only to programs of the
  user at the Mac's screen, padded with a nonce each request sends, so an
  answer is of use only to the request it was made for. When another user comes to the screen it makes
  new memory and withdraws the old in the audio path as soon as configd's
  notification or the next ticker wake (about 85 ms; each wake looks)
  sees the change. However late those come, the audio path moves nothing
  to or from memory whose user was not confirmed at the screen in the
  last 30 s (a lease that fails closed: with no ticker, silence until a look succeeds; 30 s is far
  above the latest wake seen, 12.3 s; the rightful user is held only if no look succeeds for 30 s;
  a look that sees another user closes at once; an unknown answer from configd is no news and
  closes nothing),
  so the old engine hears the card for at most 30 s after the switch if no look comes. While audio
  runs, the IO cycle wakes the ticker when its last look is over 100 ms old, and each late look logs
  the IO calls held, starts and stops since the one before. The plug-in's ticker is woken
  by a strict dispatch timer (the log says when the timer did not fire and the ticker's own
  wait woke it), and IO starting asks it for a fresh look without waiting. Only the memory is gated: the card is
  still an ordinary Core Audio device for every user's programs. The
  channel counts and names take changes only from the console user's
  programs (new `ControlError::NotConsoleUser`). The old fixed name is held
  by a one-page object of the plug-in's, mode 0600 (an older plug-in put
  back replaces it with its own). That object also records the name of the memory shared now,
  written before the name is given out: when Core Audio restarts (or crashes) under a running
  engine, the plug-in's next start withdraws that memory, so the engine sees the card changed,
  asks again and carries on without a restart, and removes its name, so the memory (about 17 MB)
  does not stay until the Mac restarts. `uninstall.sh` removes no shared memory and says a
  restart of the Mac frees it; the new `anyway-card forget-memory` (by hand) removes it from the library. If the record cannot be written (another account's
  `/anyway-card`, or the sandbox), the log says why and that after a Core Audio restart, Route must be
  restarted. A null answer from configd is no news, whatever SCError says (it gives the same
  status for every failed lookup); the login window answers uid 0 and closes the card at once. Choosing "Login Window..." in
  the user menu stops the card for the user at once (the login window is another user at the
  screen); locking the screen does not. With nobody at the screen, nobody can
  attach or configure the card.
- `Card::watch` and `Card::own` attach through `pdAc` and map only
  `_coreaudiod`'s memory. New `AttachError::NotConsoleUser` (another user
  is at the screen), `AttachError::Revoked` (the memory was withdrawn) and
  `AttachError::AnswerNotForUs` (Core Audio answered with a value meant for
  another request).
  `watch_named` and `own_named` map only memory of `_coreaudiod` or of the
  caller's own user.
- `LAYOUT_VERSION` is 3. `SHM_NAME` is gone (`LEGACY_SHM_NAME` names the
  old one); new `AccessName` (its `Debug` and `Display` withhold the
  name), `wrap_name`, `unwrap_name`, `NONCE_BYTES`, `may_access`, `Region::revoke` and `OpenError::Revoked`. An
  engine and a plug-in of different layouts refuse each other. See
  `docs/design/card-access.md`.

## Anyway Stream 0.1.0-beta.9 (2026-12-22)

0.1.0-beta.8 was tagged and never released: its installer test failed on
macOS in the release run, so no file was built for a release page and
nothing was published to crates.io. This release is what it was to be,
with the release run mended; "Moving from 0.1.0-beta.7" below is the
whole of it.

`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` 0.1.0-beta.9. The Mac card crates stay as they are
(`anyway-card-layout` 0.1.0-alpha.5, `anyway-card` 0.1.0-alpha.6).
`anyway-stream-proto`, `anyway-dns` and `anyway-ptp-servo` are not
released from here any more: this release requires Anyway Base's
0.1.0-beta.9 of them, of `anyway-conformance` and of
`anyway-link-core`, or any later 0.1.

Moving from 0.1.0-beta.7:

- **Before you upgrade, if you use a grandmaster allow-list: the PTP
  clockIdentity of every Anyway clock is new.** A list made with
  0.1.0-beta.7 or older names the old identities and refuses the leader
  it was made to allow. Turn the lists off, upgrade the clocks, read
  each new identity, make the lists again. The same goes for an identity
  kept in a monitoring tool or a stream description. The first entry of
  "`--conformance` in Anyway Stream" below has the steps.
- These change in every mode, with or without `--conformance`: the
  clock identity (above), the election's comparison of this clock with
  an Announce, currentUtcOffset (no longer always 37 and valid), what a
  clock does about a twin, and CLOCK_DESCRIPTION's profile identifiers.
  What `strict` does needs `--conformance`.
- If you receive without PTP (`receive --stream-clock`): the recovered
  clock keeps its place when the network's path changes, where it
  started over. After a path that became shorter the delay stays as it
  was until the receiver is restarted.
- In `anyway-stream`'s API (not frozen; each is marked **Breaking**
  below): a `match` on `phc_tools::ServoKind` needs a `_` arm;
  `phc_tools::make_servo` takes an oscillator; and
  `phc_tools::sys::Method` has the variant `Follower`.
- A manifest that pins `anyway-stream-proto`, `anyway-dns` or
  `anyway-ptp-servo` with `=` beside `anyway-stream` should require them
  by range, as this crate does.

What this release does not say: that Anyway Stream conforms to AES67.
The statement it adds (docs/conformance/aes67.md) is our own
assessment, tested by no outside body; it lists what departs and what
is open, and it does not claim the media profile of Annex A.

### Changed: `--conformance` in Anyway Stream (phase 2)

- **Breaking, and to do before you upgrade: read your grandmaster
  allow-lists again.** The PTP clockIdentity of every Anyway clock is new,
  in every mode. A list made with 0.1.0-beta.7 or older
  (`PtpConfig::allowed_grandmasters`, and any identity given to
  `anyway ptp sys --ptp-allowed-grandmaster`) names the old ones, so it
  refuses the leader it was made to allow: a clock that may serve then
  serves by itself, and `anyway ptp sys` holds over with no leader. Turn
  the lists off, upgrade the clocks, read each new identity, then make the
  lists again. To read it: `anyway ptp` on the clock's own machine prints
  it at the start, and `anyway ptp sys --observe` with no list prints the
  leader's as `leader=`. A list that holds an identity in the old form
  (FF-FE in the middle) is said by `PtpService::allow_list_warning`, which
  a host should show, and in a note of `anyway ptp sys`. The same goes for
  an identity kept in a stream description or a monitoring tool. Other
  makers' clocks keep theirs.
- The new identity is an ELI-48 on the Administrator CID 3A-A3-F8
  (`anyway-conformance`'s `identity`), no longer the card's MAC with
  FF-FE. It is hashed from the card's address with the machine's own ID
  as the key (`/etc/machine-id`, the Mac's hardware UUID, Windows'
  `MachineGuid`; read, never sent), so it is the same for every account
  and service on the machine, and the address cannot be checked against
  it. Where the system has no such ID the key is a secret kept for the
  account (`clock-identity.key`), else a built-in one: `anyway ptp` says
  which, and `PtpService::identity_key` gives it. In a container, see
  `--clock-id` in docs/COMMAND.md. An identity made up for the run is
  random on the same CID.
- `--conformance <SPEC>` for every command. Under `strict`: IEEE 1588's
  election (no follow-first, no serve hold, no wait for a second worse
  Announce; each is a row of its own, and `Election` in `PtpConfig`), the
  default values of AES67 Annex A for PTP (the media profile itself is not
  claimed), `send` with TSMODE and
  TSDELAY, `receive --sync-failure report` by default and no fall-back to
  the stream's own timing when there is no PTP lock, and every flag
  that departs refused (exit status 2) with the override that allows it.
  When given, a status line names the setting, the departures in force
  and the residual ones strict cannot turn off yet.
  A departure of a newer `anyway-conformance` that this version does not
  know how to turn off is among the residual ones.
- `--aes67-defaults` is deprecated: it warns and is the same as
  `--conformance anyway,aes67.priority1=off,aes67.announce-interval=off,aes67.announce-timeout=off,ptp.foreign-window-floor=off`.
- `--ptp-announce-interval`, `--ptp-sync-interval`,
  `--ptp-delay-req-interval` and `--ptp-announce-timeout` are taken under
  the AES67 profiles too, within AES67-2018 A.2.2's ranges (the row
  `aes67.master-ranges` is retired). `PtpProfile::interval_ranges`.
- The election compares this clock's own data set with an Announce by
  IEEE 1588-2019 9.3.4 (Figures 34 and 35), in every mode. An Announce
  from another port naming this clock as grandmaster is never better than
  it and never followed, whatever it says and whatever the allow-list: a
  clock cannot be made to follow itself.
- currentUtcOffset comes from this machine (the kernel's TAI offset on
  Linux, else a leap-seconds.list not past its expiry) or, when
  following, from the leader (and while its time is carried on after it
  goes, not on this clock's own time); it is announced valid only when one of
  them says. It was the constant 37, always valid. `net::tai_offset`.
- A twin (an Announce under this clock's identity it did not send) now
  makes a clock whose identity this program made take a new, random one
  on the same CID (`PtpEvent::IdentityRenewed`), once in a run. No
  other clock should have that one, so an Announce that carries it is
  taken as forged: it is dropped and counted (`ClockStatus::forged_announces`), and the clock
  serves on. A clock with
  a given `--clock-id`, or with an allow-list, keeps the old rule.
- CLOCK_DESCRIPTION gives IEEE 1588-2019's identifiers for its default
  profiles (I.3.1, I.4.1) in PTP 2.1, 2008's in 2.0 (the row
  `ptp.profile-identifier` is retired).
- A statement for AES67-2023, in the order of its Annex G:
  docs/conformance/aes67.md. It is self-assessed (no outside body has
  tested or certified it) and is not a claim that the product conforms:
  it gives each requirement's answer with its evidence, 16 departures in
  force as delivered (8 under `aes67=strict`) and the requirements still
  open, and it does not claim the media profile of Annex A. One device
  has been tried against it. It is made from conformance/aes67.toml and
  the departure registry, and a test fails when it is stale.
- `anyway-stream` depends on `anyway-conformance` (re-exported as
  `anyway_stream::conformance`), the conformance switch's shared crate,
  released from Anyway Base (Anyway-Audio/anyway-base).
- `anyway ptp sys --ptp-allowed-grandmaster` departs from IEEE 1588-2019
  9.3 (`ptp.leader-allow-list`), so `strict` refuses it unless that
  departure is allowed.

### Changed: `receive --stream-clock` keeps its clock when the network's path changes

This affects everyone who receives without PTP: `anyway receive
--stream-clock`, `ReceiveSession` timed by the stream's packets, and a
stream retimed after a sync failure.

- **Before**, when all packets began to come more than 20 ms later or
  earlier (a Wi-Fi roam, a route that changed), or after 2 s without any,
  the recovered clock started over: about 5 s of settling, a jump in the
  audio, and the rate learned again.
- **Now** it keeps its place and its rate while the sender's headers run
  on. If the delay you play at still covers the later packets, nothing is
  heard. If it doesn't, the clock moves once, keeping its rate: one gap.
  It also moves once when the path is more than 200 ms from where it was.
- **What you may notice**: after a path that became shorter, the delay
  stays as it was, rather than shrinking after a restart. Restart the
  receiver to get the shorter one.
- A sender that restarts, or whose timestamps jump, still starts the clock
  over, as before.
- `StreamClock::packet_heard` takes what the receiver knows of each packet;
  `StreamClock::packet` works as before. Tested on the arrivals of a real
  stream over Wi-Fi from another computer.

### Added: `anyway link`, audio between two sites over a VPN

**What it is for:** sending audio between two places you have joined with a
VPN (Tailscale, WireGuard) or a private network: studio to studio, home to
studio, either way or both. Lost packets are asked for again, and the delay
is measured once and then held.

**What it is not for, yet:** the open internet. `anyway link` does not
encrypt the audio itself; only your VPN keeps it private. So it refuses
every address that isn't private or a VPN's, to call and to be called from.
A private address alone does not make a path private:
[docs/linking-sites.md](docs/linking-sites.md) says what to look out for.

`anyway-stream` (`link_session`) and the `anyway` command. The design:
[docs/design/wan-links.md](docs/design/wan-links.md).

- One end listens on one UDP port, the other calls, and L16 or L24 audio
  goes either way or both. Lost packets are asked for again. The delay
  (`short`, `normal`, `safe`, or a number of ms) is chosen from the line,
  measured for 10 s, and then held; it takes 20 ms to 2 s.
- The listening end answers only the addresses given with `--from`. What
  counts as a private or VPN address is a fixed list (100.64.0.0/10 and
  fd00::/8 included).
- `anyway link status` says what this user's running links are doing and why
  one is bad. A link writes that to a file only its user can read; nothing
  listens for it.
- Each end follows the other's rate; with `--ptp` and traceable
  grandmasters at both, audio plays at its timestamp plus a fixed delay.
- A line that carries too little stops the sender, which says what it needs
  and tries again by itself.
- It is not AES67 conformance across the internet, and is not claimed to be.
- The logic is in `anyway-link-core` (no I/O, no dependencies), a new crate
  of Anyway Base. `getrandom`, until now only with the feature `srtp`, is a
  dependency of `anyway-stream`.

### Added: `anyway send --ttl`, and a warning for public addresses

- `--ttl` (`SendConfig::ttl`): how many routers a stream's packets may pass.
  Without it 32 for multicast and the system's own for unicast, as before.
- A stream sent to a public unicast address is warned about: it is neither
  encrypted nor repaired (`SendSession::warnings`).
- [docs/linking-sites.md](docs/linking-sites.md): linking sites through SRT
  or RIST gateways, with the commands checked in network namespaces.

### Added: `anyway ptp sys --ptp-allowed-grandmaster`

`anyway` command (and `phc_tools::run::run_ptp_sys`, which now says a
refused grandmaster in its notes).

- `anyway ptp sys --ptp-allowed-grandmaster <IDENTITY>` follows only the
  grandmasters listed, by clock identity as the status line prints it
  (`00-1D-C1-FF-FE-12-34-56`; repeat it or use commas; 64 at most). It
  is the library's allow-list (`PtpConfig::allowed_grandmasters`), which
  the command had no option for. Any other clock's Announce is dropped
  and named in a note. The step guard bounds how fast a hostile leader
  can move the clock, not how far in the end (about 52 minutes in a
  year); the list bounds that, against every clock but one that copies
  a listed identity. See `docs/ptp-sys.md`, "The step guard".

### Changed: `anyway-stream-proto`, `anyway-dns` and `anyway-ptp-servo` are released from Anyway Base

- The three crates that every Anyway product shares moved, with their
  history, to Anyway Base (https://github.com/Anyway-Audio/anyway-base): one
  workspace, one version line (from 0.1.0-beta.8) and one release for
  them, which Anyway Control, Anyway Route and Anyway Clock use too.
  Their names on crates.io, their APIs and their features are unchanged;
  only their `repository` link is new. `crates/anyway-dns`,
  `crates/anyway-stream-proto` and `crates/anyway-ptp-servo` are gone
  from this repository, and so are the fuzz targets of their parsers
  (`rtp`, `sdp`, `sap`, `ptp`, `rtsp`, `pcm_decode`, `dns_wire`,
  `dns_message`) and their corpora, which went with them.
- `anyway-stream` and `anyway-cli` require them as `0.1.0-beta.9` (that
  version or any later `0.1`), no longer with `=`: Anyway Base promises
  that its frozen crates' APIs only grow within `0.1`, and checks it in
  CI. A program built on `anyway-stream` and on Anyway Control therefore
  resolves whichever release of `anyway-dns` each was made against (the
  reason Anyway Control 0.1.0-beta.6 had to be released), and a new
  version of a shared crate needs no release here. Nothing changes in
  behaviour or in `anyway-stream`'s API (`anyway_stream::proto` and the
  re-exported `ServoKind` are the same items).
- With 0.1.0-beta.9 of them, a description with no `a=ptime` is read as 48
  frames a packet at 44.1 kHz (AES67-2023 7.2.1; it was 44), and a RAVENNA
  name with a control character is refused.
- CI here no longer builds, lints, tests or fuzzes those three crates
  (Anyway Base's does, with the same gates), and the semver job blocks for
  no crate until the release candidates.
- **Breaking** (`anyway-stream`): `phc_tools::ServoKind`, re-exported
  from `anyway-ptp-servo`, is `#[non_exhaustive]` from that crate's
  0.1.0-beta.9, so a `match` on it needs a `_` arm. `anyway-stream`
  requires `anyway-ptp-servo` 0.1.0-beta.9 or later for that reason.
  `phc_tools::make_servo` panics for a kind it does not know and never
  makes another servo in its place; it knows every kind of
  0.1.0-beta.9.

### Fixed: a stream on two legs whose packets are another size than its SDP says

`anyway-stream` (ST 2022-7 receive).

- The merger took the packet size from the description. A sender whose
  packets were another size (48-sample packets at 44.1 kHz described as
  1 ms, 96 or 47 frames where 48 were described) reached the ring at
  about a tenth of its packets on two legs, near silence, while the same
  stream played clean on one. The merged stream now learns the size from
  the packets, as each leg does. Packets smaller than described (6 where
  48 are described) are merged too; the table of packets seen then
  remembers the newest 1,024 and not the whole ring, so a copy or repair
  more than 1,024 packets late is not used.

### Changed: `anyway ptp sys` guards its steps, its sleeps and what it tells the kernel

`anyway-stream` (`phc_tools::ptp_sys`) and the `anyway` command. Linux.

- **A step guard.** PTP is not authenticated: any clock on the domain
  can become the leader and call its time traceable. After the start
  (the first step, or 4 readings without one) the system clock is no
  longer stepped further than `--max-step-ms` (default 1000; 0 for no
  limit; `Trust::max_step_ns`) to any leader. Such a reading is refused
  (`no_reading=step-refused`, a note beginning `ALARM`), and the clock
  keeps its time, holding over, until the leader is within the limit
  again or the program is restarted. The same holds over the run: a
  leader whose time has moved further than the limit and 100 ppm of the
  time run against this machine's own steady clock
  (`CLOCK_MONOTONIC_RAW`) since the start is refused too, so small
  steps cannot add up (`phc_tools::ptp_sys::WALK_DRIFT`). A clock found
  within the limit at its first reading has no step of any size left.
  Before, any leader that claimed
  traceable time could set the time of day to anything, at any moment.
- **After a sleep** the follower's time is from before the sleep until
  its engine has measured afresh. Readings are now passed over
  (`no_reading=after-sleep`) until the engine says it has acted on the
  sleep, and the servo starts afresh; with `--servo pi` the clock could
  be stepped back by the time slept. The step guard allows, once, what a
  hardware clock may have drifted while asleep (100 ppm).
- **The kernel is told the truth.** While steering (not `--observe`, not
  `--alongside`) the kernel's `STA_UNSYNC` is cleared only while locked,
  with a reading, to a leader that says its time is traceable on the PTP
  timescale with a stated accuracy; otherwise, and at exit, it is set.
  `esterror` is the offset left; `maxerror` adds the leader's stated
  accuracy and the whole path delay (an asymmetric path can hide all
  of it); with no path delay measured nothing is claimed. Set
  unsynchronised when the program panics too; killed outright, the
  kernel's own bound runs out after about 9 hours. TAI − UTC is set in the kernel
  (`CLOCK_TAI`) from the leader's currentUtcOffset when it is valid and
  is the figure in use. Before, none of these was touched, so
  `timedatectl` said "synchronized: no" for ever, or kept a "yes" left
  by an NTP daemon through any holdover.
- `--untraceable-limit-ms` is refused when it is not a finite number, and
  when given without `--untraceable` (where it did nothing). The limit is
  documented as judged at each reading, not over a run.
- `ptp4l -fS <file>` is no longer taken for a ptp4l on software
  timestamps (`-f` takes the next word; the same for chronyd's options
  with a value), and a `/proc` that hides processes is covered by a test.

### Fixed: PTP management answers go at DSCP 0; a GNSS line could panic

`anyway-stream`.

- A PTP management answer left at DSCP 46 with the clock messages.
  AES67-2023 Table 1 (clause 6.2) puts only the clock messages in that
  class; a management answer now goes best effort (0). If the system
  then refuses to put the clock marking back, `PtpService::dscp_warning`
  says so and it is tried again at each send. Found by reading
  our own packets off a wire: `tests/wire_marking.rs` and
  `scripts/wire-marking.sh` check, over a veth pair across two network
  namespaces, the DSCP of every PTP message, RTP and SAP, and the IGMP
  version 3 and version 2 reports for our joins (AES67-2023 clauses 6.2
  and 10.2). Linux only; in CI.
- `phc_tools::nmea`: a time or date field of the right length holding a
  multi-byte character panicked. It is a bad field now. A fuzz target,
  `nmea`.

### Added: every stream shape's SDP through AMWA SDPoker

- `tests/sdp_shapes.rs` describes 34 stream shapes with each of the 4
  clocks a description can name (AES67 L16 and L24 at 1 to 8 channels,
  each packet time, 44.1 and 96 kHz, the ST 2110-30 levels, ST 2110-31,
  unicast, two legs), and `scripts/sdpoker.sh` checks all 136 with
  SDPoker at a pinned commit, in a container; in CI. It finds nothing,
  but that L24 at 44.1 kHz is outside ST 2110-30, which is so.

### Fixed: the release run

- `scripts/test-install-attestation.sh` left a variable of one case set
  for the next on macOS's `/bin/sh`, so its case for a tag that is not
  on `main` failed there, and with it the release run of 0.1.0-beta.8.
  Each case now starts clean. `scripts/install.sh` itself is unchanged.
- The Mac command of a release is built on an Intel Mac of GitHub's, for
  Apple silicon, and tried on an Apple silicon Mac before the release is
  made: GitHub started hardly any Apple silicon Mac on 2026-12-22. One
  line of `release.yml` switches back. The publish run has the same
  choice as an input, `mac_runner`.
- The release build uses the toolchain `release.yml` pins, not the
  `stable` of `rust-toolchain.toml`.

### Added: a download can be checked against who built it

- Every file of a release, and its `SHA256SUMS`, now has a build attestation (GitHub artifact
  attestations): a signed statement that this repository's release workflow built that file,
  for that version's tag. `gh attestation verify` checks it; `docs/verifying-downloads.md` says
  how, and what is still trusted. Releases up to 0.1.0-beta.7 have none.
- `scripts/install.sh` checks it where the GitHub CLI (`gh`) is installed and signed in (and
  that the version's tag is on `main`), and then installs nothing that does not pass. Without
  `gh` it says the check was not made and goes on with `SHA256SUMS`, as before. New:
  `--require-attestation`, `--no-attestation`, `ANYWAY_ATTESTATION`.
- For the releases up to 0.1.0-beta.7, `scripts/install.sh` now installs only the archives
  that were in them on 2026-12-22 (it holds their SHA-256): a mirror (`ANYWAY_RELEASES_URL`)
  with other files for those versions needs `--no-attestation`.
- The released commands are built with a pinned Rust toolchain (1.100.1) on a pinned macOS
  runner image.

### Fixed: when a PTP message left, on a card that does not stamp it

`anyway-stream` and the `anyway` command.

- On Linux, event messages (Sync, Delay_Req and the peer delay messages)
  are now stamped by the kernel as the driver takes them, where the card
  does not do it. Before, the middle of the send call was taken: a call
  that ended late moved the stamp by half as much, and a peer's measured
  link delay by a quarter, below zero at times (linuxptp's ptp4l measured
  -778 ns on loopback). Where the kernel gives no stamp (some drivers,
  macOS, Windows), the middle is still taken, and that is now said, with
  how far off it may be: `PtpService::departure_stamps`, a line from
  `anyway ptp`, and `tx_*` in its `--measure`. A clock that loses the
  kernel's stamps while it serves announces the wider variance.
- A delay that comes out below zero is still used as 0, but no longer
  hidden: `PeerDelayStatus::last_link_delay_ns` gives it as measured (it
  gave 0) and `negative_link_delays` counts them; for Delay_Reqs,
  `Status::last_path_delay_ns` and `negative_path_delays`.
- Where a driver stamps and one stamp does not come, that Delay_Req's or
  Pdelay_Req's measurement is dropped and counted (`dropped`), as it was
  for a card's.
- `ClockStatus::late_sync_stamps` counts only Syncs that nothing better
  than the send call timed.

### Added: `anyway ptp sys`, the system clock on a PTP leader's time (ptp4l's role)

`anyway-stream` and the `anyway` command. Linux only.

- `anyway ptp sys` keeps the system clock (`CLOCK_REALTIME`) on the PTP
  leader's time on a machine with no PTP hardware clock, as `ptp4l -S`
  does (and as ptp4l with phc2sys do on one that has: the card's
  hardware timestamps are used where it has them, its clock is not
  steered). It follows `--domain` on `--interface` with the engine's own
  follower and hands the follower's time to the discipline of `anyway
  phc sys` (`phc_tools::sys::SysSync`): the same Kalman and PI servos, a
  step at the start past 20 µs and later only past `--step-limit-ms`
  (default 128 ms; 0 never), slewing through `clock_adjtime` otherwise,
  holdover, the kernel's leap second armed from the leap-second file. It
  refuses to steer while another program steers the system clock unless
  `--alongside` (the check `anyway phc sys` makes, shared; `anyway ptp
  sys` is now one of the programs it finds). Needs `CAP_SYS_TIME` and
  `cap_net_bind_service`. One status line each update: the offset to the
  leader, the path delay, the frequency, the leader's identity, its
  clockClass and clockAccuracy. See `docs/ptp-sys.md`.
- Follower only by construction: `phc_tools::ptp_sys::follow_only` makes
  any `PtpConfig` a follower's (`Serve::Never`, no management answers,
  the card's clock not steered); `--grandmaster` and `--priority1` are
  refused. A loopback test (`tests/ptp_sys.rs`, domain 113) checks that it
  sends nothing while alone and nothing but Delay_Reqs beside a leader.
- `--observe` steers nothing and needs only the PTP ports: it measures
  the real system clock's offset from the leader (however chrony or
  another program keeps it) and shows what the servo would do, steering
  a copy of the system clock kept in the program.
- The accuracy with software timestamps is not measured yet with it
  steering; `docs/ptp-sys.md` says what is known.
- Only a leader that says its time is traceable (flagField
  timeTraceable) on the PTP timescale is followed: a free-running one
  (a Dante unit at class 248, say) is measured and never steered to
  (holdover, with a note). `--untraceable` follows one anyway, and even
  then never moves the system clock more than `--untraceable-limit-ms`
  (default 1000; 0 for no limit) to it. A new leader (grandmaster or
  master port) restarts the servo, whose first decision may step again;
  the reading after each step is passed over.
- `--ptp-steer-card-clock` and `--ptp-max-step` are refused with it.
- The another-steerer check (shared with `anyway phc sys`) now also
  finds `ptp4l -S` (software timestamps: the system clock is its port's
  clock; a ptp4l on hardware stamps is still phc2sys's partner and not
  refused), no longer counts `chronyd -x` (which leaves the clock
  alone), and says so when `/proc` cannot show every process.
- Library: `phc_tools::ptp_sys` (the core, no I/O), `phc_tools::run::run_ptp_sys`
  and `PtpSysOptions`, `phc_tools::sys::SysSync::restart`, and
  `phc_tools::linux::look_for_steerers`.
- **Breaking** (`anyway-stream`): `phc_tools::sys::Method::Follower`, a
  new variant of a public enum that is not `#[non_exhaustive]`: a match
  on `Method` outside this crate needs an arm for it.

### Added: PTP's peer delay mechanism (P2P), and IEEE 1588's default profiles

`anyway-stream` and `anyway-stream-proto`; the `anyway` command.

- A PTP port can measure its path delay by the peer delay mechanism
  (IEEE 1588-2019 11.4) instead of the delay request-response one:
  `PtpConfig::delay_mechanism` (`DelayMechanism::P2P`), `anyway
  --ptp-delay-mechanism p2p`. It sends Pdelay_Req to 224.0.0.107 every
  2^`log_min_pdelay_req_interval` s (`--ptp-pdelay-interval`, 0 by
  default, 0 to 5), answers every Pdelay_Req two-step whether following
  or serving, reads one-step and both kinds of two-step answers, and
  corrects the peer's turnaround by the neighbor rate ratio (beyond
  11.4.2, which does not ask for it; the effect is at most the
  turnaround times |ratio - 1|, halved). A request answered by more than
  one port is not used, whatever order the answers come in (each answer
  waits for its 1 s window to end), and then no answer is used until 16
  requests in a row are answered by one port (11.4.3 c 2). A change of
  the lone responder within 64 request intervals of a second responder
  starts a hold again. Each such event, or a change of peer, empties the
  follower's delay filter as well. A P2P port
  answers no Delay_Req and an E2E port no Pdelay_Req. The default stays
  E2E. Not on `card`.
- `PtpProfile::Ieee1588E2E` and `PtpProfile::Ieee1588P2P` (`--ptp-profile
  1588-e2e`, `1588-p2p`): IEEE 1588-2008 Annex J's two default profiles
  at their default values (a Sync a second, Announces every 2 s, receipt
  time-out 3, priority1 128, the profile identifiers in
  CLOCK_DESCRIPTION). Every range J.3.2 and J.4.2 give can be set:
  `PtpConfig::intervals` (`PortIntervals`: logAnnounceInterval 0 to 4,
  logSyncInterval -1 to 1, logMinDelayReqInterval 0 to 5,
  announceReceiptTimeout 2 to 10), or `--ptp-announce-interval`,
  `--ptp-sync-interval`, `--ptp-delay-req-interval` and
  `--ptp-announce-timeout`. A value outside its range, or any under
  another profile, is refused with the reason. With a configured
  time-out, a clock that may serve listens that many of its own Announce
  intervals (at least 6 s) before it does.
- portDS through management gives delayMechanism, peerMeanPathDelay and
  logMinPdelayReqInterval as they are (they were E2E, 0 and 0); `anyway
  ptp query` names the two profiles. meanLinkDelay is the least of the
  last 16 link delays, a negative one taken as 0 (how-it-works.md says
  why; IEEE 1588 leaves the filter to the implementation).
  `ClockStatus::peer_delay`
  (`PeerDelayStatus`) gives the link delay, the peer, the rate ratio and
  the counts; `anyway ptp` prints the link and `--measure` its numbers.
- `anyway-stream-proto`: `ptp::Message::{PdelayReq, PdelayResp,
  PdelayRespFollowUp}`, read and written (54 octets each), with
  `ptp::PDELAY_MULTICAST`, `management::DEFAULT_E2E_PROFILE`,
  `DEFAULT_P2P_PROFILE` and `DELAY_MECHANISM_P2P`. A Pdelay message
  parsed as `Message::Other` before. The new variants and fields
  (`Transmit::group`, `Sent::{PdelayReq, PdelayResp}`,
  `ClockConfig` and `PtpConfig`'s `delay_mechanism` and
  `log_min_pdelay_req_interval`) are on `#[non_exhaustive]` types: no
  break.
- A new fuzz target, `ptp_peer_delay`, drives a P2P clock with any
  messages at any times.

Tested on loopback only: between two of our clocks, and against
linuxptp 4.4's `ptp4l -P` (software stamps) each way, in a network
namespace in CI; a recorded `ptp4l -P` exchange is read and answered
in the unit tests. Not tried on hardware: a P2P device on a wire,
hardware timestamps on a P2P port, or a transparent clock between.

### Added: `anyway phc --oscillator` (Linux)

`anyway phc sys` and `anyway phc gnss` take `--oscillator crystal`
(the default, as before), `tcxo`, `ocxo`, or two numbers `WFM,RWFM`
(white and random-walk FM, Allan deviations at 1 s). It sets the Kalman
servo's model and so how fast the holdover bound grows: in the tests'
simulated holdover the bound at 300 s is 47 920 ns with the crystal
model, 4875 ns with the TCXO figures and 356 ns with `ocxo` (with the
TCXO figures the bound alone would allow class 7 for minutes at the
default 1000 ns limit, where the crystal model allows about 20 s; see the
cap below). The TCXO and OCXO figures are typical ones from
published datasheet figures, not measured; the sources are in
`phc_tools::Oscillator` and [docs/phc-tools.md](docs/phc-tools.md),
which also says when the PI servo beats the Kalman servo (a clock
wandering more than about three times its model, such as a hot Pi).

The bound assumes no frequency step when holdover starts; in the tests'
simulation a 10 ppb step left the true error at 1072 ns, and 20 ppb at
2092 ns, when class 7 ended at the 1000 ns limit; with the OCXO figures
class 7 lasted 912 s and a 10 ppb step took the error to 9138 ns. So
until holdover is measured, both presets, `--oscillator tcxo` and
`--oscillator ocxo`, state class 7 for at most 20 s (about the crystal
model's own time in class 7), whatever `--holdover-max-s` says: a preset
steers better than the crystal model but never claims class 7 for
longer. The cap lifts once you have measured holdover and give the
figures as numbers (`3e-10,3e-10`, `1e-10,1e-11`, or your own). The
docs say how to measure holdover itself before trusting class 7.

**Breaking** (anyway-stream, not frozen): `phc_tools::make_servo` takes
an `Oscillator`; `SysConfig`, `GnssConfig`, `SysOptions` and
`GnssOptions` have an `oscillator` field (`Oscillator::CRYSTAL` in the
defaults); `SystemClock::take_over` takes `keep_leap` and
`linux::taken_over_status` likewise; `UtcOffsetSources::at_phc`
returns an `AtPhc`.

### Fixed: `anyway phc sys` leap seconds at the edges and alongside another program (Linux)

- The leap second is armed in the kernel from 10 s into the last UTC
  day and disarmed 10 s after midnight (was: exactly the last day, by
  the card's clock). A system clock still seconds off the card's at the
  start could otherwise have had the leap made a day early, or lost it.
  In the 10 s after midnight only a leap armed before it is kept, none
  is armed afresh (that one the kernel would make a day late), and a run
  that stops after midnight clears the arming it made.
- With `--alongside` and the figure from `--utc-offset` or the kernel,
  each reading cleared the kernel's leap bits, undoing a leap chronyd
  (or another program) had armed. It now clears only a leap it armed
  itself, and with `--alongside` leaves an armed leap alone at the start
  too.
- Documented: a figure given with `--utc-offset` stays, so after a leap
  second `sys` leaves the system clock 1 s off UTC until run again with
  the new figure.

## Anyway Stream 0.1.0-beta.8 (2026-12-22, never released)

Tagged, never released, because its installer test failed on macOS;
nothing was published. The tag `v0.1.0-beta.8` stays, with no release
page and no crate. Its changes are those of 0.1.0-beta.9 above.

## Anyway Stream 0.1.0-beta.7 and the crates released with it (2026-12-21)

PTP on the card: hardware timestamps on Linux, on by default where the
card allows, with the new `anyway-ptp-servo` servos (PI and Kalman) behind
`anyway phc`, our tools in the roles of phc2sys and ts2phc; `anyway ptp
query`, a read-only management query; `Input::probe` in
`anyway-stream-audio`; TS-DF on receive and the 125 µs sender timing
asserted in CI; a network guide for operators; and dependency updates
with the MSRV raised to Rust 1.95.

### Versions of this release

| Crate | Previous | This release |
|---|---|---|
| `anyway-stream` | 0.1.0-beta.6 | 0.1.0-beta.7 |
| `anyway-stream-audio` | 0.1.0-beta.6 | 0.1.0-beta.7 (`Input::probe`) |
| `anyway-stream-proto` | 0.1.0-beta.6 | 0.1.0-beta.7 (additions only: `ptp::quality`, `ts_df`) |
| `anyway-ptp-servo` | 0.1.0-beta.6 (published by hand, ahead of this release) | 0.1.0-beta.7 (now a dependency of `anyway-stream`) |
| `anyway-card-bridge` | 0.1.0-beta.6 | 0.1.0-beta.7 (follows `anyway-stream`) |
| `anyway-cli` | 0.1.0-beta.6 | 0.1.0-beta.7 |
| `anyway-dns` | 0.1.0-beta.3 | 0.1.0-beta.4 (no source change: its manifest needs Rust 1.95 and takes if-addrs 0.16 and windows-sys 0.61; no API change) |
| `anyway-card-layout` | 0.1.0-alpha.5 | unchanged |
| `anyway-card` | 0.1.0-alpha.6 | unchanged |

`anyway-dns` takes a new number although its code is the same: with the
exact pins, `anyway-stream` 0.1.0-beta.7 against 0.1.0-beta.3 would build
with if-addrs 0.13 and windows-sys 0.59 under `anyway-dns`, a set never
tested together. Anyway Control pins `anyway-dns` too, and moves its pin
to `=0.1.0-beta.4` to be built in one tree with this release.

Pull requests since 0.1.0-beta.6: #128 (PTP hardware timestamps on
Linux, and steering the card's clock), #129 (`anyway-ptp-servo`), #137
(one base: `ptp::quality`, the 0xFFFF variance, Android on the Linux
clock, the doctor's leader), #139 (SAP hold times), #140 and #141 (PTP
management answers to the request's port, NULL SET and COMMAND,
slave-only clockClass 255), #142 (dependencies, MSRV 1.95), #143
(`anyway ptp query`), #144 (`anyway phc`), #145 (`Input::probe`), #146
(network guide, docs only), #147 (TS-DF, the 125 µs sender timing in CI),
#148 (a short CI suite on pull requests, CI only), #150 (`anyway phc`
as close as phc2sys on a crystal clock, measured on a Raspberry Pi 5).

Hardware: what each change was measured on is in its entry below. The
release's own hardware checks (docs/RELEASING.md, "Hardware checks") are
recorded in the release note, each run or not run.

### The semver report, read

`cargo semver-checks` 0.52.0 against crates.io (`scripts/semver-report.sh`):
no break in `anyway-dns`, `anyway-stream-proto`, `anyway-stream-audio`,
`anyway-ptp-servo` or `anyway-card-layout`. In `anyway-stream` it reports
one:

- **Breaking**, for code that needs them to be unwind-safe only:
  `PtpService` and `SendSession` no longer implement `UnwindSafe` or
  `RefUnwindSafe` (`auto_trait_impl_removed`). The clock's shared state
  now holds the card's clock and controls for hardware timestamps (#128)
  as trait objects. Code that moves either into `std::panic::catch_unwind`
  wraps it in `AssertUnwindSafe`. `Send` and `Sync` are unchanged.

### Fixed: `anyway phc` follows a crystal clock as closely as phc2sys (Linux)

On a Raspberry Pi 5 `anyway phc sys` kept the system clock to a median
of 59 to 179 ns from the card's clock where phc2sys kept 18 ns. Two
causes, both fixed:

- The Kalman servo assumed a frequency about sixty times steadier than
  a crystal's (the servo crate's defaults), so the offset wandered for
  minutes. `anyway phc` now models a crystal (random-walk FM 3 × 10⁻⁹ at
  1 s, from the Pi's own figure of about 1.75 × 10⁻⁹). Simulated with the
  Pi's noise: 11 ns median against PI's 13. The holdover bound grows
  faster with it, so `gnss` states class 7 for about 20 s, not minutes,
  at the default 1000 ns limit.
- Taking over the system clock did not cancel a slew another program
  (systemd-timesyncd) had left the kernel: the kernel takes `ADJ_OFFSET`
  only while its PLL is on, and the PLL was turned off in the same call.
  The slew went on moving the clock for minutes after the start. It is
  now cancelled first, and a note says how large it was.

Measured on the Raspberry Pi 5 afterwards (10 min runs, A-B-A, after
the first minute, median/p99 against the card's clock): `anyway phc
sys` 17/66 and 17/61 ns, phc2sys 17/60 ns. The first run found and
cancelled a 33 µs slew left by systemd-timesyncd.

### Added: `anyway phc`, the card-clock tools in the roles of phc2sys and ts2phc (Linux)

Three commands for a network card's PTP hardware clock, written from the
kernel's interface and the NMEA formats, not from linuxptp's code
([docs/phc-tools.md](docs/phc-tools.md)). None serves PTP.

- `anyway phc sys` keeps the system clock in step with a card's clock.
  The offset is read with `PTP_SYS_OFFSET_PRECISE`, else the best of N
  `PTP_SYS_OFFSET_EXTENDED` (or `PTP_SYS_OFFSET`) readings. An
  anyway-ptp-servo servo (Kalman by default, `--servo pi`) steers the
  system clock through `clock_adjtime`. It never steps for a leap second
  itself: from the leap-second file it arms the kernel (`STA_INS`,
  `STA_DEL`) on the last day, the kernel makes the second, and TAI − UTC
  is looked up at the card's time so the servo never sees it. It refuses while chronyd, ntpd,
  systemd-timesyncd, phc2sys, timemaster or another `anyway phc sys`
  runs, unless `--alongside` is given.
- `anyway phc gnss` disciplines a card's clock from a GNSS receiver's
  pulse per second on one of its pins, each second named by the
  receiver's RMC or ZDA sentences (serial port or gpsd). It handles the
  edge choice and pulse-width filtering, labels that disagree, leap
  seconds and holdover. The clock quality it states is only what it can
  show: no lock while the receiver's RMC says it has no fix, or with no
  sentences for 5 s (a receiver sending only ZDA, which has no fix field,
  locks on its pulses and labels alone), and no holdover (class 7) without the servo's error bound, so none with
  `--servo pi`. On a driver that stamps both edges whatever is asked
  (igb, igc) it needs `--pulse-width`. It refuses while ts2phc, ptp4l,
  phc2sys, timemaster or another `anyway phc gnss` runs, unless
  `--alongside`; `--alongside-ptp4l` lets only ptp4l run beside it (a
  grandmaster on the same card). `--observe` changes nothing and reads alongside ts2phc
  (Linux 6.7 on).
- `anyway phc offset` measures the system clock against a card's clock
  and changes nothing.
- `scripts/phc2sys-compare.sh` compares `anyway phc sys` with phc2sys
  on one machine (600 s each, median and p99 of |offset|).
- Library: `anyway_stream::phc_tools`. The cores (`sys::SysSync`,
  `gnss::GnssDiscipline`, `nmea`, `utc_offset`) do no I/O and build
  everywhere. The Linux side (`linux`, `run`) is Linux only.
  anyway-stream now depends on anyway-ptp-servo, which is therefore
  published, before anyway-stream (docs/RELEASING.md). `phc_tools`
  re-exports its `ServoKind`, so anyway-ptp-servo is part of
  anyway-stream's public API; the semver report checks it too.

### Added: TS-DF on receive, and the 125 µs sender timing asserted in CI

- **TS-DF** (time-stamped delay factor, EBU Tech 3337 clause 3.1; the
  audio delay variance of SMPTE RP 2110-25 clause 4.11.1) is computed for
  every received stream, a second at a time on the arrival stamps:
  `ReceiveCounts::ts_df_ns` (the last whole second),
  `ts_df_worst_ns` and `ts_df_periods`; the computation alone is
  `anyway_stream_proto::ts_df::TsDf` (no I/O, `no_std`). `anyway
  receive` prints it as `TS-DF` on its status line. On this machine's
  clock, not PTP time: a sender whose clock runs `p` ppm from it adds up
  to `p` µs.
- **Sender timing at 125 µs** (AES67 clause 7.5 via ST 2110-30 clause
  6.2.1): a loopback test sends levels B, BX, C and CX and checks the
  receive side's TS-DF and the sending thread's wake. CI's Linux job runs
  it in release with real-time scheduling and asserts under 17 packet
  times (2.125 ms), no stall or loss, regular timestamps; elsewhere it
  measures and prints. The 1 packet time recommendation has an ignored
  bench test (`sender_at_125_us_within_one_packet_time`). See
  docs/st2110-30.md, "Sender timing at 125 µs".

### Added: `Input::probe` (anyway-stream-audio)

- **`Input::probe(part)`** reads an input device's channels (and the line
  `Input::description` would say) from its default configuration, building
  and starting no stream: the device's input stays off, and on a Mac no
  microphone indicator comes on. For a program that needs a device's inputs
  before any send takes them; Anyway Route will use it instead of opening the
  device at start. It finds the device as `Input::open` does, and fails as it
  does when the device is not found, will not give its configuration or has
  no input channels. `InputProbe` holds what it reads.

### Added: network guide for operators

[docs/network-guide.md](docs/network-guide.md): PTP-aware switches, leader-only
ports, IGMP snooping with a querier, QoS (PTP at DSCP 46 in the top queue),
management messages, spare ports, allow-lists and logging, Wi-Fi off, a
separate control network, PTP blocked at guest and site edges, GNSS
antenna siting and 802.1X; and opening the routing page by IP address from a
Flatpak browser. Documentation only; claims not tested here are marked
UNVERIFIED.

### Added: `anyway ptp query`, a read-only PTP management query

`anyway ptp query [WHAT]...` sends PTP management GETs (IEEE 1588 clause
15) to the PTP group, or with `--to` to one clock, on `--domain` (default
0), and prints each clock's DEFAULT_DATA_SET, CURRENT_DATA_SET,
PARENT_DATA_SET, TIME_PROPERTIES_DATA_SET, PORT_DATA_SET and
CLOCK_DESCRIPTION, and any MANAGEMENT_ERROR_STATUS refusal by name;
`--json` for one JSON object, `--timeout-ms` for the wait. GET only: it
never sends SET or COMMAND and serves no time. See
[COMMAND.md](docs/COMMAND.md#anyway-ptp-query-what).

### Added: anyway-ptp-servo, PTP clock servos with a simulator and log replay

A new crate (published from the next release, as `anyway phc` uses it), for stage 4 of the
Rust PTP plan: one `Servo` trait, a PI servo meant to behave as linuxptp's
`pi` servo with its defaults (the control for A-B-A comparisons) and a
Kalman servo (the default), with no I/O; the servos and the delay filter
build without `std` or `alloc`. With `std`: a simulator (crystal and TCXO
oscillators from Allan deviation, temperature steps, path delay variation,
asymmetry, loss, path and leader steps, outages, PPS), the figures of the
study (offset RMS, p99, peak, MTIE, TDEV, lock and recovery times,
holdover error against its prediction), and a replay of recorded ptp4l,
ts2phc and phc2sys logs through both servos. The `anyway-servo` tool runs
both; `crates/anyway-ptp-servo/RESULTS.md` has the simulated figures,
checked against the code in CI. Nothing in Anyway Stream uses it yet.

### Added: hardware PTP timestamps (Linux)

On a network card with a PTP hardware clock (Raspberry Pi 5, CM4, CM5
built-in ports; Intel i210, i226), PTP event messages are now stamped by
the card both ways (`SO_TIMESTAMPING`, departures read back from the
socket's error queue), and the stamps brought onto the local clock
through readings of the card's clock (`PTP_SYS_OFFSET_PRECISE` or
`PTP_SYS_OFFSET_EXTENDED`). Everything else runs as before.

- **On by default where possible** (`PtpConfig::hardware_timestamps`,
  `--ptp-hardware-timestamps auto|off|required`): the card must be set up
  to stamp (`cap_net_admin`, or set up already) and `/dev/ptpN` readable;
  otherwise software stamps, as before, and `PtpService::hardware_refusal`
  says why. `required` does not start without them. macOS, iOS and
  Windows keep the software path. A setting another program put on the
  card is only kept or widened, a one-step one never replaced, and the
  card is changed only after every other check passed; a setting that
  cannot be read is never written.
- **Self-healing**: when the card stops stamping, its setting is read and
  set again; if it still does not, `auto` falls back to software stamps
  until it stamps again (`required` reports it failing). Messages from
  other PTP programs on the same machine are timed in software.
- **Known gap:** a follower on the same machine as a clock serving with
  the card's stamps gets Follow_Ups with the card's departure stamps but
  Delay_Resps with software ones, so its offset carries the card's
  latency (a few microseconds). Followers on other machines are not
  affected.
- **Steering the card's clock** (opt-in, `PtpConfig::steer_card_clock`,
  `--ptp-steer-card-clock`): a PI servo holds it to the time followed, and
  the media clock is read from it while it agrees within 10 µs.
- `PtpService::timestamping`, `PtpService::hardware_status`,
  `Timestamping::Hardware`, `net::Received::hardware_ns`, the
  `timestamping` module (capabilities, the choice, the servo interface),
  and `anyway ptp --measure`. Additive. Measured on a Raspberry Pi 5 following a house leader: |offset|
  median 92 ns with the card's stamps against 227 ns in software.

### Changed: PTP management answers the request's port, and NULL SET and COMMAND

- Answers go to the UDP port the request came from (IEEE 1588-2008 D.2,
  2019 C.2), still by unicast to its address, so a manager need not hold
  port 320. They went to port 320 before. A request from port 0, which no
  answer can reach, is counted ignored and takes none of the rate.
- SET and COMMAND of NULL_MANAGEMENT get a RESPONSE and an ACKNOWLEDGE
  with no data, as IEEE 1588 allows all three actions for it and nothing
  changes (2008 and 2019 15.5.3.1.1). They got NOT_SUPPORTED before. Any
  other SET or COMMAND is still refused, and answers to SET and COMMAND
  still go at most once a second.

### Changed: a slave-only clock reports clockClass 255

A clock that only follows (`--no-serve`, `PtpConfig::follow`, every
clock under `--ptp-profile st2059-2`, and any clock whose link is Wi-Fi,
of a kind not known, or absent, as it never serves there) now reports
clockClass 255, the class of a slave-only clock (IEEE 1588-2008 Table 5;
2019 Table 4), in its DEFAULT_DATA_SET, in its PARENT_DATA_SET while it
follows no master, and in `ClockStatus::quality`. It reported its
configured class (248) before. It sends no Announce, as before, so
nothing on the wire changes.

### One base: clock quality shared, Android on the Linux clock, the doctor's leader

From the one-base audit of 2026-12-20 (drifts D5, D6, D7 and D12).

- **`anyway_stream_proto::ptp::quality`** (added). One module for the
  clock quality every Anyway program announces and compares: the
  clockClass, clockAccuracy and offsetScaledLogVariance constants, the
  clockAccuracy table of IEEE 1588-2019 Table 5 with `accuracy_for`,
  `accuracy_bound_ns` and `accuracy_text`, `class_text`,
  `scaled_log_variance`, `offset_scaled` and `offset_scaled_log_variance`
  (7.6.3.3, `no_std`, no floating-point logarithm), a `Quality` struct
  whose order is the comparison of 9.3.4 (`better_than`) with
  `overstates` for the truthful-quality check, and `Announce::quality`.
  Anyway Clock and Anyway Route are to use it in place of their own
  copies.
- **A variance that cannot be stated is 0xFFFF** (fixed).
  `steadiness::offset_scaled_log_variance` gave 0x0000, the best figure,
  for a variance of 0 or less, and 0xFFFE for one too large to be
  represented; both now give 0xFFFF (not computed or too large, 7.6.3.3),
  and a clock whose measured variance is 0 announces 0xFFFF rather than
  the best variance. The encoding is now the shared one above.
- **Android takes the Linux clock path** (fixed). On Android the local
  clock was `std::time::Instant` (`CLOCK_MONOTONIC`, which an NTP daemon
  slews), sleep was not detected, real-time scheduling was not asked
  for and no hardware address was read. Android now reads
  `CLOCK_MONOTONIC_RAW`, detects sleep from `CLOCK_BOOTTIME`, brings
  kernel receive stamps over as on Linux, asks for `SCHED_FIFO` (an
  ordinary app is refused, as an unprivileged Linux program is), and
  reads the hardware address and link kind as on Linux where the system
  lets it. `anyway-stream` now builds for `aarch64-linux-android`; it
  did not (a missing doc on the fallback).
- **`anyway doctor` names the leader Anyway would follow** (fixed). It
  ranked every Announce heard; it now feeds what it hears to a listening
  `Follower` per domain, so a clock must qualify (two Announces within
  four of its intervals) and messages of another majorSdoId or from an
  alternate master are not used, as in the engine. When clocks announce
  but none qualifies in the listen, the `ptp` check warns and says so.

### Changed: SAP sessions are held as long as their sender's interval asks

`discovery::Directory` held a session for 300 s unheard, whatever its
sender's interval. That is ten of the 30 s intervals Anyway Stream and the
AES67 devices seen use. A sender that announces as RFC 2974 section 3.1
says (every 300 s or more, varied by a third) was dropped between two
announcements and found again at the next.

Now each session's interval (`Session::interval_ns`, new) is judged from its
latest 8 gaps between announcements (gaps under 1 s, one announcement
heard twice as a stream sent on two legs announces on both, are not
counted): their lower median, so that lost
announcements or an outage do not lengthen it, and it comes back down when
the sender is heard at its own pace again. It is carried to a new version,
with the gap since the old version was last heard. A session is held for
ten intervals (`Session::expiry_ns`, new), at least 300 s and at most an
hour (`MAX_EXPIRY_NS`, new). The hour is a ceiling, a deliberate departure
from RFC 2974 section 3.2, which makes it a floor (ten intervals or an
hour, whichever is greater): with that floor an AES67 stream whose sender
went without a deletion would stay on offer for an hour. The 256 sessions
most recently gone unheard are remembered by origin and session id for the
hour, so a slow sender is dropped at most once, before its interval is
known, and a 30 s sender back after an outage is held for 300 s again.
Additive: `Session` is `#[non_exhaustive]`.

The announce schedule of a send (with its first packet, then 1, 2, 4, 8 and
16 s later, then every 30 s) is unchanged, and is now pinned by a test
(`tests/sap_schedule.rs`): each gap timed around the calls that announced,
so a loaded machine cannot fail it, and every announcement heard on the
wire where multicast on the test interface is (failing, not skipping, when
`ANYWAY_STREAM_TEST_INTERFACE` is set; left out on GitHub's macOS
runners, which do not deliver it).

### Changed: MSRV raised to 1.95

Every crate needs Rust 1.95 or later, `anyway-dns` and
`anyway-stream-proto` included (was 1.88; `anyway-dns` 1.85).

Dependencies updated with it (#142): aes 0.9.4, if-addrs 0.16
(`anyway-dns`, `anyway-stream`), toml 1 (`anyway-cli`) and windows-sys
0.61 (`anyway-dns`, `anyway-stream`). No code change.

### Changed: CI on pull requests runs a short suite

A pull request's CI runs every job and every required check (the same
names) but leaves out the longest tests: the responder's worst-case
memory, the merge's exhaustive search, the playout's no-allocation sweeps,
a restart at every rate, the card bridge's real-time thread at three
rates, the sound card's ticker soak, the resampler's hardest pairs in a
debug build, the sync-failure run and all but the quick plan of the
bench's loopback tests; the fuzz targets run 10 s each there, not 60 s.
A push to main, a nightly run (new) and a run by hand run the full suite
as before. CI only; no code changes.

## Anyway Stream 0.1.0-beta.6 and the crates released with it (2026-12-20)

### Versions of this release

| Crate | Previous | This release |
|---|---|---|
| `anyway-stream` | 0.1.0-beta.5 | 0.1.0-beta.6 |
| `anyway-stream-audio` | 0.1.0-beta.5 | 0.1.0-beta.6 (builds for iOS; it follows `anyway-stream`) |
| `anyway-stream-proto` | 0.1.0-beta.5 | 0.1.0-beta.6 (additions only: `describe`, `ptp::management`; now `no_std` with `alloc`) |
| `anyway-card-bridge` | 0.1.0-beta.5 | 0.1.0-beta.6 (the musl fix) |
| `anyway-cli` | 0.1.0-beta.5 | 0.1.0-beta.6 |
| `anyway-dns` | 0.1.0-beta.2 | 0.1.0-beta.3 (no API change: interface flags read with `getifaddrs` on iOS as on macOS) |
| `anyway-card-layout` | 0.1.0-alpha.5 | unchanged |
| `anyway-card` | 0.1.0-alpha.6 | unchanged |

Pull requests since 0.1.0-beta.5: #112 (proto without the standard
library), #113 (`anyway receive` of both ST 2022-7 legs), #116 (the
describe server's protocol moved into proto), #117 (musl), #121 (reserved
PTP domains, every `ts-refclk` line, docs), #122 (PTP management GET,
`--aes67-defaults`, the first master qualifies), #123 (PTP controls from
the SMPTE ER 1009 review), #124 (media-level `c=`), #125 (iOS builds).
Repository only, no crate change: #115, #118, #119, #120, #127.

Not tried on hardware for this release: a Dante device reading the
media-level `c=` of a description, and the PTP changes of #122 and #123
against a hardware grandmaster (they were measured on loopback, below).

### The semver report, read

`cargo semver-checks` 0.52.0 against crates.io (`scripts/semver-report.sh`):
no break in `anyway-dns`, `anyway-stream-proto` or `anyway-stream-audio`.
In `anyway-stream` it reports two things:

- **Breaking**, for code that casts it to an integer only:
  `PtpProfile::St2059_2 as u8` is now 2 (was 1), since `Aes67Defaults`
  comes before it. `PtpProfile` is `#[non_exhaustive]` but has no `repr`,
  so its discriminants were never promised; a match on it is unchanged.
- `describe_server::protocol` and its items (`parse_head`, `answer`,
  `refusal`, `HostRule`, `Lookup`, `MAX_HEAD` and the rest) reported as
  removed: not a break. The module is now `pub use
  anyway_stream_proto::describe as protocol`, the same items at the same
  paths (#116), and the tool does not follow a re-export from another
  crate.

### Added: iOS builds (anyway-stream, anyway-stream-audio, anyway-dns)

The library crates now build for `aarch64-apple-ios` and
`aarch64-apple-ios-sim`, for Anyway Route's iPhone core. iOS takes the
macOS path where the system is the same underneath: the local clock is
the uptime clock (`CLOCK_UPTIME_RAW`), received datagrams carry the
kernel's monotonic stamps (`SO_TIMESTAMP_MONOTONIC`), timing threads ask
for the Mach time-constraint policy, sleeps are read from
`CLOCK_MONOTONIC_RAW`, unicast is held to an interface with `IP_BOUND_IF`,
and multicast DNS reads interface flags with `getifaddrs`. Where macOS uses
something iOS does not have (System Configuration's list of hardware
ports, the machine's hardware UUID, `ntp_adjtime`), iOS takes the
portable path: the link kind reads unknown, a PTP clock identity is made
up for the run, and the TAI offset is not announced as valid. Checked in
CI (clippy, every feature) on Linux; linking needs the iOS SDK and is
built on a Mac. In 0.1.0-beta.5 and before, building for iOS failed in
anyway-stream (`SO_TIMESTAMPNS` is Linux's).

### Added: PTP controls from the SMPTE ER 1009 review

Four controls against the PTP threats SMPTE ER 1009:2023 lists. The two
that could stop a real grandmaster being followed are opt-in and off by
default; the best clock still leads. All additive: no field or method
changed.

- **Two worse Announces before a takeover** (ER 1009 5.11). A clock that
  may serve takes the role over from the master it follows when that
  master announces worse than it only at the second worse Announce in a
  row (distinct sequenceIds, no better one between). One stray or forged
  worse Announce changes nothing. A leader lowered at run time
  (`set_priority1`) is now taken over from about one announce interval
  after the change (1.0 s simulated at one Announce a second; about 2 s
  under `--aes67-defaults`), not within 5 ms.
- **Grandmaster allow-list**, off by default (ER 1009 5.2, 5.11).
  `PtpConfig::allowed_grandmasters` and `ClockConfig::allowed_grandmasters`
  (`Option<AllowedGrandmasters>`, a fixed-size list of up to
  `MAX_ALLOWED_GRANDMASTERS` = 64, so both configs stay `Copy`), set at
  run time with `PtpService::set_allowed_grandmasters(Option<Vec<ClockIdentity>>)`
  (fails with `TooManyGrandmasters` past 64) and
  `OrdinaryClock::set_allowed_grandmasters`. An Announce naming an
  unlisted grandmaster is refused: that clock never qualifies, is not
  followed, and does not hold this clock back from serving. This clock's
  own identity always counts as listed. A master followed that names an
  unlisted grandmaster in two Announces in a row, or that a new list
  leaves out, is left. Said by `PtpEvent::GrandmasterRefused`, at most once
  a minute per identity and 8 a minute in all; listed in
  `ClockStatus::refused_grandmasters` (up to 8 heard in the last minute,
  each a `RefusedGrandmaster` with the last Announce, so its priority1 and
  quality).
- **Step guard**, off by default (ER 1009 5.12). `PtpConfig::max_step_ns`
  and `ClockConfig::max_step_ns` (`Option<i64>`, at least 1 ms in effect),
  `PtpService::set_max_step`, and `anyway --ptp-max-step <MS>`. While the
  grandmaster stays the same, a change in its time beyond the limit is held:
  the time given before runs on at the master's rate, `PtpEvent::StepHeld`
  is said once and `ClockStatus::step_held` gives the size, until
  `PtpService::accept_step` (then a `TimeStepped`, as ever), the master's
  time comes back within the limit, the guard is turned off, or the
  grandmaster changes (followed as today).
- **Counters** (ER 1009 5.4 to 5.7), in `ClockStatus`: `delay_reqs_sent`,
  `delay_resps_missing` (no Delay_Resp within 1 s), `master_syncs` and
  `master_announces` (from the master followed), and the intervals that
  master states, `master_sync_log_interval` and
  `master_announce_log_interval`, so a host can compare the rate it gets
  with the rate stated.

`PtpEvent` gains `GrandmasterRefused` and `StepHeld` (it is
`#[non_exhaustive]`). The `anyway` command says both.

### Added: PTP management messages (read-only)

A PTP clock now answers IEEE 1588-2019 clause 15 management messages in
its domain, as AES67 A.2.3 and ST 2059-2 6.3 ask:
- GET of NULL_MANAGEMENT, CLOCK_DESCRIPTION, DEFAULT_DATA_SET,
  CURRENT_DATA_SET, PARENT_DATA_SET, TIME_PROPERTIES_DATA_SET and
  PORT_DATA_SET gets a RESPONSE. CLOCK_DESCRIPTION carries the profile
  identifier (AES67 00-0B-5E-00-01-00, ST 2059-2 68-97-E8-00-01-00).
- Any other GET, and every SET and COMMAND, gets NOT_SUPPORTED, so
  nothing can be changed this way. Refusals of SET and COMMAND go at most
  once a second.
- Answers, errors and ST 2059-2's SM TLV get no answer.
- Answers go by unicast to the asker, never to the group, at most 8 a
  second to one address and 64 a second in all.
- `ClockStatus::management` (`ManagementCounts`) counts what was
  received, answered, refused, ignored and rate-limited.
- `--ptp-management off` (`PtpConfig::answers_management`,
  `ClockConfig::answers_management`) turns answering off.

linuxptp's `pmc` reads them; CI checks this on loopback. In
`anyway-stream-proto`, `ptp::management` has the message, its TLVs and
the data sets' layouts (an addition). A new fuzz target,
`ptp_management`, covers the parser and the responder.

### Added: `--aes67-defaults` and `PtpProfile::Aes67Defaults`

AES67 Annex A's exact default values:
- priority1 128, also when serving by quality;
- an Announce every 2 s;
- a master dropped three of its stated Announce intervals after its
  last, with no 6 s floor;
- domain 0.

The default mode keeps its own values (priority1 250, an Announce every
second, four intervals and at least 6 s). These are now documented as
deliberate departures, with the 9.3.3 "best clock leads" behaviour, in
docs/how-it-works.md. `--priority1` now defaults to 128 under
`--aes67-defaults`. `PtpProfile` is `#[non_exhaustive]`, so adding the
variant breaks no match.

### Changed: the first PTP master qualifies, and the receipt time-out has a random part

In the default AES67 mode, as already under ST 2059-2:
- A master is followed only once it has qualified: two Announces within
  four of its intervals (IEEE 1588-2019 9.3.2.5), the first master too.
- The Announce receipt time-out gains a random part of up to one
  interval (9.2.6.12). A 1 s master is now lost 6 to 7 s after its last
  Announce.

Measured on loopback (three runs):
- a follower locks 2.87 to 2.88 s after it starts (was 1.9 to 2.0 s);
- with the master killed, a follower that may serve takes over 5.47 s
  later (was 5.1 to 5.4 s).

Under `--aes67-defaults`, the follower locks in 4.89 s, and a 2 s master
is lost 5.43 to 5.45 s after the kill.

### Changed: a sent stream's description gives `c=` in the media section too

`anyway-stream-proto`: `StreamInfo::to_sdp` and the other plain
single-stream writers (`write_sdp`, `write_sdp_with`,
`write_sdp_traceable`) now write the `c=` line again right after `m=`,
next to the `a=source-filter` line that was already there, and keep the
session-level `c=`. RFC 8866 5.7 allows both; the media-level one
governs, and it is the form ST 2110-10 8 shows. A reader that looks for
`c=` only in the media section (the AMWA IS-05 test tool does) now finds
it. `write_sdp_secure` is unchanged: a protected stream's
authentication tag covers the one connection that applies to the
section, so its description keeps a single `c=`, at session level.
Descriptions of a stream sent twice (`Duplicates`) already wrote `c=`
per section. What `Sdp::streams` reads back is unchanged. No API change.

### Changed: every `ts-refclk` line of a description is read

`anyway-stream-proto`: `Sdp::streams` used to take a stream's first
`a=ts-refclk` line only. It now reads every line of the media section
(or of the session, when the section has none; RFC 7273 4.8) and sets
`StreamInfo::ref_clock` to the one a receiver can best act on (AES67-2023
8.2): a named grandmaster and its domain, on whichever line it is; else
traceable time; else `local`; else the first line in another form. No
API change.

### Changed: PTP domains 128 to 255 are refused under the AES67 profile too

IEEE 1588-2019 7.1.4 reserves domains 128 to 255. `anyway --domain`
over 127, and a `PtpConfig` asking for one, were refused under
`--ptp-profile st2059-2` only; they are now refused under the default
AES67 profile as well, with the reason (`PtpProfile::allows_domain` is
0 to 127 for both). `PtpService::start` and `PtpService::start_with`
fail with `InvalidInput` for such a domain, and so `anyway receive`
stops, with the reason, on a description whose `ts-refclk` names one.

### Fixed: musl builds

`anyway-stream` (and the card bridge) now compile for musl targets such as
`x86_64-unknown-linux-musl`: the real-time priority calls no longer build
`libc::sched_param` with a struct literal, which has more fields on musl.
CI checks the musl build.

### Added: anyway-stream-proto::describe

The I/O-free requests and answers of the describe server (HTTP and RTSP
`DESCRIBE`, `parse_head`, `answer`, `refusal`, `HostRule`, `Lookup`) moved
from `anyway-stream` to `anyway-stream-proto::describe` (an addition to
proto), so that they build with no standard library. `anyway-stream`
re-exports the module as `describe_server::protocol`: the same items, the
same paths.

### Added: `anyway receive` takes both legs of a stream sent twice (ST 2022-7)

A stream whose description holds an `a=group:DUP` (as `anyway send
--secondary-interface` or `--secondary-dest` writes it) is received on
every leg, two to four, and each packet played from whichever leg brings
it first: a loss on one leg, or one leg's network failing and coming back,
costs nothing while another leg brings the stream within the receiver
class's bound. The first leg comes in on `--interface`, the others on the
new `--secondary-interface` (or on `--interface` too). `--primary-only`
takes the first leg alone, as before, and `--redundancy-class a|b` picks
the class (A, 10 ms, by default; `d` is taken as `a`). It says the legs at
the start, each leg's misses, the packets filled in and whether the stream
is protected in every status line, and each leg's totals at the end. A
sound card played to allows the class's network allowance (20 ms for
Class A, 60 ms for Class B), fixed at the start, so a leg failing never
raises the delay. `anyway discover` lists a stream sent twice once,
naming its other legs. In the library: `Browser::choose_with_description`
and `Browser::description_of` give the description text a stream was
found in. Tested on loopback only, Anyway Stream to Anyway Stream; timed
from the stream's own packets it is not yet seamless when the faster leg
fails (said at the start), and the sound cards still take one leg.

### Changed: anyway-stream-proto builds without the standard library

`anyway-stream-proto` is now `#![no_std]` with `alloc` (as `anyway-dns`
already is): RTP, PCM and AM824, SDP, SAP, the PTP messages, and the RTSP
and `fmtp` parsing build for a target with no `std`, such as
`thumbv7em-none-eabihf`, and CI builds them there. The public API is
unchanged: the address types and the error trait are `core`'s, the same
types the standard library re-exports. There is no `std` feature, since
nothing in the crate needs one. This is groundwork for a microcontroller
device (F41); nothing else about the crate changes (the float rounding the PCM and SDP code used is a private helper with the same result, but a zero is always positive).

## Anyway Stream 0.1.0-beta.5 and the crates released with it (2026-12-19)

### Versions of this release

| Crate | Previous | This release |
|---|---|---|
| `anyway-stream` | 0.1.0-beta.4 | 0.1.0-beta.5 |
| `anyway-stream-audio` | 0.1.0-beta.4 | 0.1.0-beta.5 (no change of its own; it follows `anyway-stream`) |
| `anyway-stream-proto` | 0.1.0-beta.4 | 0.1.0-beta.5 (additions only: the `fmtp` module, SDP writers, `ptp::Rank`) |
| `anyway-card-bridge` | 0.1.0-beta.4 | 0.1.0-beta.5 |
| `anyway-cli` | 0.1.0-beta.4 | 0.1.0-beta.5 |
| `anyway-dns` | 0.1.0-beta.2 | unchanged (`anyway-cli` now depends on it directly) |
| `anyway-card-layout` | 0.1.0-alpha.5 | unchanged |
| `anyway-card` | 0.1.0-alpha.6 | unchanged |

Pull requests since 0.1.0-beta.4: #100 (PTP 2.1 by default), #101 (SMPTE
ST 2110-30), #106 (Windows link kind), #107 (docs moved out of the
README), #108 (SIGTERM and SIGHUP), #109 (SDP over HTTP and RTSP), #110
(priority1 at run time), #111 (a lasting clock identity).

### Tested on hardware: PTP 2.1 by default

Ten-minute runs of this release's code (main at 3a9a596), every PTP
message we sent at 2.1 with controlField 0, on a wired switch:

| Run | Machines | Packets | Lost, late | PTP |
|---|---|---|---|---|
| Receive a Dante unit's AES67 stream, following its grandmaster | Linux (Raspberry Pi 5) | 599,982 in 600 s | 0, 0 | locked 600 s; path delay shown, so the unit answered our 2.1 Delay_Req |
| The same | macOS | 599,985 in 600 s | 0, 0 | the same |
| Send; received by another Anyway machine following our clock (domain 100) | Linux to Linux | 599,971 in 600 s | 0, 0 | sender grandmaster at 2.1 throughout, receiver locked 600 s |
| Send; the same (domain 102) | macOS to Linux | 599,973 in 600 s | 0, 0 | the same; the receiver warned once that PTP jitter stayed above 10 µs for 60 s (the Mac's USB network adapter as grandmaster) |

A Dante unit also followed our clock at 2.1 with controlField 0 (2026-12-19,
on an isolated network): its Dante Syncs named our clock as grandmaster,
as at 2.0. It sent no v2 Delay_Req at either version.

### Added: each stream's description served over HTTP and RTSP, and listed the RAVENNA way

`anyway send --serve-sdp` (off by default) serves the stream's SDP on
`--sdp-port` (8554) of the `--interface` address: HTTP `GET`/`HEAD` of
`/sdp/<session id>.sdp` and `/by-name/<name>`, RTSP `DESCRIBE` and
`OPTIONS` on the same port. It lists the stream over multicast DNS as an
`_rtsp._tcp` service of subtype `_ravenna_session`. Loopback, the
interface's subnet and `--sdp-allow` prefixes only; bounded connections,
request heads and time. This is ST 2110-10 clause 8.1's "management API"
for SDP. Library (`anyway-stream`, additions only): the module
`describe_server` (`Catalogue`, `Described`, `DescribeServer`,
`advertise`, and the I/O-free `protocol`). A fuzz target,
`describe_request`. `anyway-cli` now depends on `anyway-dns` directly (the
version already in the build).

### Fixed: every serving clock has a lasting identity

A clock that serves takes its identity from the network card's hardware
address in every mode (by quality, when alone, by preference), the same on
each run, and `--clock-id` still overrides. Before, only a clock serving by
preference did; the default (by quality) made one up for each run, so a
pinned grandmaster would have looked like a new clock to Dante and other
gear at every restart. On Windows the card's address was not read at all
(every clock there had a made-up identity, even on a wired Intel or Realtek
card); it is now, from `GetAdaptersAddresses`. Two programs on one machine
and card never share an identity: the first holds a lock on a small file in
the temporary directory and takes the card's own identity, the next takes
the next lasting identity made from the same card (FF-FD, FF-FC, ... in
place of FF-FE; up to 16). A clock that only follows, and one with no card
address to use, still takes one made up for its run (the second says so).

### Added: priority1 changed at run time (clock pinning)

`PtpService::set_priority1` and `OrdinaryClock::set_priority1` change the
priority1 a clock announces while it runs, without restarting PTP: for a
host that pins a clock to lead (or to stand behind the one that does), as
Anyway Route's clock roles will. A serving clock sends an Announce with the
new value at its next pass (every 2 ms), not at the next interval; a
follower the change makes better than its master takes the role over
carrying the master's time on (`Serving { carried_on: true }`), so nothing
steps; a clock lowered behind another yields to it once that one
qualifies. A better clock that was following it hears the worse Announce
and takes the role over carrying the time on: at once if locked, else once
locked, following on meanwhile (simulated: within 5 ms, or 830 ms when not
yet locked; both serve the same time for 1.0 s; nothing steps). A clock
that announces worse than it did is also forgotten as one that holds a
clock back from serving. Refused, with the reason, by `PtpService` for a
clock that only follows; `OrdinaryClock::set_priority1` does nothing to
one. `PtpService::advertised` gives the new value at once,
`PtpEvent::Priority1Changed` says it, and `OrdinaryClock::priority1`
reads it. `PtpEvent` gains that variant (it is `#[non_exhaustive]`).
`anyway-stream-proto` adds `ptp::Rank`, the type `Announce::rank`
returns (the same tuple, now named).

### Fixed: `anyway` stops on SIGTERM, SIGHUP and (Windows) console close

`anyway` ignored SIGTERM, so a supervisor (systemd, launchd) that stopped a
`send` left its SAP announcement to expire on its own. SIGTERM and SIGHUP
on Linux and macOS now stop the command the way Ctrl-C does (Ctrl-Break on
Windows already did; closing the console is asked for the same stop, but
Windows ends the process a few seconds after it, so it is best effort): the SAP announcement is withdrawn (a
deletion packet), the groups are left and the exit status is 0. The
`termination` feature of the `ctrlc` crate the command already used.

### Changed: PTP 2.1 is sent everywhere by default

What other equipment sees (**Breaking** on the wire for every PTP clock
at its defaults: at 2.1 controlField is now 0, in every command and API,
`ptp`, `receive`, `send`, `card`, `PtpService::start_with`,
`PtpService::start`, `PtpConfig`, `ClockConfig` and the card bridge; and
`card`, the card bridge and `PtpService::start` now send 2.1, not 2.0):
every PTP clock in this workspace now sends PTP version 2.1 (IEEE 1588-2019,
minorVersionPTP 1, header octet 1 0x12) unless told to send 2.0. `ptp`,
`receive`, `send` and `PtpService::start_with` already did; `card`, the
card bridge and `PtpService::start` (from `PtpOptions`) sent 2.0 and now
send 2.1 too. Receiving is unchanged: any minor version of PTP 2 is
accepted (IEEE 1588-2019 19.2) and any other versionPTP dropped, and the
best master clock algorithm compares the data sets alone, so the better
clock leads whatever its version.

Every message and field sent was checked against IEEE 1588-2019 13.3 to
13.8 (header, suffix and the five message bodies): one changes. At 2.1,
controlField (header octet 32) is now 0 in every message (13.3.2.13: the
2008 values are kept only for the version 1 hardware option of C.4.2,
which is not offered; 1588-2019 receivers ignore it, older gear might
not, and the planned checks below cover that only in part); at 2.0 it
keeps the 2008 values (0 Sync, 1 Delay_Req, 2 Follow_Up, 3 Delay_Resp,
5 Announce). Unchanged and as 2019 asks: majorSdoId and
minorSdoId 0, messageTypeSpecific 0, the reserved Announce octet 0,
Announce correctionField 0, Delay_Req logMessageInterval 0x7F, flag bits
not in use FALSE (octet 0 bit 7, the 2008 security bit; the
profile-specific bits; alternateMasterFlag; synchronizationUncertain,
new in 2019 and optional, not implemented). No TLV is sent.

Tried against hardware: a 2008-only device has followed our 2.1
messages with the 2008 controlField values (see 0.1.0-beta.2), and with
controlField 0 it has both answered our Delay_Req (it leads) and followed
our Sync, Follow_Up and Announce (we lead): see "Tested on hardware"
above.

To send 2.0, for older gear that drops 2.1: `--ptp-minor-version 0`, or
`ptp_minor_version = 0` in `PtpConfig`, `PtpOptions`, `BridgeConfig` or
`ClockConfig`.

- **`anyway` command**: `card` takes `--ptp-minor-version 0|1` (default
  1) as `ptp`, `receive` and `send` do (it refused 1). Every command that
  runs PTP says which version it sends as it starts (`PTP: sends version
  2.1 (IEEE 1588-2019); ...` or `PTP: sends version 2.0 (IEEE 1588-2008),
  as --ptp-minor-version 0 asks; ...`), and the grandmaster line ends with
  it: `PTP grandmaster (this machine) <id> (v2.1)` (was: no version).
- **`anyway-stream`** (additions, and changes of behaviour):
  `PtpOptions::ptp_minor_version` (default 1) and
  `ClockStatus::ptp_minor_version` (the version this clock sends).
  **Changed behaviour:** `PtpService::start` writes 2.1 by default (was
  2.0); at minor version 1 `OrdinaryClock` writes controlField 0 (was the
  2008 values).
- **`anyway-card-bridge`** (addition, and a change of behaviour):
  `BridgeConfig::ptp_minor_version` (default 1); the card's clock writes
  2.1 by default (was 2.0).
- `anyway-stream-proto` is unchanged: `ptp::write` still writes 2008
  headers, which the clock rewrites as above.
- Tests: mixed 2.0 and 2.1 networks in the library's simulation, with
  Anyway clocks sending 2.0 and 2.1 (not third-party 2008 parsers): the
  election and the take-over do not depend on the version (two
  computers serving by quality and a follower, in every mix of versions:
  the lower identity leads, the other takes over when it goes, carrying
  the time on, and each sends at its own version; a better clock of
  either version joining a network of the other takes the lead), and the
  fields of every message type at each version.

### Added: SMPTE ST 2110-30 descriptions

- **Traceable time is said** (ST 2110-10 clause 8.2). A stream timed by
  a grandmaster whose Announce says its time is traceable (PTP
  timescale, timeTraceable, clockAccuracy 250 ns or better) now has a
  second line, `a=ts-refclk:ptp=IEEE1588-2008:traceable`, after the one
  naming its grandmaster and domain (kept, as AES67-2018 clause 8.2
  requires), dropped once that ends: each change is a new version of the
  description, announced at once. With an AES67 device or a computer as
  grandmaster nothing changes (they do not say traceable).
  `send --name-grandmaster` (`SendConfig::name_grandmaster`) leaves the
  second line out, for receivers that take only one. Tested on loopback
  with this program's own clock announcing traceable time (a test hook);
  no real traceable grandmaster has been tried.
- **Channel order, timestamp mode** (ST 2110-30 clause 6.2.2, ST 2110-10
  clause 8.7): `send --channel-order 51,ST` declares how the channels
  group, in an `a=fmtp` line in the `SMPTE2110` convention, and
  `send --timestamp-mode` says `TSMODE=NEW` and `TSDELAY` (the packet
  time, and with `--input` the capture delay too; refused with `--card`). Neither is written by default, so the description is as before.
- **`anyway-stream-proto`** (additions only): the module `fmtp`
  (`FormatParameters`, `ChannelOrder`, `ChannelGroup`,
  `ChannelOrderError`, `TimestampMode`, `MAX_GROUPS`, `SMPTE2110`),
  `StreamInfo::write_sdp_with`, `Duplicates::write_sdp_with`,
  `StreamInfo::write_sdp_traceable`, `Duplicates::write_sdp_traceable`
  and `Sdp::format_parameters`. A receiver reading a description without the
  line gets what ST 2110 says: every channel Undefined, timestamps `NEW`,
  datagrams up to 1,460 octets. **Changed behaviour:** the 2017 form
  `a=ts-refclk:ptp=traceable` is now read as traceable time (ST 2110-10
  clause 8.2, note 2), not as another clock.
- **`anyway-stream`** (additions): `SendConfig::format_parameters`,
  `SendConfig::name_grandmaster`, `SendSession::format_parameters`,
  `SendError::ChannelOrder`, `GrandmasterQuality::signals_traceable`,
  `capture::delay_frames`.
- Tests: every combination of rate, packet time and channel count of ST
  2110-30 Table 3 (108) sent and received bit for bit, none lost, on
  loopback; the corners of each level PTP-timed under the ST 2059-2
  follower profile in domain 127 (two processes on loopback); a live
  two-leg sender's description following a grandmaster's traceable time
  as it starts and stops (two processes on loopback); packets up to 20
  packet times out of place at 125 µs all placed (AES67 clause 7.5), by
  a receiver timed from the stream.

## Anyway Stream 0.1.0-beta.4 and the crates released with it (2026-12-19)

### Versions of this release

| Crate | Previous | This release |
|---|---|---|
| `anyway-stream` | 0.1.0-beta.3 | 0.1.0-beta.4 |
| `anyway-stream-audio` | 0.1.0-beta.3 | 0.1.0-beta.4 |
| `anyway-stream-proto` | 0.1.0-beta.3 | 0.1.0-beta.4 (additions-only line kept; the change is `Debug` output, below) |
| `anyway-card-bridge` | 0.1.0-beta.3 | 0.1.0-beta.4 |
| `anyway-cli` | 0.1.0-beta.3 | 0.1.0-beta.4 |
| `anyway-dns` | 0.1.0-beta.2 | unchanged (one condition rewritten for a newer clippy, same behaviour) |
| `anyway-card-layout` | 0.1.0-alpha.5 | unchanged |
| `anyway-card` | 0.1.0-alpha.6 | unchanged |

### Added: `anyway doctor` (`anyway-cli`)

A new subcommand that checks this computer and its network for the usual
audio-over-IP problems and prints a plain report, one line per check
(OK, WARN, FAIL, or SKIP when it cannot be checked here), each with a
fix: wired or Wi-Fi, link speed, duplex and MTU, Energy-Efficient
Ethernet; a multicast test group joined and its packets heard back (and
another machine running `doctor` heard); an IGMP querier (needs root);
the PTP clocks heard on every domain, the leader, duplicate clock
identities, PTP 2.0 or 2.1, the leader's time and UTC offset; whether
DSCP marks arrive; the time service; the SAP and RAVENNA sessions and
the problems in their descriptions; the ports in use; the firewall's
settings where they can be read without root; the Linux `setcap` step;
real-time scheduling. Every check is always listed, a check not made on
this system as SKIP. `--long` listens 130 s instead of 5, `--json`
prints one JSON object (with a `schema_version`, 1). Exit status 0, 3 with a warning, 4 with a
failure. It sends no PTP and changes no setting; it joins one test group
and sends a small packet a second to it, and asks for RAVENNA sessions as
`discover` does. What each check can see on Linux, macOS and Windows is
in [docs/COMMAND.md](docs/COMMAND.md#anyway-doctor). `anyway-cli` now
depends on `libc` and `socket2` on Unix (both already in the tree).

### Added (release tooling; no crate changes)

These change no published crate. They were merged after the 0.1.0-beta.4
release commit (#99) and before the publish, and their first run is the
`v0.1.0-beta.4` tag: that release page is the first with binaries.

- Prebuilt `anyway` commands: a release workflow
  (`.github/workflows/release.yml`) run by a pushed `v<version>` tag builds
  the command for Linux x86-64 and arm64, macOS on Apple silicon and
  Windows x86-64 (not supported yet), packs each with the licence and the
  third-party notices (`scripts/third-party-notices.py`), writes
  `SHA256SUMS`, and creates the tag's GitHub release, a pre-release for a
  pre-release version. Run by hand it is a dry run that makes no release.
  The macOS binary is not signed with a Developer ID or notarized yet.
- `scripts/install.sh` (Linux and macOS): downloads the archive for the
  machine from the newest or a given release, checks it against
  `SHA256SUMS`, and installs `anyway` into `~/.local/bin` or a given
  prefix. It never runs `sudo`; on Linux it prints the `setcap` line the
  command needs. README "Install" (now docs/install.md) and docs/RELEASING.md "Binaries" describe
  both.

### Added: PTP, this machine's steadiness

A computer following a better clock (one ahead of it on priority1,
clockClass or clockAccuracy: a device at 249, a GPS-locked grandmaster,
or a computer told to serve at a lower priority1) now measures how steady
its own clock is against it, as IEEE 1588-2019 7.6.3.2's PTP variance at
τ = 1 s over the last two minutes, and once half a minute is measured
announces it as offsetScaledLogVariance (7.6.3.3: scaled log2, rounded
up, with the 2^7 hysteresis). What is measured is the receive path, every
Sync taken while locked counted, outliers too; what is stated is twice
that (the unseen path from a departure's software stamp to the wire is
taken as no quieter than the measured inbound one) plus the error of its
own departure stamps from the length of each send call. τ = 1 s is this
library's choice (AES67 sets none), so the values are not comparable
with other vendors' clocks. Until then,
and when it has only followed peers, it announces 0xFFFF (not computed)
as before. It keeps the value for the rest of the run, while serving
too, so that among computers at priority1 250 the steadier one, as
measured against the same better clock, leads once that clock goes. A
measurement against a peer is not announced: it says as much about the
peer. clockAccuracy stays 0xFE: no timestamps here are taken on the
network card, so no bound on the error can be justified. Simulated in
the library's tests (two computers, one with noisier arrivals: the
steadier leads when the better clock goes, they never swap, and nothing
steps), not measured on the bench.

- **`anyway-stream`** (additions, and one change of behaviour):
  `steadiness` (the estimator and
  the representation); `ordinary_clock::Steadiness`, and in `ClockStatus`
  the fields `quality` (as announced now), `steadiness` and `offset_ns`;
  `OrdinaryClock::quality`, `OrdinaryClock::set_utc_offset_valid`;
  `follower::Follower::variance_s2` and `last_offset_ns`;
  `ptp_service::ClockProperty`, `Timestamping` and
  `PtpService::clock_property()`, what a Route engine reports as its
  clock property (role, leader, offset, path delay, jitter, steadiness,
  timestamping, advertised). **Changed behaviour:**
  `PtpService::advertised()` now gives the
  variance as announced at the time asked (was: fixed at start).

### Changed: PTP, the best clock leads

What other equipment sees: by default an Anyway clock now serves whenever
it is the best clock on the network by the best master clock algorithm
(IEEE 1588-2019 9.3), not only when it hears no master. It announces
priority1 250 and priority2 128 (was 255 and 255) and its true quality, as
before: clockClass 248 (no outside time reference), clockAccuracy unknown
(0xFE), offsetScaledLogVariance not computed (0xFFFF), timeSource internal
oscillator. A computer's software-timestamped, free-running clock is not
more accurate than a device's hardware clock, so it announces priority1
250. priority1 is compared first: any clock announcing 249 or less leads
it (a hardware audio device announcing 249; a disciplined
grandmaster left at the default 128, such as a GPS-locked appliance,
leads both), and it leads any clock announcing 251 to 255 (a clock of
last resort, 255, as in older Anyway Route engines). At 250 the quality
decides, then priority2, then the identity: a device at 250 with a
better quality or priority2 leads, one stating no better quality
follows; a device announcing 251 or more is led by a computer. Simulated
in the library's tests, not
measured beside a hardware device.
Serving stays refused on Wi-Fi and on a link not known to be wired.

A clock serving by quality or as a last resort (priority1 250 or more)
that joins a network already served by a worse clock (a computer with a
higher identity, a clock of last resort) now first follows that clock
until locked, then takes over carrying the time it followed on, so the old master and everything following it keep the
same time and nothing steps (was: it served its own time once its 6 s
listen ended, and the network stepped to it). A clock serving by
preference (`--grandmaster`, a lower priority1) still brings its own
time. Simulated in the library's tests.

- **`anyway` command** (**Breaking** for scripts that relied on the old
  defaults): `ptp`, `receive` and `send` serve by quality by default
  (were: a clock of last resort at 255/255). `card` now does too (was:
  follow only unless `--grandmaster`), and takes `--no-serve` (was
  refused). `--priority1` defaults to 250 (was 254). Status words: `(following;
  serves if it becomes the best clock)` and `(serves if no better clock is
  heard)` (were `serves if the master goes` and `serves if no master is
  heard`).
- **`card` and `--grandmaster` on Wi-Fi**: `card` now starts its clock
  through `PtpService::start_with`, so `card --grandmaster` on Wi-Fi or on
  a link not known to be wired follows instead of serving, as the other
  commands always have; and its clock announces the UTC offset as valid
  only when the system clock is kept by a time service (was: always). It
  still writes PTP 2.0.
- **`anyway-stream`** (additions, and one change of behaviour):
  `ptp_service::Serve::ByQuality`
  and `PtpConfig::serve_by_quality(domain)`, what a host should normally
  use; `ordinary_clock::ClockConfig::by_quality`, `COMPUTER_PRIORITY1`
  (250), `DEFAULT_PRIORITY` (128), `ClockQuality` (`free_running()`, re-exported from
  `ptp_service`) and the field `ClockConfig::quality`, which the Announce
  now states; `ptp_service::Advertised` and `PtpService::advertised()`,
  what the clock announces when it serves. `PtpConfig::serve_if_alone`
  and `ClockConfig::last_resort` keep their priorities (255/255).
  **Changed behaviour:** a clock run so (or by quality) now joins by
  following a worse clock already serving and carrying its time on, as
  above (was: it served its own time when its listen ended).
- **`anyway-card-bridge`** (**Breaking** on the wire for a library user
  who upgrades with no code change): `BridgeConfig::serve_by_quality`, on by
  default: under a PTP policy with no grandmaster priority the card's
  clock serves by quality (was: followed only); off, it follows only. The
  bridge's PTP service is now started with `PtpService::start_with`.

### Added

- `Output::paced` and `Input::paced` (`anyway-stream-audio`): whether the
  device is found to have no clock of its own and is held to its rate (see
  "Fixed" below).

### Fixed

- **A sound device with no clock is held to its rate** (`anyway-stream-audio`).
  ALSA's `null` device, and any device like it, runs its callbacks as fast as
  the machine does: measured on Linux, a `null` output took 341 000 frames a
  second at a nominal 48 kHz. A stream played to it resynced every few blocks
  (hundreds a second, with every packet received), and a capture from it
  jumped on every block. `Output`, `Input` and `start_capture` now measure
  each device's rate over half-second windows, from half a second after its
  first callback. A window is fast past 1.5 times the rate plus 0.75 s of
  frames (one buffer of slack), and three fast windows running mean the
  device has no clock: from then on each of its callbacks waits until the
  local clock reaches its block's time (at most 100 ms a wait), a device
  more than one block plus 20 ms behind is retimed from now with no burst (less is
  caught up, so jitter on small blocks loses no time), and a paced capture
  block is stamped with its first frame's time (cpal's stamp for `null` was
  one block late, 10.7 to 11.4 ms measured). It is found in about two
  seconds, and resyncs only then. A device that runs under three times its
  rate is not found.
  - A card is not paced: a card whose buffer is up to 0.75 s never has a fast
    window, since a refill cannot exceed the buffer, and one with a longer
    buffer would need a refill in each of three windows running. Tests cover
    a card 200 ppm off for an hour, a 0.5 s buffer refilled by an xrun every
    3 s (none of its windows fast), a 0.95 s refill every 1.5 s, a 1.2 s
    buffer's refill (one fast window, not paced), and devices just under and
    just over the threshold.
  - Should a card be paced even so, it is let go once none of its callbacks
    has needed to wait more than half its block for two seconds. Not
    measured on any card.

- `anyway-stream-proto`, `anyway-stream`: the `Debug` output of `Attribute`
  (so of `Sdp`), `SapPacket`, `rtsp::Response` and the sessions the library
  discovers redacts `a=crypto` inline keys, so a log line
  cannot carry a stream's key. (CodeQL triage, #90.)
- `anyway-bench` and the Mac plug-in: two raw-pointer reads tightened, and
  the loopback mask check is skipped where loopback is down. (#90.)
- Fuzz target `am824_reader`: its release (ii) check counted 576 frames
  from any change of a signal's published state, so an unconfirmed ST 337
  match (a flag, not evidence) made a correct release look early. It now
  counts from the start of the data mute or a confirmed match. The reader
  is unchanged; a unit test and the crash input (corpus
  `fallback_after_unconfirmed_st337`) pin its behaviour. (#94.)

### Removed

- The `legacy/` pointer crates and their CI checks and scripts. The old
  `paradiso-*` crate names were retired and removed from crates.io, so
  nothing re-exports the new crates under them.

### Changed

- CI: the MSRV and semver jobs are renamed to the new crate names, and the
  semver transition map is dropped. (#92.)

## Anyway Stream 0.1.0-beta.3 and the crates released with it (2026-12-18)

### Renamed

| Old | New |
|---|---|
| `paradiso` | `anyway-stream` (lib `anyway_stream`) |
| `paradiso-proto` | `anyway-stream-proto` (`anyway_stream_proto`), still frozen |
| `paradiso-dns` | `anyway-dns` (`anyway_dns`), still frozen |
| `paradiso-audio` | `anyway-stream-audio` (`anyway_stream_audio`) |
| `paradiso-card-bridge` | `anyway-card-bridge` (`anyway_card_bridge`) |
| `paradiso-card-layout` | `anyway-card-layout` (`anyway_card_layout`) |
| `paradiso-card` | `anyway-card` (`anyway_card`) |
| `paradiso-card-plugin` (not published) | `anyway-card-plugin` |
| `paradiso-card-tool` (not published), command `paradiso-card` | `anyway-card-tool`, command `anyway-card` |
| `paradiso-cli`, command `paradiso` | `anyway-cli`, command `anyway` |
| `paradiso-bench`, `paradiso-wincapture`, `paradiso-fuzz` (not published) | `anyway-bench`, `anyway-wincapture`, `anyway-stream-fuzz` |
| repository `TheChaseFiore/paradiso` | `Anyway-Audio/anyway-stream` (after the transfer) |

### Versions of this release (the first under the `anyway-*` names)

None of the `anyway-*` names is on crates.io yet; this is their first
publish, and it is the next release after the old crates' last versions,
not a re-publish of them. Each crate that differs from its old published
version takes a new number:

| Crate | Continues | Old latest | This release |
|---|---|---|---|
| `anyway-stream-proto` | `paradiso-proto` | 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-stream` | `paradiso` | 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-stream-audio` | `paradiso-audio` | 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-card-bridge` | `paradiso-card-bridge` | 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-cli` | `paradiso-cli` | 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-dns` | `paradiso-dns` | 0.1.0-beta.1 | 0.1.0-beta.2 |
| `anyway-card-layout` | `paradiso-card-layout` | 0.1.0-alpha.4 | 0.1.0-alpha.5 |
| `anyway-card` | `paradiso-card` | 0.1.0-alpha.5 | 0.1.0-alpha.6 |

`anyway-stream-proto` and `anyway-dns` continue `paradiso-proto` and
`paradiso-dns`. Their frozen API (beta.1 and beta.2) is kept: nothing
was removed or changed in signature, and what the new versions hold on top
is additions only (all on `#[non_exhaustive]` types where they extend an
enum or struct). Beyond the crate names, they differ from the old crates in:

- **Licence:** AGPL-3.0-or-later (the old crates were MPL-2.0), in every
  crate of this release.
- **`anyway-stream-proto` additions** (not in `paradiso-proto` 0.1.0-beta.2):
  module `am824` (`Subframe`); `pcm::F32_NAME` (`x.anyway-F32`),
  `pcm::F32_NAME_LEGACY` (`x.paradiso-F32`, still read), `pcm::Decoded`,
  `pcm::Encoded`, `pcm::decode_f32_counted`, `pcm::encode_f32_counted`;
  `Encoding::L20`, `Encoding::F32` and `Encoding::Am824` with the methods
  `bits_per_sample`, `default_payload_type`, `is_aes67`, `is_extension`,
  `payload_bytes` and `whole_frames`; `sdp::Limit::Encoding` and
  `sdp::LeftOut::encoding`.
- **One released value changed:** `sdp::SDP_AUTH_ATTRIBUTE` (see below).
- **`anyway-dns`:** its public API is identical to `paradiso-dns`
  0.1.0-beta.1 apart from the name; it also carries unreleased Windows
  driver work (`IP_PKTINFO` through `WSARecvMsg`, `cfg(windows)`, a new
  Windows-only dependency), hence beta.2.
- **Everything else** (`anyway-stream`, `anyway-stream-audio`,
  `anyway-card-bridge`, `anyway-cli`): the changes listed in this section and
  in the README's "Changes" (now "The long form" at the end of this file), since 0.1.0-beta.2 of the old crates.

The old crates were retired and removed from crates.io; they get no last release.

### Changed (the rename: what other equipment or installed copies can see)

Each of these changes a string or a default that was visible outside the
source. "Still read" means the old form is accepted, so nothing breaks for
a tester who has not updated the other end.

- **SDP encoding name of 32-bit float** (`anyway-stream-proto`, new in this
  release, an addition): `F32_NAME` is `x.anyway-F32`. The F32 name was
  never released under the old crate (`paradiso-proto` 0.1.0-beta.2 has no
  `F32_NAME`), so nothing changed value. `Encoding::from_name` also reads
  the pre-rename name `x.paradiso-F32`, in any case (new const
  `F32_NAME_LEGACY`, also an addition); only the new one is written. A
  receiver of an earlier beta refuses a stream from this version's sender
  that uses F32 (other makers already refuse it).
- **SDP authentication attribute** (feature `srtp`, not reachable by default):
  `a=x-paradiso-sdp-auth` is now `a=x-anyway-sdp-auth`; `SDP_AUTH_ATTRIBUTE`
  (`"x-paradiso-sdp-auth"` to `"x-anyway-sdp-auth"`) is the one released
  value that changed. Not read under the old name: nothing shipped uses it. The key
  file's first line is `anyway-key 1`, was `paradiso-key 1`, likewise.
- **Kept on purpose:** the HKDF label `paradiso sdp-auth 1` (changing it would
  derive different keys for no gain) and the PTP clock identity label
  `paradiso clock identity 1` (changing it would change every Mac's PTP clock
  identity once).
- **Default stream names** (SAP/SDP `s=`, as other makers' controllers show
  them): `anyway send` is `Anyway` (was `Paradiso`), `--name` for the tone is
  `Anyway tone` (was `Paradiso tone`), `anyway receive --card` is `Anyway in`
  (was `Paradiso in`). Anything that subscribes by the old default name must
  say it. Bench streams are `anyway-bench A <id>` and `B`.
- **The command** is `anyway` (was `paradiso`); `anyway NAME ...` runs
  `anyway-NAME ...` from PATH (`anyway route`, `anyway control`). The bench
  report file is `anyway-bench-report.txt` (was `paradiso-bench-report.txt`).
- **PipeWire card names** (Linux): the card is "Anyway Card" (was "Paradiso
  bridge"), its streams `anyway-card` (was `paradiso-bridge`), the `send
  --card` node `anyway` (was `paradiso`). WirePlumber rules, `pw-link`
  scripts and saved DAW connections that name the old nodes stop matching.
  The shared-graph survey recognises this process's nodes by process id, not
  name, so it treats another program's card under either name alike.
- **macOS Anyway Card** (installed Macs; see `macos-driver/docs/sound-card.md`):
  bundle `Anyway.driver` (was `Paradiso.driver`), identifier `audio.anyway.card`
  (was `audio.paradiso.card`), factory `AnywayCard_Create`, device "Anyway
  Card" by "Anyway Audio", channels "Anyway Card 1" to "Anyway Card 64", model
  UID `AnywayCard_Model`, shared memory `/anyway-card` and layout version 2
  (was `/paradiso-card`, 1). **The device UID `ParadisoCard_UID` is kept** for
  one release so that default devices, aggregates and per-app choices survive.
  `install.sh` removes an installed `Paradiso.driver` (otherwise Core Audio
  shows two cards) and `uninstall.sh` removes both; a program of the first
  generation looks for `/paradiso-card`, so it reports the card as not
  installed (installing the matching `anyway` fixes it); layout 2 guards
  against a mismatched region. The install script's test-seam
  variables are `ANYWAY_CARD_TEST_*`.
- **Windows Anyway Card** (stage 1, never installed anywhere): hardware ID
  `Root\AnywayCard`, service and driver file `AnywayCard`, endpoint circuits
  `AnywayRender` and `AnywayCapture`, names "Anyway Card" by "Anyway Audio",
  C prefix `Anyway` and macros `ANYWAY_*`. `anyway-wincapture` filters on
  "Anyway Card".
- **Environment variables:** every `PARADISO_*` is now `ANYWAY_STREAM_*`
  (`ANYWAY_STREAM_TEST_INTERFACE`, `ANYWAY_STREAM_PTP_TESTS`,
  `ANYWAY_STREAM_MDNS_TESTS`, `ANYWAY_STREAM_PRIVACY_DENYLIST`, ...). The old
  name is still read, with a note on stderr, for one release, by the
  privacy-scan and by the tests that read one; the macOS installer's test
  hooks are `ANYWAY_CARD_TEST_*` and have no fallback (they exist only for
  `macos-driver/tests/install_sandbox.sh`).
- **CI:** the two required job names, "MSRV, Linux (1.88; paradiso-dns 1.85)"
  and "Semver (blocking for paradiso-proto and paradiso-dns from beta)", are
  unchanged on purpose: the owner renames them with the ruleset, last.
  `scripts/semver-report.sh` takes the baseline of a crate that is not yet on
  crates.io under its new name from the old crate, renamed, and reports (does
  not block) while it does.
- **CI (after the first release under the new names):** the two jobs are
  renamed to "MSRV, Linux (1.88; anyway-dns 1.85)" and "Semver (blocking for
  anyway-stream-proto and anyway-dns from beta)" (the ruleset's required
  checks are updated with them), and the semver transition map is removed:
  `scripts/semver-report.sh` asks crates.io for the new names directly.

### Changed (licence)

- **From this release on, Paradiso is licensed under AGPL-3.0-or-later**
  (the GNU Affero General Public License, version 3 or later), not MPL-2.0:
  every crate of this repository (`paradiso`, `paradiso-audio`,
  `paradiso-proto`, `paradiso-dns`, `paradiso-card-bridge`, `paradiso-cli`,
  and the Mac card's `paradiso-card` and `paradiso-card-layout`). Versions
  already published keep the licence they were published under (MPL-2.0
  from 0.1.0-alpha.3 to 0.1.0-beta.2); nothing changes for them. What the
  AGPL asks of someone who ships Paradiso or serves a changed version over
  a network: the README's "Licence" (now docs/licensing.md). Commercial licences, under conditions
  that keep AES70 control open: `COMMERCIAL.md`. New: `CLA.md` (a
  contributor licence agreement, signed by adding a GitHub login to
  `CLA-SIGNATURES`, checked by a new CI job, "CLA signatures"),
  `TRADEMARKS.md` (what "Paradiso compatible" requires). Every source file's
  header is now `SPDX-License-Identifier: AGPL-3.0-or-later` and a copyright
  line; `scripts/check-mpl-notice.sh` is now `scripts/check-licence-notice.sh`.

Sound cards at the stream's own rate (F-1). Rates other than 48 kHz are
tested on loopback, and with PipeWire 1.6.12 on one machine, only. The
`pipewire` build feature now needs PipeWire 0.3.50 or later (its development
headers); the build says so plainly when pkg-config finds an older one.

Batch 1 of the encodings work (L20 and 32-bit float): see
`paradiso-proto`'s `pcm` for the wire formats.

Batch 2 of the encodings work: SMPTE ST 2110-31 (AM824, AES3), sent and
received, each AES3 signal muted unless its channel status says PCM.

**Breaking**, `paradiso-card-bridge` (on the sound cards' alpha track):
`Silence::Rate` gains `card`, the rate the card runs at, and the
test-support constructor `Silence::rate` takes it.

**Breaking**, `paradiso` (beta, not frozen until the 1.0 release
candidate), and through it `paradiso-audio`'s callers:
`resample::TAPS` changed value, from 64 to 96. It is the resampler's
reach and `SincKernel::interpolate`'s slice contract: the caller passes
`TAPS` interleaved frames (fewer now panic, whatever the kernel), read
from frame `TAPS / 2 - 1`, now 47 (was 31). Code that sizes a buffer or a
margin by `TAPS` follows by recompiling; code that wrote 64, 32 or 31 for
it does not. See "Fixed: the 44.1 kHz top octave" below.

### Fixed: safety, what reaches a sound card

- **On a 24-bit integer sound card, any sample outside -1.0 to just under
  +1.0 wrapped, and its sign could flip.** `paradiso-audio` converted
  floats to a card's integers with `cpal`'s conversion (`dasp_sample`
  0.11), which has no range check for 24 bits: the card keeps the low 24
  bits of the scaled value. A sample at exactly +1.0 became -8388608, a
  full-scale click of the wrong polarity; 1.5 became -4194304. Below -1.0
  it mirrored: -1 - 2^-23 became +8388607 (full scale, wrong polarity) and
  -1.5 became +4194304. Further out the result depended on the value
  (2.5 played as +4194304; +infinity or anything from 256 up as -1). That
  is loud, and harmful to speakers. Samples at or past full scale do reach
  the card: feeds sharing an output add up, and (from reading the code,
  not measured) the resampler's 64-tap sum can overshoot on a full-scale
  signal. 16- and 32-bit cards saturated instead (no wrap), but +infinity
  and -infinity played as full scale there.
- Now every card output passes through a guard first, on by default:
  samples that are not numbers (NaN, infinities) become silence and are
  counted; samples beyond the card's full scale are clamped to it and
  counted, the largest positive value being the format's own
  ((2^23 - 1)/2^23 for 24 bits, 32767/32768 for 16, the largest `f32`
  below 1.0 for 32), so the conversion can no longer overflow; subnormals
  become zero. The guard takes no lock and asks for no memory in the
  audio callback. It covers the `cpal` output (`receive --play` and
  `--device`, `Output`), the PipeWire card programs record from
  (`receive --card`), the card bridge's writes to the Mac card's inputs
  (`paradiso card`), and the Mac card bench tool's `paradiso-card loop`,
  which writes the card's outputs back to its inputs (it prints its
  counts at exit).
- A float card is clamped to -1.0..=1.0 by default. `--card-headroom`
  (`receive` and `card`) lets samples beyond full scale through to a float
  card; it is refused for an integer card, which is always clamped, and
  on `receive` without a card to play to (`--play`, `--device` or
  `--card`).
- The status line says `N samples clamped, M non-finite` (since the card
  opened) when either is not nought: on `receive` in the card's part, and
  on `paradiso card` in the card's part.

### Fixed: the 44.1 kHz top octave

- **At a 44.1 kHz output, a tone near 20 kHz left an image up to
  -57 dBFS.** The resampler's 64-tap kernel reaches 20 kHz at 0.907 of
  Nyquist there, too close to its transition band: a tone 1 dB below full
  scale, read at a position drifting by +100 or -1,000 ppm, left -98 dBFS
  at 19.5 kHz, -73 at 19.75 kHz and -57 at 20 kHz, and its level was
  -0.0136 dB at 20 kHz. Outputs at 44.1 kHz are a card (`receive --play`,
  `--device`) at 44.1 kHz, and a 44.1 kHz stream sent from an input
  (`send --input`). The kernel for a 44.1 kHz output now has 96 taps:
  measured the same way, flat (0.0000 dB) from 997 Hz to 20 kHz, and the
  worst left over -121.3 dBFS (at 19.5 kHz). The 48 and 96 kHz kernels
  keep their 64 taps and compute exactly what they did, bit for bit
  (tested against a frozen copy, and by the pinned playout hashes); a
  44.1 kHz output does 1.5 times the resampler's arithmetic.
- A 44.1 kHz source played at 48 kHz (a 44.1 kHz stream on a 48 kHz card,
  or a 44.1 kHz input sent as a 48 kHz stream) keeps the 64-tap kernel, as
  every 48 kHz output does. Measured the same way: flat to 19.5 kHz
  (-0.0001 dB), -0.0136 dB at 20 kHz, and the image of a 20 kHz tone at
  23.9 kHz, -57.1 dBFS (tone 1 dB below full scale), above the audible
  band; with that image left out,
  the worst left over is -130.2 dBFS.
- The resampler's reach, `resample::TAPS`, is 96 frames at every rate (the
  64-tap kernels sit in its middle 64), so it reads 48 frames ahead of the
  play position, not 32. What adds that look-ahead grows: the delay to a
  card when playing (`--link-offset-ms`'s default), and what a capture
  delay must cover, by 0.36 ms at 44.1 kHz, 0.33 ms at 48 kHz and 0.17 ms
  at 96 kHz. `SincKernel::for_rates` is new and picks the kernel for a
  source and an output rate; `SincKernel::taps` says how many are not
  zero; `resample::SHORT_TAPS` (64) is new, the non-zero taps of every
  kernel but the 44.1 kHz output's.

### Fixed: a source at about twice the output's rate or more

- **A fast source drooped and folded into the top of the audible band.**
  The kernel read a source at twice the output's rate or more on its own,
  at a cutoff where its taps are few. Measured through the playout (tone
  1 dB below full scale, read 100 ppm fast and 1,000 ppm slow, least
  squares at each tone), at 20 kHz and for the worst that folds below
  20 kHz: 96 to 48 kHz -0.043 dB and -48.1 dBFS; 192 to 48 kHz -1.03 dB
  and -20.2 dBFS; 88.2 to 44.1 kHz -0.156 dB and -37.2 dBFS; 176.4 to
  44.1 kHz -1.47 dB and -17.5 dBFS; 96 to 44.1 kHz -0.245 dB and
  -33.1 dBFS; 192 to 44.1 kHz -1.69 dB and -16.4 dBFS. Capture from a
  card faster still was worse: 384 to 48 kHz -2.78 dB and -12.3 dBFS, 768
  to 44.1 kHz -4.51 dB and -8.8 dBFS.
- `Playout` now halves such a source with Kaiser-windowed halfband
  filters before the kernel, once for each halving that leaves it at least
  44.1/48 of the output's rate, so the kernel works near 1:1. Measured the
  same way, all 36 pairs from 44.1 to 768 kHz in and 44.1 to 192 kHz out
  (source at least 1.5 times the output) are flat to 20 kHz (0.0000 dB)
  and the worst that folds below 20 kHz is -116.1 dBFS; tested in the
  library for every pair, at both drifts. A 44.1 kHz family source on a
  48 kHz output is halved to 44.1 kHz and read by the 44.1 to 48 kHz
  kernel, at -0.0136 dB at 20 kHz.
- Each block halves what it reads from the stream's ring (no filter
  state), so a jump or a late packet needs nothing new. Streams at the
  output's rate and a 44.1 kHz stream on a 48 kHz output play exactly what
  they did; the seven pinned pairs that halve now play the new filter.
- The look-ahead of a halved source grows: `Playout::reach_ahead` (new)
  is 141 frames for 96 kHz (1.47 ms, was 48 frames, 0.50 ms), 295 for
  192 kHz (1.54 ms), 177 for 88.2 kHz (2.01 ms) and 367 for 176.4 kHz
  (2.08 ms); at a 96 kHz output, 109 for 192 kHz (0.57 ms). The delay to
  a card grows by as much. Code that added `TAPS / 2` for the look-ahead
  should call `reach_ahead`.
- What a halved frame is made from is kept from one block to the next
  where it is final (every source frame it was made from had come, with
  none near it missing or still to come), so each block halves only what
  is new; it is made again until it is final, so late audio filling a gap
  is always used. Output is bit for bit what halving every block afresh
  gives (tested with packets lost and coming back out of order). The cost
  measured (release, 64 channels, one core of an AMD Ryzen AI 5 340, 3.4
  and 4.9 GHz cores, time per block over the block's period), 768 to
  44.1 kHz: median 9 to 12%, p99 14 to 15% at 32-frame blocks; 8 to 11%
  and 11 to 14% at 1,024; 192 to 48 kHz: 3 to 5% and 4 to 6% at 32, 256
  and 1,024. On a busier machine p99 reached 21% (768 to 44.1 kHz, 32
  frames). The kernel alone at those rates took 3 to 5%.
- New, `paradiso`: `FrameSource::newest` (one past the newest frame a
  source holds), `FrameSource::generation` (a sequence lock's count over
  changes to audio the source held: odd while one is under way, moved by
  two for each), both `None` by default, and
  `FrameSource::read_marks` (the marks of `read_frames_marked` without
  the audio, by default every frame audio). `RingReader` gives all three,
  `CaptureReader` the first two; `RingReader::marks` and
  `RingReader::generation` are new. The ring's generation goes odd before
  `RingWriter::reset` clears the head, and before a put stores other
  audio for a frame it held (not for a duplicate of the same audio), and
  even again once the head is cleared or after the put's last store; an
  in-order put does not touch it. Kept halved audio is dropped when the
  generation moves or the newest frame goes back; a block that finds it
  odd before its reads, or moved after them, keeps nothing and halves
  afresh, and counts each underrun once. A source without
  `newest` and `generation` is halved afresh every block, as before, at
  about three times the cost for 768 to 44.1 kHz in 32-frame blocks.
- Changed, `paradiso`: a playout writes its buffers once when it is made
  (`Playout::new`, `Playout::with_max_block`), so that the audio thread
  does not take a page fault on a buffer's first use. Room is for blocks
  of up to `MAX_BLOCK_FRAMES` (8,192) frames, so this memory is resident
  from the start: 4.0 MiB for 64 channels at 48 kHz to 48 kHz, 15.9 MiB
  for 64 channels at 192 to 44.1 kHz, 17.4 MiB for 32 channels at 384 to
  44.1 kHz. It is capped at `MAX_TOUCHED_BYTES` (32 MiB): past that, the
  same share of each buffer is written, from its start, and the rest
  faults in when first used. Paths over the cap are those to cards under
  44.1 kHz: the most room a receiver's feed reserves is 100.5 MiB, for
  32 channels at 384 kHz to an 8 kHz card (the most channels its ring
  allows at 384 kHz), and 85.9 MiB for 256 channels at 48 to 8 kHz.
- Fixed in passing: after a jump, a lost run just behind the new read
  position that only the halfbands read (not the kernel) was counted in
  `PlayoutStats::gaps` though never played; counting starts where the
  kernel reads from, as with no halving.

### Fixed: real-time, a playout allocating on large blocks

- **A playout's 16,384-frame reserve was too small for a 4,096-frame
  block of a 192 kHz stream on a 48 kHz card, or of a 176.4 or 192 kHz
  stream on a 44.1 kHz card,** so the sound card's thread allocated (three
  times on the first such block, by test). The reserve is now sized from
  the largest block at the pair of rates: `Playout::new` covers blocks up
  to `playout::MAX_BLOCK_FRAMES` (8,192, new), `Playout::with_max_block`
  (new) any other; capture uses its packet size.

### Fixed: a card bridge's late receives went uncounted

- The card bridge reads each received stream's buffer itself, and never
  said how far it had read. A packet that arrived after the bridge had
  already given its frames to the card (as silence) was stored without a
  word, so a feed's `late` count stayed at 0 while the card heard short
  runs of silence. Each read now marks what it has read, and
  `FeedState::Receiving`'s `late` counts those packets as well as the ones
  too old to store.
- **A card bridge's receives are read 2 ms after a packet's last frame,
  at least**, the packet being the card's or, when longer, the feed's
  own (its description's `ptime`): a 4 ms feed at 48 kHz on PipeWire's
  card is read 624 frames behind (13 ms) rather than 480, which read
  every packet 48 frames before it had all come. A feed's kept-late
  count stays put between a restart of its stream and its next
  description. The least delay was the card's input lead and two packets,
  which leaves 1 ms for a 1 ms packet to be late by. On PipeWire's card
  (a lead of 336 frames) a feed at 44.1 kHz and the default 10 ms was read
  1.3 ms after its packets' last frames, and short runs of silence were
  heard; 48 kHz (2 ms) heard none. The least delay is now the input lead,
  a packet and 2 ms: 473 frames at 44.1 kHz on PipeWire's card (10.7 ms,
  above the default), 480 at 48 kHz (unchanged), and 288 frames (6 ms) on
  the Mac's card, whose `--link-offset-ms` is now raised to 6 (was 5).

### Fixed: the PTP domain a received stream names

- **The library timed a stream naming PTP in another domain by its PTP
  service all the same.** `ReceiveSession::start` and the constructors
  like it never compared the domain in the stream's `ts-refclk` with the
  service's (`PtpService::domain`): a caller that passed a service in
  domain 0 played a domain-127 stream by domain 0's clock, the wrong one
  (AES67 clause 8.2). Now such a stream is timed from its own packets,
  `Why::NoPtpNamed`, as one that names no PTP clock. `paradiso receive`
  and the card bridge already matched the domain (the command starts PTP
  in the stream's domain; the bridge silences it, `Silence::OtherDomain`),
  and are unchanged. Not changed either: a stream naming another
  grandmaster in the same domain is timed by the one followed (8.2 allows
  it), and a stream naming only traceable time (`ptp=…:traceable`) is still
  accepted whatever the grandmaster followed announces; checking that
  waits for detection of a synchronisation failure, since on its own it
  would silence streams that play correctly during a GNSS loss.

### Added: synchronisation failure detected (AES67 PICS 8.2-6)

- **A stream timed by PTP whose sender's clock is not this network's PTP
  time is now detected** (AES67-2023 clause 8.2; PICS 8.2-6 asks a
  receiver that connects on a grandmaster or traceability mismatch to be
  ready for this). Until now nothing was noticed until the timestamps were
  a second out and playback held. What is measured: each packet's transit
  by PTP (arrival on the PTP clock, less its timestamp's PTP time); the
  smallest of each second; the median of the slopes between seconds 30
  apart, over a full history of 120 seconds, leaving out slopes across a
  change of route (a jump of the floor of more than 1 ms, three seconds in
  a row) and deciding only with at least 60 left. A failure is declared
  when the median slope is over **10 ppm** and the floor has moved more
  than **2 ms** since the history began, the same way, three seconds in a
  row. The history starts again on a PTP step or relock, a loss of lock or
  a new grandmaster (then nothing is counted for 60 s while the servo
  settles), a sender restart or a re-anchor; seconds while the lock's
  jitter is over 1 ms (the `NoisyLock` limit) are left out. At 50 ppm it
  is found about 122 s after the history began, before the first late
  audio at a 10 ms allowance (about 200 s); at 11 ppm about 184 s; under
  10 ppm never. **The thresholds (10 ppm, 2 ms, the 1 ms step band and
  the 60 s hold) are provisional**, set for a LAN, to be measured on wide
  area paths (constants in `paradiso::sync_watch`). Tested by simulation
  (50, 200, 11 and 8 ppm; 3 ms route steps at 60 to 150 s; two steps the
  same way; relock, loss of lock, a new grandmaster, a noisy lock) and
  end to end on loopback with a host clock run 200 ppm fast; not on a
  network with two grandmasters.
- What happens: `ReceiveEvent::SyncFailure { ppm, retimed }` is said
  (`Sync failure: the sender's clock runs +x.x ppm from this network's
  PTP time; ...`) and counted for the session
  (`ReceiveSession::sync_failures`). By default
  (`ReceiveOptions::on_sync_failure`, `OnSyncFailure::Retime`) the
  stream is then timed from its own packets (`Why::SyncFailure { ppm }`)
  with the stream clock that has followed it beside PTP all along, so
  there is one discontinuity and no wait for a clock to settle. This is
  what `paradiso receive` (`--play`, `--wav`, `--card`) and a
  `paradiso-audio` mixer fed by the session's clock get.
  `OnSyncFailure::Report` (`receive --sync-failure report`) only says it.
  It is timed by PTP again only on a changed description from its sender
  (any field of it: a new version after a grandmaster change, say) or
  when asked (`ReceiveSession::return_to_ptp`), never because the
  clocks seem to agree again.
- `paradiso-card-bridge`: a receive's sync failure is not acted on; the
  stream stays timed by PTP (`BridgeConfig::retime_on_sync_failure`, off
  by default), because a receive timed from its packets is silent on the
  card until the card resamples each feed (stage W7a), so a false alarm
  would silence a stream that played correctly. The receive session
  records the failure (its event and count); the bridge does not yet
  surface it to its host, so a bridge user sees no sign of it. Surfacing
  it (a bridge event) is left to W7a.
- The way back by hand, `ReceiveSession::return_to_ptp`, returns false
  for a stream not retimed for a sync failure; asked, the session still
  refuses while the stream is held or silent for a protected
  description, without a PTP lock it trusts, or when the packets do not
  follow PTP at the offset, and says why
  (`ReceiveEvent::ReturnToPtpRefused`). The same guards apply to the way
  back on a changed description.
- A sound card's automatic link offset follows a retime: a stream
  retimed from its own packets (for a sync failure, or for any other
  reason) is played with the allowance of one begun so, 60 ms for the
  network and told how late packets run (`LinkOffset::follow_timing`,
  read through `ClockSource::stream_timed`), where before the card kept
  the 10 ms it began with. Back by PTP, late audio is weighed again; the
  offset is not lowered. A given (`--link-offset-ms`) or redundant offset is
  left alone.
- A PTP service's lock starts the 60 s settling hold too, so a stream
  received just after a lock is not judged on the servo's settling.
- Not in this change: the `traceable` rule (a stream naming only
  traceable time is still accepted whatever the grandmaster followed
  announces); a second, signal-only trigger for drift under 10 ppm; an
  operator command in `paradiso receive` for the way back (the library
  call exists).

### Changes

- `paradiso send --input` and `--card` take `--rate` and `--packet-time`
  as a tone does (the same values and checks; defaults 48 kHz and 1 ms).
  `send --input` opens the input at the stream's rate when it offers it,
  else at its own rate and resamples, and says which at start. Even at
  the same rate the input's drift is steered out, so it is not bit for
  bit. Only an ALSA `hw:` input is said to convert nothing; for any other
  (PipeWire's or PulseAudio's plug-in) the line says a sound server may
  convert. At the defaults, an input whose own rate is 44.1 kHz but that
  offers 48 kHz is now opened at 48 kHz.
  `Input::is_hardware`, `Input::listed_its_rates` and `known_hardware`
  are new in `paradiso-audio`.
- The PipeWire card (`send --card`, `receive --card`) asks the graph for
  the stream's rate (`node.rate`). When the graph runs at another rate
  (PipeWire moves it only to a rate in `default.clock.allowed-rates`,
  with nothing else playing) PipeWire resamples: the status line ends
  "resampled by PipeWire" or "native rate", and says once why and what
  would change it. Its cycle is the whole number of packets nearest
  `--card-cycle-ms`; in a graph at another rate the cycle forced is the
  nearest in the graph's frames, and is set again whenever the graph's
  rate changes. Where the two rates do not divide evenly (44.1 kHz in a
  48 kHz graph) the words say what is lost and how often: for `send
  --card` at 44.1 kHz in 1 ms packets and 5 ms cycles, a cycle (5
  packets) sent silent about every 6.3 s (computed).
- Fixed, `receive --card`: a card whose rate PipeWire's graph did not run
  at handed the converter a whole cycle each time, whatever it asked
  for. With a stream at 44.1 kHz in a 48 kHz graph the converter asks for
  a little less; PipeWire kept the rest, skipped the card's next callback
  and played that cycle short. Measured with PipeWire 1.6.12, a program
  recording the card heard about half of the time as silence: 51.5%, in
  526 runs of 217 to 231 frames in about 5.1 s, with 0.1.0-beta.2's own
  command; 54% with the development code before this fix. (Other pairs
  failed in other ways in 0.1.0-beta.2, which also forced the card's
  cycle in the graph's frames: a 96 kHz card in a 48 kHz graph ran
  10 ms graph cycles for each 5 ms of stream, inferred from the code,
  not measured.) The card now hands on exactly what is asked
  (`pw_buffer.requested`), from where the last cycle ended, half a cycle
  behind the newest frame. A mismatch of rates shows as a whole block
  now and then, never as lone frames: the stream giving more than is
  taken drops a cycle, and less makes one block of silence. The status
  line counts both, and frames asked for beyond the card's buffer.
- `paradiso-card-bridge`: the card and its streams run at one rate,
  44.1, 48, 88.2, 96, 176.4 or 192 kHz, in 125, 250, 333 µs or 1 ms
  packets: `BridgeConfig::rate` and `packet_time_us` (defaults 48 kHz,
  1 ms), `CardFormat`, `Bridge::format`. `CardHost` gains `rate` and
  `set_rate`, with defaults (48 kHz only) so existing cards build
  unchanged. The bridge converts no rate: a card that will not run at
  the rate fails the start (`BridgeError::Card`), and a stream at another
  rate is not heard (`Silence::Rate`). The Mac card stays at 48 kHz.
  This is 0.1.0-beta.2's behaviour too (a stream not at 48 kHz was
  silent); the README of 0.1.0-beta.2 said it was resampled, which was
  wrong, and is corrected.
- `paradiso-card-bridge` (`paradiso card`): a feed's clock is judged
  before its rate. A feed that is both off the card's clock and at
  another rate now says the clock reason (what to change first), not the
  rate. A feed at another rate that met PTP not yet locked used to be
  silent at once with the rate reason. It now waits for PTP to lock, then
  is silent with the rate reason.
- `paradiso-card-bridge`: `BridgeConfig::rate_mismatch` (`RateMismatch`:
  `Keep`, the default and the behaviour so far, or `Match`), and
  `MatchRefusal`. Under `Match` the card's rate is chosen once a run, by
  the first feed the card's clock can carry; a feed whose rate the card
  will not take is silent with the reason (`Silence::Rate` gains
  `refused`), told as `Told::MatchRefused` and counted in
  `BridgeState::match_refusals`.
- `paradiso-card-bridge`, under `Match`: when the first feed the card's
  clock can carry is at another rate and no send is running, the bridge
  stops the card's real-time thread, asks the card for the rate
  (`CardHost::set_rate`, now also called while the bridge is stopped for
  this re-rate), and starts again at it: `Told::Matched`,
  `BridgeState::rerates`, and `Bridge::format` gives the new rate; the
  resync count carries on, and `--link-offset-ms` is counted again in
  the new rate's frames. The gap is one settle of the card. A card with a
  running send (added and not removed) is never moved:
  `MatchRefusal::Sends`, naming them. A rate the card does not offer
  (`CardHost::offers`, new, by default only its own rate) is refused at
  once, `MatchRefusal::NotOffered`, without stopping the real-time
  thread; a card that offers the rate and then refuses it gives the same.
  The Mac's card offers 48 kHz only, so on the Mac match always refuses,
  and never stops its thread for it. Either way the rate is then fixed
  for the run. The fake card (`test-support`) takes a rate after start
  only when a test allows it (`FakeCardHandle::allow_rerates`), never
  while its real-time side runs, and can refuse rates it offers
  (`FakeCardHandle::refuse_rates`, `rates_asked`); the network in memory
  can have a PTP service and streams (`FakeNet::serve_ptp`,
  `FakeNet::with_streams`).
- `paradiso card`: `--rate-mismatch <keep|match>` (default `keep`), and
  `rate_mismatch = "keep" | "match"` in the mapping file, for the whole
  card (the flag replaces the file's). Under `match` a stream that cannot
  be matched says why, once: `"Stage": silent: the stream runs at 44100
  Hz; the card at 48000 Hz, and could not be matched: the card does not
  offer 44100 Hz.` (the Mac's card), or that the card is sending, naming
  the sends; a card moved says `The card moved from 48000 Hz to 96000 Hz
  to match "Stage".` `--force-shared-rate` is refused on `card`: there is
  no shared graph on this card. `Told::MatchRefused` carries the card's
  rate (`card`).
- `paradiso-card-bridge`: `MatchRefusal::shared_graph`, `forced_by_user`
  and `not_taken` are public (they were test-support only), for a host or
  command that surveys its sound server. `CardHost::offers` says that a
  host overriding `set_rate` must override it too.
- `paradiso` (the command), Linux with `pipewire`: the PipeWire survey
  behind `--rate-mismatch match` (resampler-design §5.2): it binds every
  node and the `settings` metadata, waits for two round trips, and
  judges whether anything else uses the graph. Pure rules: a running
  stream, a running node of no or unknown class, a node whose state never
  came, and any other node with `node.force-rate` (0 included, in any
  state) count; Paradiso's own nodes, driver-only nodes and devices
  running alone do not; the settings' `clock.force-rate` refuses even
  with `--force-shared-rate`. It writes nothing to PipeWire.
- `paradiso receive --card` and `send --card`: `--rate-mismatch
  <keep|match>` (default `keep`: PipeWire converts, as before) and
  `--force-shared-rate`. Under `match`, when the survey allows, the card
  is made with `node.force-rate` at the stream's rate (`send`: `--rate`);
  if PipeWire's graph is not there within 2 s, the card is made again
  without the force, said and counted (`made again` on the status line,
  and at the end); a match lost and regained is said; the status line
  says `matched`, `match lost` or `not driving` (50 cycles in a row on
  which the card did not drive PipeWire's graph). When it cannot match it
  says why and PipeWire converts. The survey leaves out this process's
  own nodes by process id only (another card of the same name counts),
  and settings it cannot read fail closed. A forced node that has not
  streamed within 5 s is made again without the force. The card's stream
  is taken down as disconnect, listener, stream, so the real-time
  callback never runs on what is freed. `receive --play`, `--device` and `send
  --input`, `--input-device` refuse both options: `this command resamples
  (its card runs on its own clock); --rate-mismatch is for the card
  commands.`; without `--card` they are refused, and
  `--force-shared-rate` needs `match`. Not yet run on a bench; see
  `docs/linux-sound-card.md`.
- `paradiso-card-bridge`: what a host whose card sits in a shared sound
  server needs under match (resampler-design §4.2, §5.3 to §5.5), with no
  such host yet: `CardHost::may_move` (the server surveyed again at each
  re-rate; its refusal, `SharedGraph` or `ForcedByUser`, keeps the rate
  with the real-time thread running), `CardHost::remakes` (shown as
  `BridgeState::remakes`; `Told::Matched::remade` when the move made the
  card again, said as `Programs using the card were disconnected.`), and
  `CardHost::news` with `CardNews` (`NotTaken`, `MatchLost`,
  `MatchRegained`, `NotDriving`), told as `Told::GraphStayed`,
  `Told::MatchLost`, `Told::MatchRegained` and `Told::NotDriving`
  (counted as `BridgeState::not_driving`). The
  fake card can make itself again on a move, have a program connected,
  and tell news (`FakeCardHandle::remake_on_rerate`, `connect_program`,
  `surveys`, `tell`, `remakes`).
- `paradiso-card-bridge`: the Linux bridge host, `pipewire::PwCard`
  (Linux, new feature `pipewire`; `paradiso-cli`'s own `pipewire` turns it
  on): a `CardHost` whose card exists only in PipeWire, two streams in
  one node group (its inputs an `Audio/Source` that drives the group,
  its outputs an `Audio/Sink`), its cycles started by the bridge's
  real-time thread from the line the bridge publishes, 5 packets a cycle.
  Under match it offers every rate a stream is sent at, surveys PipeWire
  on a thread of its own at each move, makes its streams again with
  `node.force-rate` at a move (which disconnects every program using the
  card: `pipewire::MATCH_DISCONNECTS` is the start line's words), probes
  the force (2 s; 5 s to start) and is made again without it when it was
  not taken, and tells a match lost and regained and a card not driving
  its graph, and what `force_shared_rate` went ahead over
  (`CardNews::SharedGraphOverridden`, told as
  `Told::SharedGraphOverridden`). While the bridge's real-time thread is
  off the card it starts the cycles itself, so its group is never left
  without (one side at a time, by a claim neither waits for); a card whose thread does not answer within 5 s is given up and
  taken down, and `PwCard::new` that gives up leaves nothing in PipeWire.
  With `test-support`, outside the stability promise, `PwCard::hooks`
  gives a bench a handle that outlives the card's move into a bridge
  (`PwCardHooks`: the fallback's cycle count, and `ask_remake`, which
  makes the card again without a force, with the bridge parked, as after
  a force not taken).
  It shows no channel names yet, does not come back after
  PipeWire restarts, and writes no driver clock. **Not run against
  PipeWire**: one test that makes nodes is ignored, and
  `examples/linux_bridge.rs` runs the bridge on it for the bench (see
  `docs/linux-sound-card.md`).
- `paradiso-card-bridge`: the survey of PipeWire's graph and the probe of
  a forced rate moved from `paradiso-cli` into the bridge's new public
  module `pipewire` (`evaluate`, `SurveyReader`, `judge`, `MatchProbe`,
  `NotDriving` and their constants), for the host; the reader that talks
  to PipeWire needs the feature. Nothing changes in what they do.
- `paradiso-card-bridge`: `CardHost::may_move` (above, not yet released)
  answers `Poll<Result<(), MatchRefusal>>`: a host
  whose survey takes a while answers `Pending`, and the bridge asks again
  on a later pass, applying every rule afresh then (a send started
  meanwhile refuses the move), so its main thread never waits for a
  survey. New `CardHost::remake_due` and `CardHost::remake`: a host that
  must make its card again (a force its server did not take) is made
  again by the bridge with its real-time thread parked off the card, then
  going on with its sends and feeds. `MatchRefusal::Failed` (with
  `MatchRefusal::failed`): a `set_rate` that fails other than by refusing
  the rate, or a survey that could not be made, is refused in its own
  words, said `the card could not be moved (...)`;
  `CardError::Refused` still gives `NotOffered`. `CardNews::NotStarted`
  and `Told::NotStarted`: the card made with a forced rate did not start
  within 5 s and was made again without the force. The fake card's
  survey can take passes (`FakeCardHandle::survey_takes`), its moves can
  fail (`fail_rates`), a `NotTaken` or `NotStarted` told asks for a
  remake, made through the bridge, and `remakes_while_running` counts
  remakes made while its real-time side was in use.
- `paradiso-card-bridge`: `CardIo::off_card` (default: nothing), called on
  the real-time thread when the engine stops calling the card for a
  while: a park, a reattach, the end of its run.
- `paradiso receive --card` and `send --card`: the graph's rate is
  cleared on the card's own thread before a stream is made again, so the
  new stream's first reading is never wiped.
- `paradiso`: `CaptureSource::for_stream` reads a card into a stream at
  any rate and packet a stream is sent in (`new` stays 48 kHz, 1 ms).
- `paradiso-audio`: `Input::open_at_rate`, and `choose_input_config` with
  `Offered`, which picks the input configuration at a rate.

- `paradiso-proto` (behaviour, no signature changed): `Encoding::from_name`
  now knows `L20` and `x.paradiso-F32`, so `Sdp::streams()` returns L20 and
  F32 sections that beta.2 left out without a word. A section in an
  encoding this build does not read is now in `Sdp::left_out()`, with
  `Limit::Encoding` and its name as written; beta.2 dropped it silently.
- `paradiso` (behaviour): for the same reason `paradiso::browse` now
  sends a `StreamEvent::LeftOut` for a stream in an unknown encoding, and
  reports L20 and F32 streams as found.
- `paradiso`: frames are sized by `Encoding::payload_bytes` and counted by
  `Encoding::whole_frames` (the sender, the receiver, `check_format` and
  the 2022-7 merger), not by `bytes_per_sample()` times channels. Nothing
  changes for L16 and L24. A receiver now takes L20 (RFC 3190; its last
  byte may be half used) and Paradiso's 32-bit float, `x.paradiso-F32`,
  whose descriptions `paradiso-proto` now reads.

- `paradiso`: on two or more legs, another SSRC (or a jump beyond the
  ring) is followed only after a run of at least 50 packets and 50 ms of
  media with no leg bringing the stream between them, on any leg; and
  the stream's SSRC with another timestamp base needs the same run on a
  leg that never brought the stream or was since said to disagree (1 s
  held), went away or was joined again. Before, the run went on counting
  while the other leg delivered, and a timestamp base needed no run, so
  a 10 ms pause of the leg played was enough to move the stream to a
  misconfigured or unpaired sender. A new stream that two legs both
  bring is still taken as soon as no leg delivers the old one. With 1 ms
  packets, a switch to a sender only one leg brings now takes about
  100 ms (it was about 60 ms); with 125 us packets, about 56 ms. Two legs
  each on one of two streams under one SSRC no longer hand the stream
  back and forth on every packet: a return to the old stream on another
  leg is not followed back within the down time.

- `paradiso`: `link::interface_present`, on Linux only, takes a loopback
  address inside the loopback interface's network as present (127.0.0.2
  and the rest of 127.0.0.0/8), as Linux does when binding or joining on
  it. macOS answers only for the loopback addresses it lists, and is
  unchanged.
- `paradiso`, one-leg receive: unchanged. A stream on two or more legs is
  held for its interface only when every leg's interface is gone, and
  fails (`health`) only when every leg fails.

### Added

- `paradiso`: `RingReader::restarts_settled`, the ring's restart count
  waiting out a write under way, where `restarts` (which never waits)
  gives its last answer again; off real-time threads.
- `paradiso`: `send_session::check_destination(destination, interface)` and
  `send_session::kept_group(group)` are public, for a host that checks a
  destination when it is typed in, before a send is opened (Cielo).
  `check_destination` is the check `SendSession::open` makes
  (`SendError::NotMulticast` or `SendError::ControlBlock`);
  `kept_group` says what a multicast group is kept for (the local
  network's protocols, PTP, SAP), as the sound card's bridge refused
  them. Both have examples that are tested. `kept_group` moved from
  `paradiso-card-bridge`, which now calls it; its behaviour is unchanged.
  Additions only.
- **Breaking**, `paradiso` and `paradiso-audio` (not frozen until the 1.0
  release candidate): an audit of the public API for types that will grow.
  These are now `#[non_exhaustive]`, so a later release can add a variant or
  a field without breaking a caller. Outside the crate a `match` on one of
  the enums needs a `_` arm; the structs can no longer be built with a
  struct literal (the ones that hosts configure have a `Default`, or, for
  `ReceiverConfig`, the new `ReceiverConfig::new`; the others are only ever
  given to a host, which reads their fields as before).
  - Enums: `browse::Lookup`, `browse::Via`, `browse::SessionKey`,
    `browse::StreamEvent`, `discovery::Event`, `follower::LockState`,
    `ordinary_clock::Role`, `ordinary_clock::Sent`, `ravenna::BrowseEvent`,
    `ravenna::RavennaEvent`, `receive_session::Why`,
    `receive_session::Timing`, `receive_session::Health`;
    `paradiso_audio::AddError`, `paradiso_audio::MixerCommand`.
  - Structs: `discovery::Session`, `follower::Status`, `net::GroupJoin`,
    `net::Received`, `ordinary_clock::Transmit`, `playout::PlayoutStats`,
    `ravenna::FoundSession`, `ravenna::RavennaSession`,
    `receive_session::ReceiveOptions` (change a field of
    `ReceiveOptions::default()` instead of a struct literal),
    `receiver::ReceiverConfig`, `receiver::ReceiverStats` and
    `send_session::Sent`.
  - Added: `ReceiverConfig::new(payload_type, encoding, channels,
    sample_rate, capacity_frames)`.
  - Also non_exhaustive, each with a way to build it: `ptp_service::PtpOptions`
    (now with `Default`: domain 0, not grandmaster, priority1 255; or
    `PtpOptions::follow`; then set fields) and `paradiso_audio::FeedConfig`
    (new `FeedConfig::new(reader, clock, media, link_offset,
    stream_channels, map)`, with `running_late` a fresh counter to replace
    if needed). `PtpOptions` is not deprecated: `PtpService::start` and
    `PtpService::start_with` (with `PtpConfig`) are both ways to start PTP.
  - Left as they are, on purpose: `clock::ClockModel` and `clock::MediaClock`
    (complete value types hosts build by literal), `net::ClockReading` (three
    timestamps taken around one read), `ordinary_clock::Port` (PTP has
    exactly two UDP ports), `ordinary_clock::Timed` (a pair of when and
    what, built by tests of other crates), `paradiso_audio::FeedId` (an id
    newtype) and `playout::OffsetStep` (a two-way decision the one caller
    must handle each way).
  - `paradiso-card-bridge` and `paradiso-cli` are changed to match; the
    bridge says a stream timed in a way it does not know is not heard
    (`Silence::Failed`).
- `paradiso`: `PtpService::receive_counts` (a `ReceiveCounts`: datagrams
  received, discarded off-link, arrivals unchecked, discarded after a sleep,
  malformed, for another domain, not for this kind of clock, Announces
  heard, and the last `Refusal`) and `PtpService::interface_index`, for
  telling a PTP clock that heard nothing from one that heard and refused.
  Additions only.
- `paradiso-bench`: shows those counters, the follower's state and the
  last arrival and expected interface index for both sides in the report
  and in the listener's own output. Wire protocol version 5: run the same
  build on both machines.
- `paradiso`: module `output_guard` (`OutputLimit` with `FLOAT`,
  `FLOAT_HEADROOM` and `integer(bits)`, `guard`, `GuardCounts`,
  `GuardCounters`, `guard_words`).
- `paradiso-audio`: `OutputOptions` (`card_headroom`,
  `with_card_headroom`), `Output::open_with`, `Output::guarded`,
  `Player::guarded`, `start_playback_with`, `start_playback_anchored_with`.
- `paradiso-card-bridge`: `BridgeConfig::card_headroom`,
  `BridgeState::inputs_clamped` and `BridgeState::inputs_non_finite` (both
  types are non-exhaustive: not breaking).

- `paradiso-proto` (additions only: nothing existing in it changed):
  `pcm::Encoding::L20` (RFC 3190) and `Encoding::F32` (Paradiso's 32-bit
  float, `x.paradiso-F32`, Paradiso to Paradiso only, not AES67), with
  `pcm::F32_NAME`; `Encoding::bits_per_sample`, `payload_bytes`,
  `whole_frames`, `is_extension`, `is_aes67` and `default_payload_type`;
  `pcm::Decoded`, `pcm::Encoded`, `decode_f32_counted` and
  `encode_f32_counted` (NaN and infinities become +0.0 and subnormals a
  zero of their sign, counted); `sdp::Limit::Encoding` and
  `LeftOut::encoding`. `Encoding`, `Limit` and `LeftOut` were
  `#[non_exhaustive]` at beta.2.
- `paradiso`: `SendConfig::payload_type: Option<u8>`. `None`, the default,
  is the encoding's own (`Encoding::default_payload_type`: 97 for L16 and
  L24, unchanged; 120 for L20; 122 for F32). A value outside 96 to 127 is
  refused with the new `SendError::PayloadType`. Both types are
  `#[non_exhaustive]`, so neither addition breaks a caller.
- `paradiso`: `ReceiveCounts::non_finite` and `ReceiveCounts::subnormal`,
  for float streams: samples that came as NaN or ±infinity (stored as
  +0.0) or subnormal (stored as a zero of the same sign). A duplicate's
  are not counted again. `ReceiveCounts` is `#[non_exhaustive]`; its
  lock-free publication grows from 18 to 20 words.
- `paradiso`: `SendCounts` (`packets`, the same number as
  `SendSession::sent()`; `non_finite` and `subnormal`, float samples
  written as zero, counted at encoding; `copy_packets`, 0 until a standard
  copy is sent), read from any thread by `SendCountsReader` (`read`,
  `try_read`) from `SendSession::counts_reader()`. The send loop publishes
  them once a packet time with no allocation, lock or wait. Also
  `SendSession::non_finite()`, `subnormal()` and `counts()`, and
  `sender::Packetizer::packet_counted`.
- `paradiso-cli`: `send --encoding` takes L20 and F32 (either case) as
  well as L16 and L24, and the new `send --payload-type` (96 to 127) sets
  the payload type, which otherwise follows the encoding. F32 is
  Paradiso's own (`x.paradiso-F32`), Paradiso to Paradiso only and not
  AES67; `send` and `receive` say so, and L20's "not AES67", once at the
  start, and `discover` labels such streams. The send and receive status
  lines add the float samples made zero once there are any.
- `paradiso-cli`: `receive --wav` records an F32 stream as 32-bit float
  (tag 3, or `WAVE_FORMAT_EXTENSIBLE` above 2 channels), every sample as
  received; the new `--record-format pcm24|f32` picks either. Other
  streams record 24-bit PCM as before.
- `paradiso-cli`: `paradiso card` labels an F32 or L20 stream on its
  "Receiving ... onto inputs" line, as `discover` does.

- `paradiso-proto` (additions only): `pcm::Encoding::Am824` (`AM824`,
  SMPTE ST 2110-31; 4 bytes a subframe, payload type 121 by default, not
  AES67; `pcm` neither decodes nor encodes it), `am824::Subframe` (the
  word layout of ST 2110-31 5.4, no meanings), and SDP `a=ptime` for AM824
  as ST 2110-31 Table 1 writes it. Behaviour: `Encoding::from_name("AM824")`
  is now `Some`, so `Sdp::streams()` returns AM824 sections that were
  left out before (dropped at beta.2); `pcm::decode_f32` and `encode_f32` give 0
  samples for it.
- `paradiso` (additions): `paradiso::am824`: `ChannelStatus` (AES3-2
  channel status, with `crcc` and `parity_ok`), `Am824Writer`,
  `Am824Reader` (fail-closed muting per AES3 signal: channel status,
  validity and ST 337 preambles), `Am824Counts`, `StatusBoard`,
  `StatusReader`, `PairState`, `PairReason`, `FallbackReason` and
  `SequenceStatus`. `ReceiveCounts::am824` (its publication grows from
  20 to 32 words), `Receiver::status_reader` and
  `ReceiveSession::status_reader` (retired when the session ends or
  stops), `Packetizer::packet_at` and `Packetizer::with_channel_status`.
  `SendSession` sends AM824 at 44.1, 48 or 96 kHz, in 1 ms or 125 µs
  packets, with an even channel count; anything else is a
  `SendError::Format`.
- `paradiso-cli`: `send --encoding AM824` (either case; payload type 121
  unless `--payload-type` is given), `discover` labels `[AM824 n×AES3]`,
  and `receive` shows each AES3 signal's state and channel status as they
  change, a fallback as a warning, and the AES3 counts on its status
  line.
- Fuzzing: `am824_reader` and `receiver` targets.

- `paradiso` (additions; the library is not frozen): receiving one stream
  sent on two to four legs (SMPTE ST 2022-7), in the library only; the
  command does not take a second leg for `receive` yet.
  `ReceiveSession::start_redundant` takes the legs (`receive_session::Leg`,
  each with its own interface, address, port and sources:
  `Leg::new`, `Leg::from_sdp`, `Leg::sources`, `Leg::only_from`) and
  `RedundancyOptions` (`ReceiverClass::A`, the default, or `B`; Class C is
  refused for now), and plays each packet from whichever leg brings it
  first. New on `ReceiveSession`: `leg_count`, `leg_counts` and
  `leg_counts_reader` (`LegCounts`, `LegCountsReader`), `leg_state`
  (`LegState`), `leg_health`, `protected`, `take_leg_transit`,
  `leg_foreign_packets` and `leg_source_warning`. New `ReceiveEvent`
  variants: `ProtectionLost` (with `anchor::ProtectionLoss`),
  `ProtectionRestored`, `LegSilent`, `LegBack`, `LegTooLate`,
  `LegsDisagree` (with `anchor::LegDisagreement`; it names the leg that
  disagrees and the leg played, which is the first stream heard),
  `LegPayloadDiffers`, `LegInterfaceGone`, `LegInterfaceBack` and
  `NetworkAllowanceCapped` (the slower leg's measured transit, plus 5 ms,
  needs more than the class's allowance, which is kept; said once).
  `RedundancyOptions::network_allowance_ms` and
  `playout::LinkOffset::redundant` give a player an offset fixed at the
  start, which late audio does not raise. Each leg's sources are its own
  media section's (`Leg::from_sdp`, and again when the description is read
  again, by the section's `a=mid`), so one stream sent twice to one group
  from two sources (RFC 7104 section 4.1) is two legs. A unicast leg's
  socket is bound to its own address, so two unicast legs on one port each
  get their own packets (two unicast legs to one address and port are
  refused, whatever their sources, as is a leg sent to 0.0.0.0 on
  another leg's port); where the system says where a packet was sent
  (Linux, macOS), a leg also leaves out packets sent to another leg's
  address or group. Tested on loopback only.

Behaviour that changed without a signature change, `paradiso-audio`: a
card's output is clamped to its full scale, and a float card's to
-1.0..=1.0 unless headroom is asked for; on a 32-bit integer card +1.0
now plays as 2147483520 rather than `i32::MAX`. `paradiso-card-bridge`:
what the bridge writes to a card's inputs (`CardIo::write_input`) is
within -1.0..=1.0 and a number unless `BridgeConfig::card_headroom`.
No signature changed: nothing here is breaking.

### Documentation and checks (no crate's API changed)

- `docs/migrating-to-1.0.md`: every public API break from 0.1.0-beta.1
  and 0.1.0-beta.2 to `main`, with code before and after, and the
  behaviour changes. Not final: `paradiso` and `paradiso-audio` may still
  break before the release candidate.
- `CONTRIBUTING.md` and `docs/stability.md` state the MSRV and deprecation
  policies (ruled 2026-12-17) and the severity scale. New checks:
  `scripts/check-msrv.sh` (in the Linux MSRV job) and
  `scripts/check-deprecations.sh` (in the "Privacy scan and licence
  notices" job). The semver report has a table of each crate's baseline,
  and `SEMVER_BLOCKING` names the crates whose break blocks.

### Fixed (encodings)

- `paradiso-cli`: a WAV recording past 4 GiB went on writing under a
  header that no longer described it; it now stops at the last whole
  frame that fits and says so. A recording cut short by an error, or
  killed, has true lengths (written with each status line, and on the way
  out). A data chunk of odd length gets its pad byte, a 24-bit recording
  of more than 2 channels is written as `WAVE_FORMAT_EXTENSIBLE`, and a
  channel count the header cannot hold is refused rather than panicking.

- `paradiso-cli`: `receive --sdp` on a description with no stream this
  build reads said "no L16 or L24 audio stream"; it now says "no audio
  stream this build can read".
- `paradiso`: a float sample replaced in a packet from before a sender
  restart that arrived twice was counted twice in `ReceiveCounts`.
  (Unreleased code; never in a release.)

## `paradiso` 0.1.0-beta.2 and the crates released with it (2026-12-17)

Released at 0.1.0-beta.2: `paradiso`, `paradiso-audio`,
`paradiso-card-bridge`, `paradiso-cli` and `paradiso-proto` (additions
only: nothing existing in it changed). `paradiso-dns` is unchanged and
stays at 0.1.0-beta.1. The Mac sound card's crates (`paradiso-card`,
`paradiso-card-layout`) are unchanged and stay alpha, at 0.1.0-alpha.5
and 0.1.0-alpha.4.

**Breaking**, `paradiso` (not frozen until the 1.0 release candidate):
`net::hardware_address` is no longer public (see under "Changes").
Behaviour that changed without a signature change: PTP messages are sent
as version 2.1 unless asked otherwise (`ptp_minor_version` defaults to 1),
and `SendError::NotMulticast` no longer refuses every unicast address.

### Known issues

- A Wi-Fi follower may relock a little more often than before: its
  path-delay bound is tighter.
- On macOS, about 30 s of a run can be booked as neither played nor
  silence while the system has stopped the output device (sleep
  requested, dark wake). The counts are otherwise right.
- Syncs forged under the grandmaster's own identity can pull time; this
  is a documented residual (`docs/robustness.md`).
- The cases `docs/robustness.md` lists as not protected remain so.
- The sound cards stay alpha, and the card path uses PTP 2.0.

### Documentation

- New policy pages, documentation only: `docs/stability.md` now holds the
  Rust-version (MSRV) and deprecation policies (proposed) and the ruling
  that the command's flags and exit codes may change during beta;
  `docs/SEVERITY.md` (S1, S2, S3); `docs/COMMAND.md` (every subcommand,
  flag, default and exit code); `docs/RELEASING.md` has the release order,
  the branch and tag rules, the hardware checks and a list of steps still
  to confirm.

### Changed

- `paradiso`, `paradiso-bench` and the `paradiso` command: PTP version 2.1
  (IEEE 1588-2019, minorVersionPTP 1) is now the default. It was an option,
  off by default, since the entry under "Changes" below that adds it.
  `PtpConfig::ptp_minor_version` and `ClockConfig::ptp_minor_version`
  (and so `PtpConfig::follow`, `serve_if_alone` and `prefer`, and
  `ClockConfig::last_resort`, `preferred` and `follow_only`) default to 1
  (they were 0), and `--ptp-minor-version` defaults to 1 for `ptp`,
  `receive` and `send`: every PTP message sent now has 0x12 as the
  header's second octet. `paradiso-bench` follows and serves at 2.1 too,
  so its reports are not like-for-like with earlier ones in this respect.
  Tried on hardware at 2.1: on Linux, Paradiso sent for 600 s and a
  Raspberry Pi (also Paradiso) received it with nothing lost, and
  Paradiso received a Dante AVIO adapter's stream for 600 s with nothing
  lost or late, following the AVIO's grandmaster, which answered its 2.1
  Delay_Reqs (path delay measured); on macOS 27.3, a 600 s receive of the
  AVIO and a 600 s send (received on the same Mac) each lost nothing and
  locked once, and also measured path delay at 2.1; and Dante AVIOs
  followed Paradiso serving at 2.1. Other makers' gear at 2.1 is untested.
  To get PTP 2.0 back, give `--ptp-minor-version 0` or set
  `ptp_minor_version = 0`; do so for older gear that ignores or drops
  2.1 messages. Receiving is unchanged: 2.0 and 2.1 messages are both
  accepted. `PtpService::start` (the older start from `PtpOptions`, used
  by `card` and the card bridge) still writes 2.0, unlike
  `PtpService::start_with`, and `card` still refuses
  `--ptp-minor-version 1`. `paradiso-proto` is untouched.

### Added

- `fuzz/`: a `cargo fuzz` target for each parser of network input (RTP, SDP, SAP, PTP, RTSP, DNS), with a seed corpus and a CI job that runs each for 60 s. No crate's API changed.

### Fixes

- Windows (planned, not yet supported; run on loopback on one Windows 11
  machine): a datagram too long for the buffer, or an ICMP report of an
  earlier send, no longer pauses a PTP, RTP, SAP or multicast DNS receive
  thread (`SIO_UDP_CONNRESET` is also turned off, best effort). Loopback
  receivers of `paradiso` bind 127.0.0.1.
- `paradiso-dns` (Windows): the driver reads each packet's interface and
  destination (`WSARecvMsg` with `IP_PKTINFO`; the driver fails to start
  without it), and its browsers, on every system, take only packets whose
  destination is known to be the group. New Windows-only dependency:
  `windows-sys` 0.59, under `std`.
- `paradiso-bench`: a listener that ends a session itself lets the peer
  read why before the connection closes.
- `paradiso`: PTP hardening from security review 2, part 3 (F-24, F-25,
  F-26, F-31). One public item added (`PtpService::on_link_warning`).
  - The bound on Syncs from the master followed is now a token bucket
    refilled steadily (512 a second, a second's worth at once; another
    for exact copies), spent when a measurement is made: a one-step Sync,
    or a two-step one once its Follow_Up pairs with it. Before, a fixed
    window of 256 a second counted from its first Sync, so 256 forged
    Syncs in a burst at the start of each second refused every real one
    and the lock was lost. Now a forger at 256 a second, in a burst or
    spread out, leaves every real Sync of a master at up to 128 a second
    measured, and two-step forgeries with no Follow_Up spend nothing.
    Up to 64 two-step Syncs wait for their Follow_Ups at once, and 64
    Follow_Ups for their Syncs (4 before), paired by sequenceId, in
    lists made once at that size, so forgeries read between the
    master's Sync and its Follow_Up lose that measurement only if 64
    of them land in that gap. Which Syncs are
    measured is otherwise unchanged; `MasterContested` is still said.
    `syncs_refused` now counts measurements dropped past the bucket.
  - Serving, Delay_Req rates are kept per requester, a port identity
    from one address (per identity before), for 256 requesters (64
    before). A requester already answered (twice, over at least 500 ms)
    has 2 Delay_Reqs a second of its own beside the shared 1024, which
    needs no token of its address (so spoofing its address under other
    identities cannot starve it; at most 8 requesters are recorded for
    one address, its idle and not-established records giving way to a
    new one), and its record is never pushed out by new requesters,
    only forgotten 64 s after its last answered request (refused
    requests do not count, so 64 s of refusals lose it). During a
    flood, a forger sending new identities from a newcomer's address at
    about 16 a second can keep that newcomer from ever being
    established; see `docs/robustness.md`. Before, requests each from a new
    spoofed address and identity drained the one shared total and every
    real follower went unanswered, and requests under a follower's
    identity from any address spent that follower's own bucket. At most
    1536 a second are answered in all (1024 before). The table of 64
    addresses no longer pushes out an address whose bucket is being
    spent, so requests from other addresses between bursts can no
    longer lift one address past its 256 a second. Beyond 256
    established requesters, a new one is answered from the shared total
    alone.
  - Under ST 2059-2, the announce interval the master followed is timed
    out by lengthens at once but shortens only once every Announce from
    it has stated the shorter interval for a whole time-out; a master
    newly followed is timed by no less than the profile's default (1 s,
    so 3 to 4 s) until then. Before, one forged Announce a second
    stating log -3 under the master's identity dropped a master
    announcing every 1 s or 2 s before its next Announce, every time.
    A master that states 8 Announces a second is now lost 3 to 4 s, not
    375 to 500 ms, after its last Announce during its first 3 s
    followed.
  - `--ptp-on-link-only` (`PtpConfig::on_link_only`): an interface
    address with netmask 0.0.0.0 no longer matches every source; it is
    passed over, and an interface with only such addresses hears
    link-local sources alone, as one with no address does; new
    `PtpService::on_link_warning` says so, and the command prints it. The
    destination and interface read from `IP_PKTINFO` are taken only from
    a control message long enough to hold them.
- Bounded work per packet on the receiving thread. A packet whose
  timestamp is far ahead of the stream no longer makes the receive ring
  clear the frames it skips: each slot now records which frame it holds
  (a 64-bit frame count, 8 bytes per frame slot instead of 1: 7 bytes
  more per frame of capacity), so skipped slots read as silence with
  nothing written. One packet now costs at most its own frames ×
  (channels + 1) stores to the ring, whatever its timestamp; the most a
  received packet can bring (8,953 bytes) makes the worst case 8,940
  stores, for one-channel L16. Tested by counting: a one-frame packet a
  ring's length ahead on 64 channels made 2,129,985 stores before, 65
  (its own frame) now. The list of sources a
  session takes packets from is kept sorted and looked up by binary
  search, and holds at most `MAX_SOURCES` (64, new): a longer one is
  refused at start, and when read again is not followed and is counted
  (`ReceiveSession::refused_source_lists`, new); a description whose
  source filters name more than that is refused before the addresses are
  gathered. Descriptions read again wait for the receiving thread one per
  announcing address, newest kept: the stream's own sender (the address
  its packets come from) or the device asked over RTSP in a place of its
  own, and at most 4 other addresses; any more are dropped, taken at
  their next repeat, and counted (`ReceiveSession::dropped_descriptions`,
  new).
- A stream whose description says `a=mediaclk:sender` (its media clock
  is the sender's own, not derived from the reference clock: ST 2110-10
  clause 8.3) was played by PTP at offset 0, which no such stream's
  timestamps follow. It is now timed from its own packets, whatever
  `ts-refclk` it names, and `receive` says why (`Why::SenderMediaClock`,
  new). A `mediaclk` form not known is timed so too
  (`Why::OtherMediaClock`, new), instead of being held at offset 0.
  `mediaclk:direct=` and a description with no `mediaclk` line are
  played as before (the absent line read as `direct=0`, an
  interoperability choice: the standards oblige senders to give the line
  and set no receiver default). A description read again that, from the
  stream's sender after a restart or while held, changes the media clock
  to or from `sender` re-anchors the stream the other way, if its packets
  agree and, for PTP, the lock is trusted
  (`ReceiveEvent::MediaClockChanged`, `RetimedFromPackets`,
  `RetimedByPtp`, `KeptOnArrival`, new). `paradiso receive` re-derives its
  read delay and status line when that happens, and takes a stream found
  by name's media clock from the description it was heard in
  (`Browser::choose_described`, new). New in `paradiso`:
  `media_clock::MediaClockKind` (reads the line from an `Sdp`, since
  `StreamInfo` cannot say `sender`), `ReceiveSession::start_with` with
  `ReceiveTarget` (the stream and its interface, `ReceiveTarget::one`;
  room for a second leg), `ReceiveClock` and `StreamDescription` (the
  general constructor: the existing five `start*` functions are
  unchanged and take the media clock from the stream's offset), `ReceiveSession::timing_now`, and
  `ReceiveEvent::NotThisMachinesAddress`, said at the start for a unicast
  destination that is not one of this machine's addresses; `Timing` is
  now `Clone`. `paradiso-proto` is unchanged. Loopback only; no device
  sending `mediaclk:sender` has been tried.
- A unicast stream whose description is read again with another source
  in its source filter no longer fails with "could not join for the new
  sources": a unicast address has no group to join, and the new source
  is now only taken (`link::Membership::change_sources`). Unicast receive
  is now tested end to end on loopback, from a description file and over
  RTSP, bit for bit.
- `paradiso`: two Announces naming the same grandmaster are compared by
  topology alone (steps removed, then the senders' port identities), as
  IEEE 1588-2019 9.3.4 (Figure 34) asks; the follower compared what each
  said of that grandmaster (priority1 and the rest) first, so a longer
  path carrying a better priority1 won. The data set comparison now
  follows Figures 34 and 35 step by step, with a table test per branch in
  both orderings; the best of several qualified masters is found
  pairwise.

- A protected (encrypted) stream is no longer taken for plain audio.
  A media line naming a profile other than `RTP/AVP` (`RTP/SAVP`,
  `RTP/SAVPF`, ...), or a description carrying an `a=crypto` (RFC 4568)
  or `a=key-mgmt` (RFC 4567) line, was read as an ordinary stream, and
  `receive` would have played its encrypted payloads as full-scale
  noise. Such a stream is now not offered: `paradiso-proto`'s
  `Sdp::streams` leaves it out and `Sdp::left_out` lists it, with the
  new `Limit::Protected` (`Limit` is `#[non_exhaustive]`); `discover`
  prints it marked `!` ("protected (SRTP): this build cannot read it"),
  and `receive` (by name, `--sdp` or `--rtsp`) refuses it with that
  reason. A description with plain and protected streams still offers
  the plain ones. Paradiso cannot play SRTP. A media line naming
  another, unsecured profile (`RTP/AVPF`) is left out as
  `Limit::Profile`, said by name, not called encrypted
  (`LeftOut::profile`, new). A playing stream whose description is read
  again from its sender and has turned protected goes silent at once,
  with that reason said, and plays again if a readable description from
  the sender follows; it ends only if the stream stops or the
  description stays protected for 120 s.
- Hardening: RAVENNA descriptions are fetched 16 at a time, the session
  due longest first; an attempt tries at most 2 of a session's addresses
  at once, 2 s each, and the next attempt the next ones. A session heard
  again, or withdrawn and listed again within 60 s, keeps its place and
  its tries. A session found is described within 22 rounds of 2 s (about
  45 s) with all 256 multicast DNS sessions unanswering, 70 rounds with
  a DNS server's 1024, while its own records are not forged. Before, one
  attempt took 2 s per address, up to 8 addresses, one session at a time.
- Hardening: a description found over multicast DNS is fetched only from
  an address on a subnet of the interface browsed or a link-local one,
  never from this host's own addresses (on any interface), loopback
  (unless loopback is browsed), unspecified, multicast or broadcast
  addresses, nor port 0; through a DNS server, from any address but
  those. A device reachable only off its link is received with `--rtsp`.
- Hardening: `ravenna::ask_over_tcp`'s timeout now bounds the whole
  exchange, not each read, and the DNS-server browser asks over TCP on a
  thread of its own, one answer at a time, so a slow server no longer
  stops browsing.
- Hardening: reading an RTSP response looks at each byte a bounded
  number of times however it arrives, and a body longer than the 64 KiB
  limit is refused as soon as the head says so; `ravenna::Browser` looks
  sessions and hosts up by name through indexes keyed per browser, so a
  message costs about its records plus the sessions held, not their
  product.

### Changes

- `paradiso`: **Breaking.** `net::hardware_address` is no longer public.
  Since 0.1.0-beta.1 it returns a Mac's real Wi-Fi hardware address, the
  one macOS keeps from each network, and nothing outside the library
  called it. A PTP clock identity is made as before, and the rule for it
  on macOS (the card's address on a wired link only; a wired link with
  no address found gets none) is now tested on every system.
- `paradiso`: groundwork for receiving one stream over two networks (SMPTE
  ST 2022-7), not yet reachable by users: nothing public changed and
  nothing a session does changed. A crate-internal merger takes the copies
  of each RTP packet from two or more legs and hands the receiver the first
  copy only. It drops later copies and packets older than the receiver's
  ring can hold; a leg later than the receiver class allows (Class A,
  10 ms, by default; B, 50 ms, and C, 450 ms or 150 ms at 270 Mbit/s and
  over, as options) still repairs and is counted, its lag measured. A
  packet that continues the stream within the ring goes on at once,
  whatever the other leg does. In steady state it is never worse than a
  single-leg receiver given the same packets: another SSRC, or a jump
  beyond the ring, is followed only after 50 such packets in a row on one
  leg (a lone stray is counted and ignored), and a restart under the same
  SSRC at once; either only while no other leg delivers the stream (has
  brought it within 8 packet times, and at least 10 ms). A sender restart
  is outside the hitless guarantee: alone, it loses at most the larger
  of the path difference and that window of the new stream; a second
  fault while settling extends it: a loss by its length, a stray of the
  new stream ahead of it by its lead less the ring. The merger never
  goes back to the old stream. Known limit: a stray on one leg during a
  burst loss on the other costs up to 10 ms (or 8 packet times). The first leg to deliver opens the stream; the wiring stage is to filter each leg by
  the stream's description, since a leg on the wrong group whose packets
  come first is followed. The first copy of a
  packet to arrive is the one handed on: a later copy with other bytes is
  counted and nothing is held, so a stray packet plays its own audio; an
  option stops handing anything on from the first such copy until reset.
  It does not defend against a leg that lies: such a leg can substitute
  audio and carry the stream ahead; the module documents what is and is
  not guaranteed. A sender restart starts the merge afresh, so no packet is
  handed on twice. It counts each per leg. Memory is fixed when it is
  made (37 KiB for two legs at Class A, 205 KiB at Class C with 125 µs
  packets) and it allocates nothing per packet. Tested by unit tests and
  an exhaustive search of small cases, with no network.
- `paradiso`: a stream can be sent to an IPv4 unicast address (ST 2110-10
  clause 6.5): `SendConfig::destination` (and `SecondaryLeg::destination`)
  take one, and `paradiso send --dest` too. Such a stream is not announced
  over SAP, and its description has no time to live on the `c=` line
  (RFC 4566 clause 5.7 gives one to multicast addresses only). Multicast
  descriptions are unchanged, byte for byte. A change to an existing
  variant (it is in `paradiso` 0.1.0-beta.1, which is not frozen):
  `SendError::NotMulticast` no longer refuses every unicast address; it
  now means an address no stream is sent to (0.0.0.0/8, 240.0.0.0/4 with
  255.255.255.255, and the subnet broadcast address of the interface the
  leg leaves by), and says so. A unicast leg's socket is bound to the
  leg's own address (which fixes the packets' source address) and held to
  that address's interface (`IP_UNICAST_IF` on Linux and Windows,
  `IP_BOUND_IF` on macOS; no privilege needed), so two unicast legs leave
  by their own interfaces whatever the routes say; when the system routes
  both legs' destinations by one interface, or a leg cannot be held, the
  new `SendSession::warnings` says so at open (and `paradiso send` prints
  it). One leg to a multicast group and the other to a unicast address is
  refused with the new `SendError::MixedLegs`, as SAP could announce one
  leg only. Tested on loopback only: the source address of each leg's
  packets and the option set on each socket; that each leg leaves by its
  own card on a machine with two is not verified on hardware.
- `paradiso`: `SendSession::description` gives the stream's description
  as announced (or, for a unicast stream, as it would be), so that a host
  can give it another way (ST 2110-10 clause 8.1). `paradiso send
  --sdp-out FILE` (`-` for standard output) writes it at the start and at
  each new version. A file is replaced whole: written beside it (0644 on
  Unix) and renamed over it, so a reader never sees part of one. New
  versions are written by a thread of their own; the sending thread only
  copies the text into room made beforehand, without waiting or
  allocating. With `--sdp-out -` standard output carries the description
  only, and the status lines go to standard error.
- `paradiso`: a stream that rejoins the present after its sending thread
  stalled (over 100 ms) now skips its RTP sequence numbers as far as its
  timestamps, by the packets not sent (modulo 2^16, at any length of
  stall), so sequence and timestamp keep regular steps (ST 2110-10 clause
  7.7.1). Receivers (Paradiso's and others') will report such a sender
  stall as packet loss: the packets were never sent. Before, the sequence
  went on by one and the timestamps jumped, which a receiver took for a
  sender restart. New `sender::Packetizer::skip`, and
  `SendSession::stalled_packets`, the packets skipped so (shown by
  `paradiso send` in its status line and at the end). A clock stepped back
  still jumps the timestamps back with the sequence going on.
- `paradiso` (additions only): a stream can be sent on two legs, as SMPTE
  ST 2022-7 describes (clause 6). New `SendConfig::secondary`, an
  `Option<send_session::SecondaryLeg>` (`SecondaryLeg::new(interface)`,
  with `destination` and `port`; `None` by default, and a stream sent once
  is sent as before). Each packet is built once and the same bytes go out
  on both legs, the first leg first. The stream is announced as one
  description with `a=group:DUP` (mids `primary` and `secondary`; ST
  2110-10 clause 8.5), the same SAP packet on both legs, its origin the
  first leg's address, and withdrawn on both. Legs alike in both source and
  destination are refused with the new `SendError::Legs` (`SendError` is
  `#[non_exhaustive]`). Each leg goes away, opens its sockets again and
  comes back on its own, and a two-leg session's sockets are non-blocking,
  so one leg's failure does not hold up the other. New on `SendSession`:
  `duplicates`, `leg_count`, `leg_sent`, `leg_failed`, `leg_away`,
  `leg_away_packets` and `leg_reopen_attempts`. On two legs, `sent` counts
  packets that left on at least one leg, `Sent::failed` means none,
  `interface_away` means both legs are away, and `away_packets`,
  `away_times`, `reopen_attempts` and `reopen_failures` are the sums of the
  legs'. `paradiso send` takes `--secondary-interface`, `--secondary-dest`
  and `--secondary-port`. PTP runs on the first leg's interface only.
  Tested on loopback only, Paradiso to Paradiso only; no hardware tried.
- `paradiso` (additions): what the followed grandmaster's Announce says
  of its time, for a sender's ST 2110-10 traceability signalling:
  `GrandmasterQuality` (timeTraceable, frequencyTraceable, ptpTimescale,
  currentUtcOffsetValid and currentUtcOffset, clockClass, clockAccuracy,
  timeSource), in `ClockStatus::grandmaster_quality`,
  `Follower::grandmaster_quality`, and lock-free in
  `PtpService::try_grandmaster_quality`; `paradiso ptp` prints it.
- `paradiso`: a master followed that looks contested is said (detection
  only; what is measured does not change): one sequenceId with two
  contents, two numberings advancing at once, or many numberings begun.
  New `PtpEvent::MasterContested` (once a minute),
  `ClockStatus::master_contested`, and `ClockStatus::duplicate_syncs`
  (exact copies, counted, not a contest). PTP is unauthenticated: a host
  on the network that sends Syncs under the grandmaster's identity can
  pull the time given, and Paradiso does not prevent it
  (`docs/robustness.md`).
- `paradiso`: PTP bounds (stated in `docs/robustness.md`). Heard only
  from the service's interface (Linux and macOS), with `IP_MULTICAST_ALL`
  off on Linux; with the new `PtpConfig::on_link_only` (the command's
  `--ptp-on-link-only`, off by default) only from the interface's subnets
  or link-local addresses (`ClockStatus::off_link_discarded`); the
  interface is looked up again when it comes back or a message comes in
  on another index, so an adapter plugged in again is heard without a
  restart, and while it cannot be found the check fails open
  (`ClockStatus::arrivals_unchecked`). At most 256 new Syncs and 256
  exact copies a second from the master followed are processed, a bound
  on the work only (`syncs_refused`); which are measured is as in
  0.1.0-beta.1. A path delay over 10 ms or under
  -1 ms, or an answer over 1 s after its request, is not used
  (`delay_resps_refused`); a change of path delay beyond the lock bound
  withdraws the lock and is said, at most once in 10 s: new
  `PtpEvent::PathDelayChanged` and `ClockStatus::path_delay_changes` (on
  a link whose path delay wanders, as some Wi-Fi, this is new). A
  grandmaster change named by the master followed is taken once named
  twice in a row, at most once in 10 s. Serving, Delay_Reqs are answered
  at most 128 a second per requester, 256 per address and 1024 in all
  (`delay_reqs_refused`). The fit's first line comes from running sums:
  each Sync costs about half as much with the window full.
- `paradiso` and the `paradiso` command: an SMPTE ST 2059-2 follower
  profile. `PtpProfile` (`Aes67Media`, the default, or `St2059_2`), in
  `PtpConfig::profile` and `ClockConfig::profile`, with
  `Follower::with_profile`; `--ptp-profile <aes67|st2059-2>` for `ptp`,
  `receive` and `send` (`card` refuses it). Under ST 2059-2: domain 127
  unless given (`--domain` becomes optional; its default stays 0 under
  AES67), 0 to 127 only; a master is dropped three of the announce
  intervals it states after its last Announce (log -3 to +1 as stated,
  no 6 s floor), plus the random part of up to one interval of IEEE
  1588-2019 9.2.6.12 (AES67 keeps its fixed four intervals and 6 s
  floor); the first master is followed only once it has
  qualified (two Announces within four of its intervals, no 4 s floor).
  It follows only: `PtpService::start_with` refuses to serve under it,
  or a domain over 127, with `InvalidInput`, and the command refuses
  `--grandmaster` with it. The AES67 profile is unchanged. Tried in
  simulation and on loopback against this program's own clock only; no
  ST 2059-2 grandmaster has been tried.
- DSCP marking (AES67: AF41 for the stream, EF for PTP) that the system
  refuses is no longer swallowed: `SendSession::dscp_warning` and
  `PtpService::dscp_warning` say so, and the command line prints it once.
  Sending goes on unmarked, as before.
- `paradiso-proto` (additions only; nothing existing changes): a session
  description that duplicates a stream over two or more paths, with a
  session-level `a=group:DUP` naming media sections by `a=mid` (RFC 5888,
  RFC 7104; ST 2110-10 clause 8.5), can now be read and written. New:
  `sdp::Group` and `Sdp::groups`; `Media::mid`; `sdp::Duplicates` (built by
  `Sdp::duplicates` or `Duplicates::new`, read through `mids()`,
  `streams()` and `into_parts()`, written by `write_sdp` and `to_sdp`,
  and `follow_grandmaster`); `sdp::DupError` and `sdp::DupField`, which say why
  a group is refused (a mid that no section has, fewer than two legs, legs
  that differ in rate, channels, payload type, encoding, packet time or
  media clock offset, or two legs with one destination and one source);
  and `sdp::MAX_MID_LEN` (64 bytes). A group over the bounds (16 mids,
  64 bytes each) is left out of `Sdp::groups` and refused by
  `Sdp::duplicates`; the description still parses. `Sdp::parse`,
  `Sdp::streams`, `Sdp::left_out` and `StreamInfo::write_sdp` are
  unchanged: a description with no group is read and written as before.
  The group word `DUP` is matched in any ASCII case, and (RFC 5888
  clause 6) a description with a section that has no `a=mid` is not
  grouped. At most 16 DUP groups and 16 legs in all are read; the result
  then ends with `DupError::TooMany`. Legs to one group need a source
  filter each that tells them apart, whatever their ports (ST 2110-10
  clause 8.5 separates duplicates by address). `paradiso`'s two-leg send
  uses them.
- `paradiso`: streams can be sent at 44.1, 48, 88.2, 96, 176.4 and 192 kHz,
  as L16 or L24, at AES67's packet times (125, 250, 333 µs, 1 and 4 ms):
  new `SendConfig` fields `sample_rate`, `encoding` and `frames_per_packet`
  (defaults: 48 kHz, L24, 48 frames, as before), checked at open by the new
  `send_session::check_format` (at most 1,440 bytes of audio a packet, AES67
  clause 6.3; more than 8 channels only in packets under 1 ms, as ST 2110-30
  levels C and CX send), refused with the new `SendError::Format` saying
  why; `send_session::frames_for_packet_time` counts a packet time as AES67
  does (48 frames for "1 ms" at 44.1 kHz). `paradiso send` takes `--rate`,
  `--encoding` and `--packet-time`. Tested on loopback only, bit for bit at
  each rate, encoding and packet time; not tried against hardware (the
  bench's Dante adapters do 48 kHz AES67 only). 48 kHz L24 1 ms is sent as
  before.
- `paradiso`: a received stream's datagrams are read whole up to 8,952
  bytes (ST 2110-10's extended size); before, one over 2,048 bytes was cut,
  and taken as a shorter packet when what was left was whole frames. A
  longer one is refused and counted as rejected.
- `paradiso`: the playout offset's times (its settling, ceilings and
  windows) are whole times at 44.1, 88.2 and 176.4 kHz; they were 0.2 %
  short there. Unchanged at 48 kHz.
- `paradiso`: a capture source (48 kHz only) sends silence, counted as
  mismatched, into a stream at another rate, rather than audio at the
  wrong pitch.

- `paradiso`: groundwork for authenticated audio, not reachable by users
  and making no security claim yet: behind a new cargo feature `srtp`, off
  by default (the default build and its dependencies are unchanged), a
  crate-internal SRTP packet transform, `AEAD_AES_128_GCM` (RFC 3711 with
  RFC 7714), with no I/O and no allocation per packet. It derives session
  keys (RFC 3711 4.3), protects and unprotects RTP packets in place
  (headers, CSRCs and header extensions authenticated, not encrypted),
  estimates the packet index (RFC 3711 Appendix A) and keeps a
  1024-packet replay list. A joining receiver searches from the index key
  management gives and fixes it only when a second packet confirms it;
  once following, the highest verified index wins: a packet that fails
  the ordinary estimate is also tried ahead with probability 1/16, chosen
  by a secret random coin an attacker cannot steer, and a confirmed stream
  ahead is moved to, so neither a gap of more than 2^15 packets nor a
  replayed old stream holds the receiver back; at most 8 tag checks per
  packet. No freshness yet: that needs the session's check of the RTP
  timestamp against PTP time, a later stage. A sender makes its own
  random master key and
  refuses any packet whose index is not the next one, and stops at the
  key's 2^48-packet limit. The AEAD is RustCrypto's `aes-gcm`. Checked
  against the RFC 3711 B.2 and B.3 and RFC 7714 16.1 test vectors and one
  packet protected by libsrtp. Nothing sends or receives with it yet; key
  management and its use by sessions are later stages.
- `paradiso` (feature `srtp`, crate-internal, not yet used by any send or
  receive path): key management for authenticated audio. A pre-shared key
  file (`paradiso-key 1`, a name and 32 random bytes in hex; created mode
  0600, never overwritten; refused when other users may read or write
  it, when it is a symbolic link or not a regular file, or when another
  user owns it; the key wiped on drop and never printed); a MIKEY subset (RFC 3830
  pre-shared key method, one way) that carries a stream's master key,
  SSRC and ROC with an `AEAD_AES_128_GCM` policy (RFC 7714), refusing any
  other policy by name, with a bounded parser that allocates nothing,
  the MAC checked in constant time first, a ±10 min timestamp window and a
  (CSB ID, T) replay list per stream (128 streams of 48 messages; the
  stream silent longest is forgotten first); and an HMAC-SHA-256 tag, keyed by HKDF
  (RFC 5869), over a protected stream's format lines
  (`a=x-paradiso-sdp-auth`). New dependencies, with the feature only:
  `hmac`, `sha1`, `sha2`, `hkdf`. `paradiso-proto`, additions only:
  `Sdp::protected_streams`, `Sdp::media_of`, `Sdp::protocol_of`,
  `Sdp::key_mgmt`, `Sdp::attribute_of`, `StreamInfo::write_sdp_secure`,
  and the constants `SECURE_PROFILE` and `SDP_AUTH_ATTRIBUTE`;
  `Sdp::streams` still leaves protected streams out.
- `paradiso` receive: a stream whose description has an include-mode
  source filter (`a=source-filter: incl IN IP4 <group> <sources>`, RFC
  4570) with one or more IPv4 sources is joined for those sources only
  (IGMPv3, `IP_ADD_SOURCE_MEMBERSHIP`; left with the matching drop),
  and packets from other addresses are still left out on arrival. New:
  `ReceiveSession::start_filtered`, `ReceiveSession::source_warning`,
  `ReceiveEvent::SourcesFollowed`, `net::open_receiver_from`,
  `net::join_group`, `net::leave_group`, `Membership::joined_from`, and in
  `paradiso-proto` `Sdp::include_sources` (an addition). If the system
  refuses the join for a source, or there are more than 8, the group is
  joined for any source as before and `source_warning` says so; `paradiso
  receive` prints it. Exclude-mode filters and sources named by host name
  are received as before (any source, no check). The command reads the
  filter of a description from a file or fetched over RTSP; a stream found
  by name is still joined for any source. A description read again (a
  PTP-timed stream, from SAP or RTSP) that names other sources makes the
  session join for them, but only if it was announced from the address the
  stream's packets arrive from (or fetched from the device): a sender that
  moves is followed only if its old address announces the move. A
  media-level filter overrides a session-level one (RFC 4570, 3.1). Tested on loopback only (Linux: the kernel gave
  the socket nothing from the other source); no routed network with IGMPv3
  snooping has been tried, and macOS and Windows have been compiled for
  but not run.
- `paradiso`: a serving clock now sends the Follow_Up of every two-step
  Sync, stamped with the middle of its send however long the send took;
  before, it withheld the Follow_Up after a send over 200 µs, which broke
  the promise the Sync's two-step flag had made and left followers with
  a Sync they discard. A slow send is not hidden instead: each is counted
  in the new `ClockStatus::late_sync_stamps` (on the `paradiso` status
  line as `serving; N slow Sync sends`) and said in the new
  `PtpEvent::LateSyncStamps` at most every 10 s; `follow_ups_withheld`
  and `follow_ups_withheld_beyond_run` stay, always 0.
  `OrdinaryClock::sent_between` (the send's start and end) does this for
  a host that sends its own messages.
- `paradiso` and the `paradiso` command: PTP version 2.1 (IEEE
  1588-2019) as an option, off by default. `PtpConfig::ptp_minor_version`
  and `ClockConfig::ptp_minor_version` (and `--ptp-minor-version 1` for
  `ptp`, `receive` and `send`) set minorVersionPTP to 1 in every PTP
  message sent, so the header's second octet is 0x12 instead of 0x02.
  It is not yet tried against hardware: 2008-era devices should ignore
  those bits, but one that does not would drop every message, which is
  why the default stays 0 (PTP 2.0). Received messages are accepted
  whatever their minor version, as before, and any version other than 2
  is still dropped. When following, `ClockStatus::master_minor_version`
  gives the master's minor version from its Announce, and the status
  line shows it after the grandmaster (`(v2.0)` or `(v2.1)`).
- `paradiso`: the PTP follower counts a foreign master's Announces by
  `sequenceId`, so one Announce heard twice (by two paths, or replayed)
  does not qualify it. Two Announces naming the same grandmaster are
  now told apart by fewer `stepsRemoved`, then the lower sender port
  identity (IEEE 1588-2019 9.3.4, simplified); before, the master
  already followed was kept. The first master heard is still followed
  on its first Announce.
- `paradiso`: PTP messages whose majorSdoId (the high four bits of the first
  octet, once transportSpecific) is not 0 are dropped on receipt, as are
  Announce, Sync, Follow_Up and Delay_Resp marked as from an alternate
  master. Neither is used for election or following. Hardware that sends 0
  there, as the devices tried so far do, is unaffected.
- `paradiso`: the PTP follower spaces its Delay_Req messages at random, each
  wait drawn evenly from 0 to twice the interval in force, so the mean
  is that interval (IEEE 1588-2019 9.5.11.2) and followers do not ask in
  step. The interval itself, the 125 ms floor on it, and the retry after
  1 s while no path delay is held are as before. A request is held back
  (up to 100 ms) while the last one's answer is awaited.
- `paradiso`: a Delay_Resp sent by unicast (the reply to a follower that asked
  by unicast) now has the unicast flag set in its header, as IEEE 1588
  asks of a unicast message. Replies to the group are as before.
- `paradiso` send: a stream is no longer sent to the multicast control
  blocks 224.0.0.0/24 and 224.0.1.0/24 (ST 2110-10 clause 6.5): opening a
  send session with such a destination is refused, with an error that says
  why (`SendError::ControlBlock`). The default group (239.69.x.x) is never
  in them.
- `paradiso` send: the stream's SDP, and so its SAP announcement, carries a
  media-level source filter (`a=source-filter: incl IN IP4 <group>
  <sender address>`, RFC 4570; ST 2110-10 clause 8.4). A Dante device in
  AES67 mode was seen to take and play such a stream.
- Tested: receive of 1 to 8 channels (L24, 48 kHz, 1 ms) and of L16 (1, 2
  and 8 channels) on loopback, every frame of every channel exact and none
  lost.
- `paradiso`: the PTP follower never sends Delay_Req more often than the
  master's Delay_Resp allows, up to 1588's slowest, one every 32 s (log
  5). The interval was held to log -3..3, so a master stating log 4 or 5
  was asked every 8 s. A logMessageInterval outside log -7..5 (0x7F is
  "not specified") now gives 1 s, as does a master newly followed until
  it states its own (it was 8 s for 0x7F, and the last master's
  interval was kept). Until a path delay is held, a request whose
  response is lost is retried after 1 s at most, so a lost first
  response cannot hold the lock back. The path delay (the smallest of
  the last 16 measurements) also drops measurements older than 128 s
  (`DELAY_KEPT_NS`), so at 32 s a rise is believed within about 160 s,
  not 512 s; at 8 s or faster nothing changes. At most 8 requests a
  second, as before.
- `paradiso`: the PTP follower estimates drift at Sync rates up to 128 a
  second (SMPTE ST 2059-2's fastest, log -7). It kept at most 256 Sync
  measurements, which at 128 a second span 1.99 s, under the 2 s the
  drift fit needs, so drift read `+0.00 ppm` whenever no Sync of the
  last 256 was missed. It now keeps up to 2048, so the 16 s window, not
  the count, bounds the fit at every rate. At 8 a second and slower
  nothing changes; at 16 a second the fit holds 257 measurements, one
  more than before (the window keeps one exactly 16 s old).
- `receive`: on a status line, in a second in which no packet arrived the
  margin reads `n/a`, as transit does, with no "(audio arrived late)"
  note: it was measured against the last packet before the outage and
  grew by a second each second (`margin -13226.1 ms`). Totals are
  unchanged.
- `paradiso`: a description of a stream with a changed media clock
  offset, heard from its sender while the stream is stopped (no packet
  for 1 s), is kept, the newest only, for at most 120 s
  (`anchor::STOPPED_DESCRIPTION_KEPT_NS`). If the stream's packets
  return not following the offset played by but following the kept one,
  it is re-anchored on at once (new `ReceiveEvent::ReanchoredOnReturn`,
  and `ReceiveEvent::DescriptionKeptWhileStopped` when it is kept),
  instead of holding until the next announcement. Packets that return
  following the old offset drop it. While the stream plays a changed
  description is still ignored.
- Beta 1's known issue "one packet may be counted reordered when a stream
  returns" was a true count, not a fault: a packet that arrived behind
  the one before it on the wire.

## `paradiso` 0.1.0-beta.1 and the crates released with it (2026-12-16)

What beta means. The wire behaviour and the `paradiso` command are what
testers can rely on. `paradiso-proto` and `paradiso-dns` are frozen under
semver's pre-release rules; `paradiso` and `paradiso-audio` are not
frozen until the 1.0 release candidate (see
[docs/stability.md](docs/stability.md)). The sound cards stay alpha, on
their own track. Windows is planned and not yet supported.

Released at 0.1.0-beta.1: `paradiso`, `paradiso-audio`,
`paradiso-card-bridge`, `paradiso-cli`, `paradiso-proto` (was
0.1.0-alpha.4) and `paradiso-dns` (was 0.1.0-alpha.3).

The Mac sound card's crates changed since their last releases and stay
alpha: `paradiso-card` is released as 0.1.0-alpha.5 and
`paradiso-card-layout` as 0.1.0-alpha.4.

**Breaking**, `paradiso-proto` and `paradiso-dns`, since their last
alphas: 20 public types are marked `#[non_exhaustive]`, so a `match` on
them needs a wildcard arm and a struct literal of one no longer builds
outside the crate; and `deny(missing_docs)` is on. They are frozen from
this release: a further break needs a new minor version.

### Known issues

- On a status line, while no packets arrive, the margin figure is
  meaningless, and one packet may be counted reordered when a stream
  returns.
- A new description of a stream heard while that stream is stopped is not
  used until the stream's packets return, which can add a second or two of
  silence after a sender restarts.
- Idle PTP jitter on one tested USB network adapter on Linux reads about
  200 µs with no audio flowing (3 µs with audio flowing; 0.5 µs on a
  Raspberry Pi 5's built-in port): the cause is not established.
- An Android phone's USB tether probably reads `wired` on macOS (not
  verified).

### Changes

- PTP follower: after the master's time steps by less than 50 ms, the lock
  is withdrawn after one window of 8 Syncs that all lie beyond the bound on
  the same side and within the bound of each other (it took two windows of mostly-far ones, up to 23 s at one
  Sync a second); mixed windows still need two.
- PTP follower: a lock's bound follows each window's scatter (4 x RMS, 1 to
  10 ms), by at most a factor of two a window, so a bound widened for a noisy
  link narrows again after two quiet windows in a row.
- `receive`: a transit beyond 10 s (a stream being re-anchored after its
  sender restarted) is not a transit: the status line says `transit n/a`
  for that second, and the link-offset advice ignores it.
- `ptp`, `send`, `receive` with `--grandmaster`: while listening, the line
  says which lesser clock it hears and that it will serve, not `no master`
  (`ClockStatus::lesser_heard`, new).
- `send`: packets held while the interface was away are reported as held,
  not as `failed to send`; failed means the socket refused them.
- `receive`: packets that return after the stream stopped (5 s) are counted
  as `missed while the stream was away` (`ReceiveCounts::sender_away`), not
  lost; the link-offset advice waits for settled, steady readings; the
  "firewall drops IGMP" advice is only given for a stream that stops about
  a minute in. `receive`, `send` and `ptp` hint once at a switch when wired
  PTP jitter stays above 10 µs for 60 s (Linux only; it names the switch or
  this machine's adapter).
- `paradiso card` (macOS): `input frames missing` in the status line counts
  from when the command took the card, not from when the plug-in started:
  frames another program left on the plug-in's counter no longer show as
  this run's (`CardHealth::input_missing` from `MacCard`).
- `paradiso card` (macOS), for someone who installed the command from
  crates.io: `card --help`, the "not installed" message and the README say
  that the plug-in is built and installed from a clone of the repository,
  with the commands; the "no stream to receive or send" error gives an
  example.
- `net::link_kind` on macOS: a phone tether no longer reads `Wired`. An
  iPhone on a cable with Personal Hotspot on, and the second interface it
  brings, read `Wired` (2026-12-15), so a clock of last resort would have
  served time there. `Wired` now also needs the system to list the
  interface as an Ethernet hardware port, and no sign of a tether (the
  expensive or constrained flag, a port named for an iPhone or iPad);
  anything else is `Unknown`, a port with no name and a Thunderbolt
  port itself among them. The library links the SystemConfiguration
  and CoreFoundation frameworks on macOS for this.
- PTP on macOS: a grandmaster's clock identity is the same on every run.
  macOS gave an ordinary program a placeholder for a USB Ethernet
  adapter's hardware address (as it does for Wi-Fi), so each start of
  `--grandmaster` made up a new identity: three starts, three clocks, to
  everything following it. The address is now read from the system's
  list of hardware ports (`net::hardware_address`), and is the identity
  only on a link that reads `Wired`. On any other link of a Mac (Wi-Fi,
  or a kind that could not be read) the identity is made from the
  machine's hardware UUID and the interface's name (SHA-256, locally
  administered): the same on every run, different on each Mac, and
  nothing of the card's address is in it. If the system gives nothing
  lasting, the identity is made up for the run as before, and
  `PtpService::identity_is_for_this_run_only` (new) says so; the command
  prints it once.

### Tested on hardware

On 2026-12-15, state machine kinds only:

- A one-hour unattended receive of an AVIO's stream on Linux: 3,600,013
  packets, 0 lost, 0 late, PTP locked every second, transit 0.90 to
  4.12 ms.
- The same on macOS: 3,600,034 packets, 0 lost, 0 late, transit worst
  3.38 ms.
- 0.1.0-alpha.5 installed from crates.io alone, on macOS and on Fedora.
- PTP checked against an independent implementation on a virtual link:
  it accepted Paradiso as master; Paradiso followed it; handover and
  master loss as documented. Protocol only, not accuracy.

### Fixed, not yet confirmed on hardware

- On Linux the local clock (`net::local_now_ns`, `net::LOCAL_CLOCK`) is
  now `CLOCK_MONOTONIC_RAW`, which an NTP daemon neither steps nor slews;
  it was `CLOCK_MONOTONIC`, which is slewed with the system clock. When
  chrony corrected the system clock (after a wake it is often a second or
  more wrong, removed at up to 83,333 ppm), the PTP model fitted on that
  clock moved by up to 8 % of the elapsed time: on a laptop, a lock 3 s
  after a wake was called false 4 s later, and a send held and showed
  "locking" for 18 s. Kernel receive stamps (wall clock) are brought to
  the raw clock by their age, against the wall clock read between two
  readings of the raw clock (`net::read_clocks`,
  `net::wall_stamp_to_local`); the error is what the wall clock was
  slewed by within that age (8 % of it at most, normally parts per
  million). Sleep is still noticed by `CLOCK_BOOTTIME` against
  `CLOCK_MONOTONIC`. **Breaking** for a Linux card that shares the
  library's clock: it is `CLOCK_MONOTONIC_RAW` now, and times on
  `CLOCK_MONOTONIC` (a PipeWire driver's) must be brought over. macOS
  is unchanged (`CLOCK_UPTIME_RAW`, not adjusted by NTP).
- PTP no longer claims a lock its measurements do not support. Lock is
  claimed when 6 of the last 8 Syncs lie within the lock bound of one
  another, with a path delay measured after them. The bound is 1 ms for
  the first 32 Syncs after a start, a wake, a new master or a withdrawn
  lock; a link that has not locked by then (a noisy one, such as Wi-Fi)
  gets 4 times the scatter of its last 8 Syncs, held to 1 to 10 ms, and
  locks with its jitter shown (UNVERIFIED on real Wi-Fi). Lock takes
  about 1.4 s at 8 Syncs a second and about 9 s at one a second on a
  quiet link, about 4.5 s and 33 s on a noisy one. A Sync beyond the
  bound while locked is not let pull the time; the lock is withdrawn
  when more than half of two windows of 8 in a row are beyond it. Within
  16 s of a lock, two Syncs in a row 50 ms or more off withdraw it as a
  false lock (new event `PtpEvent::LockFailed`, printed once). Before
  the first lock since a start or wake, measurements from before the
  agreeing ones, and path delays measured against them, are dropped
  rather than averaged in. This is
  the known issue of 0.1.0-alpha.5 below (suspend and resume on Linux):
  there PTP said locked with 2.3 ms and then 14 ms of jitter, and the
  measurements that did not agree drew the time given about 1 ms off for
  some 20 s after the step. The half-second step itself was most likely the
  grandmaster's own time moving: in that run the grandmaster was the
  sender, powered from the laptop's USB, and it restarted. Locking takes
  about 5 ms longer in simulation (1.385 s from 1.380 s).
- A two-step Sync whose Follow_Up was read first is no longer lost. Sync
  and Follow_Up come on different sockets (ports 319 and 320), read by
  different threads, and a Follow_Up read before its Sync was dropped:
  against another PTP implementation on a virtual link, only 83 to 88 %
  of Syncs were used, and at one Sync a second a healthy master was
  reported as sending no Sync. Up to four Follow_Ups read early are now
  kept, for 2 s each, and paired with their Sync by sender and sequence
  number; a sender's are dropped when one of its Syncs pairs.

## `paradiso` 0.1.0-alpha.5 and the crates released with it

Pull requests merged since 0.1.0-alpha.4:
#1, #3 to #24, #27 to #34, #36 and #37. Among them: sleep handling (#21,
#24), the bench tool (#22), `paradiso-dns` fixes (#23), interface loss
(#27, #34), Windows groundwork (#28), release machinery (#29),
late-packet counting (#30), hostile input (#31), make before break and
unambiguous names (#32), documentation for testers (#33), the card
bridge through the `CardHost` trait (#20) and its recovery after sleep
and interface loss (#37).

### Tested on hardware

On one Linux laptop, one Mac, one Dante device in AES67 mode (an
Audinate AVIO) and wired switches:

- An 8-hour receive of the AVIO's stream on Linux: no packet lost or
  late, PTP locked throughout.
- The bench tool's standard plan between Linux and macOS over a wired
  link: every step passed.
- The AVIO's analog output playing a stream sent from Linux: clean, with
  a peak latency of 1.3 ms shown by Dante Controller.
- On macOS, the sound card recovering after the Mac slept and after its
  network adapter was pulled for 40 s.
- On Linux, a cable pull while sending and while receiving: held, then
  sending or playing again within seconds of the cable's return, PTP
  locked again, the time away reported as missed and not as lost.
- On Linux, a receive across the sender's power cycle, which was also a
  change of PTP grandmaster: the new grandmaster followed and locked, the
  stream playing again when it returned.

### Known issues

- Suspend and resume on Linux while receiving recovers by itself, but
  not cleanly. Seen once (a 19 s suspend): PTP reported itself locked
  within seconds of the wake to a time about half a second wrong, stepped
  to the right time some 20 s later, and took about a minute more to
  remove the last millisecond. Playback was held or silent meanwhile, not
  mistimed. Suspend while sending is not yet tested. Fixed on `main` (see
  Unreleased), not yet confirmed on hardware.
- After a sender's power cycle the packets it did not send can be counted
  as lost, and one status line can advise a larger link offset that is
  not needed.

### Not yet tested

- RAVENNA devices, and any other maker's AES67 devices.
- Windows on a real machine (Windows is planned, not yet supported).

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
- After an interface returns (#34): a receive takes the first packet
  as the new sequence reference (before, every packet was counted
  reordered for several seconds); a send whose sockets still fail a
  second later reopens them, retrying 1 s doubling to 30 s
  (`link::RETRY_FIRST_NS`, `link::RETRY_LONGEST_NS`; counted by
  `SendSession::reopen_attempts`, `reopen_failures`, `reopen_failure`);
  the PTP service sets its sending interface again
  (`PtpService::interface_resets`, `interface_reset_failures`). New API,
  additive. The reopening is a fallback, not yet needed on hardware.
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
- `paradiso card` (macOS): the status line says `interface away` for
  feeds and sends whose interface is away, and shows names escaped
  (#37).
- Windows: builds in CI; never run.

### `paradiso-card-bridge` 0.1.0-alpha.5 (first release)

On the sound cards' own track (see the README); its version follows the
workspace's.

- The bridge between a virtual sound card and the network: a host adds
  and removes streams while audio runs.
- The card is taken through a trait, `CardHost` (#20), so a card on
  another system can run on the same `Bridge<H>`; `Owned<H>`,
  `line::Reattach`, `OwnError`, `CardError`; on macOS `MacCard`,
  `MacBridge`, `MacOwned`. A fake card for tests behind `test-support`.
- Recovery (#37): a feed refused because PTP was not locked is tried
  again once PTP locks (before, it stayed silent after a sleep); a
  failed join is retried 1 s doubling to 30 s; a feed whose interface
  is away is kept, so the library's rejoin works.

### `paradiso-card` 0.1.0-alpha.4 (was 0.1.0-alpha.3)

- Published from `macos-driver/`, at the version the bridge and the
  command pin. macOS only.

### Not published

- `paradiso-bench` (`publish = false`), new: two machines test each
  other's PTP, sending and receiving, and write one report. Its standard
  plan has passed between Linux and macOS (see "Tested on hardware").
- `paradiso-card-layout` stays at 0.1.0-alpha.3, not republished.
- The Mac sound card's own bench example (`macos-driver`, #36) leaves
  out a sample whose two reads were held apart.

## Earlier

Releases up to 0.1.0-alpha.4 are described in "The long form, release
by release", below.

## The long form, release by release

Moved here from the README's "Changes" section on 2026-12-19, unchanged but for these headings. It is the item-by-item account the sections above summarise, and the only account of 0.1.0-alpha.4 and earlier changes it lists. Its links to `CHANGELOG.md` point at this file.

Older entries below use the names of their time (`paradiso`, `paradiso-proto`,
`paradiso-dns`, `paradiso-audio`, the `paradiso` command); the names are
listed under "Renamed" in [CHANGELOG.md](CHANGELOG.md).

### 0.1.0-beta.7

What changed in 0.1.0-beta.7 (see [CHANGELOG.md](CHANGELOG.md); `anyway-dns` moves to 0.1.0-beta.4 for its dependencies and MSRV only, `anyway-ptp-servo` is a dependency of `anyway-stream` now, and the Mac card crates are unchanged):

- Added: PTP hardware timestamps on Linux, on by default where the card
  allows (`--ptp-hardware-timestamps auto|off|required`), and steering the
  card's clock (`--ptp-steer-card-clock`, opt-in) (#128).
- Added: `anyway-ptp-servo`, a PI and a Kalman servo behind one trait,
  with a simulator and linuxptp log replay (#129).
- Added: `anyway phc sys`, `gnss` and `offset`, in the roles of phc2sys
  and ts2phc (Linux), and `anyway_stream::phc_tools` (#144).
- Added: `anyway ptp query`, read-only PTP management GETs (#143).
- Added: `Input::probe` in `anyway-stream-audio` (#145).
- Added: TS-DF on receive (`ReceiveCounts::ts_df_ns`,
  `anyway_stream_proto::ts_df`), and the 125 µs sender timing asserted in
  CI (#147).
- Added: `anyway_stream_proto::ptp::quality`, the clock quality shared
  across the Anyway programs (#137).
- Changed: PTP management answers go to the request's port; NULL SET and
  COMMAND are answered; a slave-only clock reports clockClass 255
  (#140, #141).
- Changed: SAP sessions are held for ten of their sender's intervals
  (#139).
- Fixed: a variance that cannot be stated is 0xFFFF; Android takes the
  Linux clock path; `anyway doctor` names the leader Anyway would follow
  (#137).
- Changed: MSRV 1.95, and dependency updates (#142).
- Added: docs/network-guide.md (#146).
- Changed: CI on pull requests runs a short suite; main and nightly the
  full one (#148, CI only).
- **Breaking** for code that needs them to be unwind-safe only:
  `PtpService` and `SendSession` are no longer `UnwindSafe` or
  `RefUnwindSafe` (#128).

### 0.1.0-beta.6

What changed in 0.1.0-beta.6 (see [CHANGELOG.md](CHANGELOG.md); `anyway-dns` moves to 0.1.0-beta.3 for iOS, and the Mac card crates are unchanged):

- Added: PTP management GET answered, read-only (IEEE 1588-2019 clause
  15), `--ptp-management off`; `--aes67-defaults` and
  `PtpProfile::Aes67Defaults` (#122).
- Changed: the first PTP master must qualify (two Announces) before it is
  followed, and the Announce receipt time-out has a random part (#122).
- Added: PTP controls from SMPTE ER 1009: a takeover needs two worse
  Announces, a grandmaster allow-list and a step guard (both off by
  default), and more counters in `ClockStatus` (#123).
- Changed: PTP domains 128 to 255 are refused under the AES67 profile too;
  every `ts-refclk` line of a description is read (#121).
- Changed: a sent description writes `c=` in the media section as well as
  the session (#124).
- Added: `anyway receive` takes every leg of a stream sent twice
  (ST 2022-7), `--secondary-interface`, `--primary-only`,
  `--redundancy-class` (#113).
- Added: `anyway-stream-proto` builds with no standard library (#112) and
  holds the describe server's protocol, `describe` (#116).
- Fixed: musl builds (#117); the library crates build for iOS (#125).
- **Breaking** for code that casts it to an integer only:
  `PtpProfile::St2059_2 as u8` is 2 (was 1) (#122).

### 0.1.0-beta.5

What changed in 0.1.0-beta.5 (see [CHANGELOG.md](CHANGELOG.md); `anyway-dns` and the Mac card crates are unchanged):

- **Breaking** on the wire: PTP version 2.1 (IEEE 1588-2019) is now sent
  by every PTP clock by default: `card`, the card bridge and
  `PtpService::start` too (they sent 2.0). At 2.1 controlField is 0.
  `--ptp-minor-version 0` (which `card` now takes) or
  `ptp_minor_version = 0` sends 2.0. Each command says which version it
  sends. 2.0 and 2.1 are both heard as before (#100).
- Added: SMPTE ST 2110-30 descriptions: traceable time, channel order,
  timestamp mode, levels A to CX and the ST 2059-2 follower profile (#101).
- Added: `send --serve-sdp` serves a stream's description over HTTP and
  RTSP and lists it as a RAVENNA session (#109).
- Added: a clock's priority1 changed while it runs
  (`PtpService::set_priority1`), for pinned clocks (#110).
- Fixed: every serving clock takes a lasting identity from the network
  card, Windows included (#111); the link kind is read on Windows (#106).
- Fixed: `anyway` stops on SIGTERM and SIGHUP as on Ctrl-C (#108).

### 0.1.0-beta.4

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

### 0.1.0-beta.3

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
  ms over a full 120 s history). See [docs/how-it-works.md](docs/how-it-works.md), "Synchronisation failure".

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

### 0.1.0-beta.2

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
  (ST 2022-7, `ReceiveSession::start_redundant`; see [docs/st2022-7.md](docs/st2022-7.md)). Groundwork, not reachable by users: an SRTP transform with
  key management (feature `srtp`, off by default).
  `fuzz/` has a `cargo fuzz` target for each network parser.

### 0.1.0-beta.1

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
  since 0.1.0-alpha.5 are listed in this file.

### 0.1.0-alpha.4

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

### 0.1.0-alpha.5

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

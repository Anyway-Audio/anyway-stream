# Robustness against the network

Paradiso is for a trusted LAN: anyone on it can announce streams, forge
PTP and multicast DNS, and send audio, and the protocols give no way to
tell a forged packet from a real one. What it does promise is that no
packet, however malformed, makes it panic, and that nothing it holds
because of the network grows without bound. This page lists the readers
of network bytes, the tables the network fills, and the bound of each.
Long fuzzing of every reader is a 1.0 gate (P-1-09), not done yet.

## The readers

Each is fed, in a normal test, every cut of a real message, lengths and
counts that promise more than is there, the largest values its fields
hold, and a few thousand random changes from a fixed seed (no fuzzing
framework). None panics; each refuses with a typed error or reads.

| Reader | What it reads | Tests |
|---|---|---|
| `paradiso_proto::rtp::RtpPacket::parse` | RTP header, CSRCs, extension, padding | `paradiso-proto/tests/hostile.rs`; `receiver::tests::hostile_packets_are_refused_or_taken_without_a_panic` |
| `paradiso_proto::sap::SapPacket::parse` | SAP header, origin, authentication, payload type | `paradiso-proto/tests/hostile.rs` |
| `paradiso_proto::sdp::Sdp::parse`, `Sdp::streams` | session descriptions | `paradiso-proto/tests/hostile.rs` |
| `paradiso_proto::ptp::parse` | PTPv2 header and the five messages used | `paradiso-proto/tests/hostile.rs`; `follower::tests::hostile_timestamps_do_not_panic` |
| `paradiso_proto::rtsp::Response::parse` | RTSP DESCRIBE responses | `paradiso-proto/tests/hostile.rs` |
| `paradiso_dns::Message`, `paradiso_dns::wire` (also `paradiso_proto::dns`) | DNS and mDNS messages, names and compression | `paradiso-dns/tests/hostile.rs`, `responder_fuzz.rs`, `allocation.rs` |
| `paradiso-bench` control lines (`wire::Request`, `wire::Reply`) | the bench tool's own protocol | `wire::tests::hostile_lines_are_refused_without_a_panic`, `random_changes_to_every_line_are_read_or_refused` |

What reading one message sets aside is at most 64 bytes per input byte
plus 8 KiB for the readers in `paradiso-proto` (counted by a test
allocator), and is stated per message in `paradiso-dns`'s README for DNS.

## The limits

| What | Bound | At the bound | Why this number |
|---|---|---|---|
| SDP media sections | `sdp::MAX_MEDIA` = 16 | description refused | AES67 uses 1, 2 with ST 2022-7; each copies the name |
| SDP session name | `sdp::MAX_NAME_LEN` = 1024 bytes | description refused | device names are tens of bytes (Dante's at most 31) |
| SDP sample rate | `sdp::MAX_SAMPLE_RATE` = 384 kHz | stream left out, and said | RAVENNA's DXD rates are 352.8 and 384 kHz; AES67 uses 44.1 to 96 kHz |
| Receive buffer of a stream | `sdp::MAX_RING_BYTES` = 64 MiB of samples (`sdp::ring_bytes`: a second, rounded up to a power of two frames, 4 bytes a channel) | stream left out, and said; a hand-made `StreamInfo` is refused by `ReceiveSession` | 256 channels at 48 kHz, 128 at 96, 64 at 192, 32 at 352.8 or 384 |
| SDP packet time | 1 frame to 1 s | 1 ms taken instead | a frame count is added to 32-bit values |
| Received channels | `receive_session::MAX_CHANNELS` = 256 | receive refused | the ring is rate x channels |
| RTSP description | 64 KiB, 2 to 3 s for the whole exchange | fetch fails | a description is a few KiB |
| SAP sessions | `discovery::MAX_SESSIONS` = 1024 | new one dropped and counted; held ones still refresh | far more than a LAN announces |
| SAP description bytes | `discovery::MAX_DIRECTORY_BYTES` = 4 MiB | new one dropped and counted; a new version of a held session that does not fit is dropped and counted, and the old version removed (`Event::Removed`) | 1024 real descriptions take under 2 MiB; datagram-sized ones would take 80 MiB |
| SAP session lifetime | `discovery::EXPIRY_NS` = 300 s unheard | removed | announcements repeat about every 30 s |
| RAVENNA sessions, DNS-server browse | `ravenna::MAX_ENTRIES` = 1024 | new one dropped and counted | as SAP |
| RAVENNA host addresses, DNS-server browse | `ravenna::MAX_HOSTS` = 1024; only hosts a session is at, forgotten with the last | dropped and counted | never more hosts than sessions |
| mDNS browse state | `BrowseLimits` (3.46 MB at the defaults) | see `paradiso-dns` README | stated there |
| mDNS responder state | `ResponderLimits` (428 432 bytes at the defaults) | see `paradiso-dns` README | stated there |
| PTP foreign masters | 16 | an unqualified one heard longest ago goes first; a qualified one only if all are | a LAN has a few masters |
| PTP records kept | 64 s after the last Announce | forgotten | four of the profile's longest intervals |
| PTP clocks waited for before serving | 16 | the one heard fewest times goes | as foreign masters |
| PTP masters barred for sending no Sync | 16, remembered 10 min after a bar ends; 10 s, doubling on a repeat, at most 60 s | the bar ending (or ended) soonest gives way | rarely more than one |
| Late Sync stamps said | one `PtpEvent::LateSyncStamps` per 10 s at most | the ones between are counted into the next; `ClockStatus::late_sync_stamps` counts every one | a loaded machine would otherwise say it 8 times a second |
| PTP signs of an identity twin | 2 (`CLASH_EVIDENCE`) | oldest dropped | only "two within 4 s" is asked |
| PTP Sync samples, delays, gaps | 2048 (and 16 s: 16 s of Syncs at 128 a second, ST 2059-2's fastest), 16, 4 | oldest dropped | the fit's window |
| PTP events kept | 64 | oldest dropped, gap shown in the sequence | readers poll often |
| PTP Syncs measured | only the trusted stream (sequenceIds rising by one, or by up to 16 when Syncs were lost, or one of the last 32 not yet heard): trusted once heard alone, with no Sync of any other numbering, for 4 Syncs and 17 intervals; then twice the rate stated, or while uncontested twice the rate it keeps if faster, 4 at once, at most 256 a second; while contested twice the rate stated (twice a second if none is stated: a master stating once a second but sending 8 is then measured at 2 a second); a new master's first 3, once; one mode and interval, a change taken after 1 s and 8 alone | refused and counted (`syncs_refused`) | a device may state one interval and keep another; Syncs of other origin, however numbered, are not measured while the master's come |
| PTP Sync streams told apart | 4; the trusted one is kept, then one quiet for 17 intervals gives way, else the newest of the shortest runs | the stream given way is heard afresh | a stream begun before many new ones keeps its place |
| PTP Sync outliers while locked | 4 times the fit's scatter, at least 250 µs, at most the lock bound | kept out of the fit and counted (`sync_outliers`); the gate opens (those held go into the fit, and it stays open until 8 in a row are within it) on 8 or more in a row beyond it over 1 s, or on 8 of the last 16 beyond it on one side over 1 s | software timestamps on a wired link scatter by tens to a few hundred µs; a step or ramp within the lock bound is followed as before the gate, also with Syncs of other origin between the master's |
| PTP path delay | -1 ms to 10 ms, answer within 1 s of its request | not used, counted (`delay_resps_refused`) | one way across a LAN is under a ms to a few; 10 ms is the widest lock bound |
| PTP path delay change | the lock bound (1 ms by default) from the delay the lock stands on; at most one in 10 s | lock withdrawn, `PtpEvent::PathDelayChanged`, relocked; within 10 s of one, the delay the lock stands on is kept | the time given never moves by it unannounced |
| PTP grandmaster changes of one master | reported when named in 2 Announces in a row, at most once in 10 s | the report waits: the old grandmaster is reported one announce interval more, and a second change within 10 s up to 10 s late; the master's Syncs are measured all along, so its time is followed at once | each report is a new session version of every stream sent |
| PTP Delay_Reqs answered when serving | 128 a second and 32 at once per requester (port identity); 256 a second and 64 at once per address they come from; 1024 a second and 256 at once in all; 64 requesters' and 64 addresses' rates kept | unanswered, counted (`delay_reqs_refused`) | ST 2059-2's fastest Delay_Req rate is 128 a second |
| PTP arrivals | the service's interface, by index (Linux and macOS; Windows does not say, and there it is not checked), with `IP_MULTICAST_ALL` off on Linux; with `PtpConfig::on_link_only` (`--ptp-on-link-only`, off by default) also a source on a subnet of the interface's addresses as they are now, or link-local (only link-local while the interface holds no address; not checked where the system does not list the interface) | not heard, counted (`off_link_discarded`) | off by default because AES67 lets a master be routed from another subnet, and a device on a link-local address beside a host with a DHCP one is common |
| RTP sequence numbers remembered | 1024 | overwritten | duplicate or late |
| Bench control line | 4096 bytes, 96 fields, 400-byte texts | line refused | stated in `wire.rs` |

Nothing above is held or changed on an audio thread: the readers that
feed tables run on the threads that receive SAP, DNS and PTP, and the
receive thread's per-packet state is fixed in size when the stream
starts.

Streams left out for a limit are not dropped without a word:
`Sdp::left_out` gives them, `StreamEvent::LeftOut` says each once per
session version, `Browser::left_out` counts them, and `paradiso
discover` prints them marked `!` with the limit passed.

## Text from the network on a terminal

Names and other text from the network (SDP `s=` and clock values, RAVENNA
session names, RTSP reasons, DNS names, and errors that quote what they
read) are shown escaped by every `Display` of the library and every line
the command prints: `paradiso_proto::text::shown` writes C0, DEL and C1
characters (the 8-bit CSI, U+009B, among them), the bidirectional
embeddings, overrides, isolates and marks (U+202A to U+202E, U+2066 to
U+2069, U+200E, U+200F, U+061C), the line and paragraph separators, and
the characters that print as nothing, so that two different names do
not print alike (the soft hyphen U+00AD, U+180E, zero-width space,
non-joiner and joiner U+200B to U+200D, U+2060 to U+2064, the byte order
mark U+FEFF, the tags U+E0000 to U+E007F, the variation selectors U+FE00
to U+FE0F and U+E0100 to U+E01EF, so an emoji's presentation selector
too) as `\u{..}`, and a backslash as `\\`. DNS names use their own
escaping (`\DDD`) for the same characters. Other look-alikes (Latin a
and Cyrillic a) are not told apart: the origin address is printed with
each name for that. The text is kept as it came: `--receive NAME`
matches a plain part of the name, the raw name, or the escaped form
`discover` printed, so a stream whose name holds an escape is chosen by
copying what was printed. A name that is exactly the text (raw or
escaped, ignoring case) wins; otherwise, if more than one stream
contains the text, `--receive` refuses and lists them, escaped, each
with the address it came from; `NAME@ADDRESS` picks the sender, read so
only when no stream is named exactly the whole text (a stream named
`Desk@192.0.2.1` is chosen by that name). One stream found both by SAP
and as a RAVENNA session (same sender, group, port and format) is one
choice, described from SAP. Never the first of different streams
(`Browser::choose`; `Browser::find` gives `None` then, and `paradiso
card` says so once for the receive). It chooses among what has been heard when one first matches: a
second sender of the name not heard yet is not known. Card channel
names made from a stream's name turn these characters into spaces, and
a channel name given in a mapping with one is refused.
The bench tool's control lines carry printable ASCII only. Text that is
not from the network, and numbers (PTP identities, addresses), are shown
as they are.

## Where one host can push out another's state

Where a table is full, the entries already proven are kept: SAP sessions
already held still refresh, a RAVENNA session held keeps its place, a
qualified PTP master is not pushed out by masters heard once, and the
mDNS browser displaces only instances that hold nothing but their PTR.
What cannot be avoided on a network where the origin of a packet is not
known:

- A host can fill the SAP directory (1024 sessions or 4 MiB) with
  sessions of forged origins for 300 s; a real session first announced
  meanwhile is not listed. The count of dropped sessions shows it.
- A clock first heard during a flood of Announces from new identities is
  pushed out before its second Announce, so it cannot qualify until the
  flood stops.
- A packet stream from a second sender to a stream's group is counted
  (`other_senders`) and, after 50 in a row with nothing from the first,
  taken for its successor. A description with `source-filter` (or the
  receiver's `only_from`) refuses other senders.
- PTP has no authentication: a forged Announce of a better clock is
  followed once it qualifies (two Announces within four of its
  intervals) and, while the master followed is healthy, only once its
  first Sync is measured (make before break, below). A better identity
  heard once displaces nobody, and one that announces without Syncs
  displaces nobody either: it waits, the master's lock kept, until its
  Syncs are found missing (below), and is barred. A stray better clock
  announcing every 7 s and never syncing costs a follower nothing in 600 s
  (it was 136 s unlocked with switching at qualification, 570 s before
  the Sync rule). A forged better clock that also sends Syncs is
  followed. With no master followed, the first heard is followed. The only master
  heard that sends no Sync keeps every follower unlocked for as long as
  it announces: a forged one, alone, stops the network's time. One that
  sends forged Syncs is followed.
- A host on the LAN that sends PTP in the master's name cannot be
  stopped: PTP is unauthenticated, and nothing tells its Syncs,
  Follow_Ups and Delay_Resps from the master's. What Paradiso does is
  bound what it can pull, keep honest steps followed, and say when the
  master is contested. Only one stream of Syncs is measured: the one
  heard alone, with no Sync of another numbering, for 4 Syncs and 17
  Sync intervals (2.1 s at 8 a second). A second stream, Syncs
  numbered at random, or 8 Syncs in a second numbered as ones already
  heard are said (`PtpEvent::MasterContested`, once a minute;
  `ClockStatus::master_contested`). Tested, over 60 s, with the master's
  Syncs coming and its stream trusted first: Syncs of another host at 1
  or 31 to each of the master's, numbered as a stream of their own or at
  random, at a fixed offset (-0.9 to 0.9 ms) or walking away at
  100 µs a second, are not measured; the lock holds throughout and the
  time given stays within 25 µs of the master's (the test link's jitter is
  20 µs). Syncs numbered as the master's next and
  sent before them withdraw the lock within 1 s (8 copies) and keep it
  withdrawn while they come; within 25 µs until then. With the other
  host there from the first Sync, no lock is claimed (60 s tested); once
  it stops, the master is followed. When the master's own Syncs stop
  for 17 intervals, another host's are heard alone, as a master restarted
  would be, and followed: the time given may then be anything that host
  sends. Once the master's Syncs come again, 4 of them make a second
  stream: the master is contested, what was measured is dropped, and the
  lock is withdrawn (tested: the time given was off the master's by more
  than 25 µs while locked only from 2.1 s after the stop to 1 s after its
  Syncs came again); nothing is measured while both come. This can happen again
  each time the master's Syncs stop for 17 intervals. A network that
  delivers 8 or more Syncs a second twice keeps the lock withdrawn the
  same way. Under two streams at once, the master's is measured at
  twice the rate it states: a master stating once a second but sending
  8 is measured at 2 a second (4 at once), and keeps its lock (tested).
  A path delay out of bounds is refused, and one that moves by more than
  the lock bound withdraws the lock and is said. A host that sends in
  the master's name and stops the master's own Syncs reaching this
  machine is followed.
- The grandmaster's quality (`GrandmasterQuality`: the traceability and
  timescale flags, the UTC offset, clockClass, clockAccuracy, timeSource)
  is what the master's Announces say. A forged Announce under the
  master's identity can set all of it, the traceability flags included:
  PTP is unauthenticated. "Traceable" in a sender's description is only
  as trustworthy as the PTP domain it was learned from.
- Messages that came in on another interface are not heard (Linux and
  macOS; Windows does not say which interface, so there they are). By
  default a host on the same link but another subnet, or one routing PTP
  onto the link, is heard; `--ptp-on-link-only` stops those (not a host
  that takes an address on the link's subnet or a link-local one).
- Delay_Reqs with a spoofed source address are limited only by the
  total (1024 a second): each address's own limit is keyed by an
  address the sender chooses.

## Changing master: make before break

A better master that qualifies while the master followed is healthy
(its Syncs measured, none overdue) is not followed at once. It waits,
and the master followed stays the parent (`Status::master`,
`grandmaster`) and keeps its lock, until the better one's first Sync is
measured (for a two-step master, its first Sync with its Follow_Up).
Then the better one is followed, measured afresh from that Sync (one
resync, as before), and locked after 8 Syncs and a delay exchange: at
the media profile's 8 Syncs a second about 1 s after its first Sync, at
1 a second about 8 s. Only the best one waits; a better still replaces
it. If its Syncs do not come by the rule below (8 intervals after it
qualified, at least 2 s, then an Announce and a window: 9 to 11 s at
1 s Announces) it is barred as below, the lock on the master followed
never dropped. If the master followed goes meanwhile (its Announces
stop, or its Syncs are found missing), the one waiting is followed at
once. A master that is not healthy, or none, is replaced as before, at
qualification.

IEEE 1588-2008 makes the new master the parent at the state decision
(the port goes UNCALIBRATED, then SLAVE once it has synchronised;
9.2.5, 9.3.5, TO VERIFY): the parent data set changes at once and the
port claims no lock meanwhile. Here the parent reported stays the old
master until the switch, a deliberate difference: a clock reported as
parent that has sent no Sync gives no time, and the old one still does.

## A master that announces but sends no Sync

A master is followed on its Announces. If its Syncs (or the Follow_Ups
that give their times) never come, or stop while it goes on announcing,
it gives no time: before, the follower kept it, and kept saying it was
locked on its last fit, for as long as the Announces came.

A Sync is overdue 8 Sync intervals after the last one measured: the
interval the master states (held to the media profile's 62.5 ms to 2 s),
or the longest of its last four gaps up to 2 s; 1 s before its first
Sync; and at least 2 s. If an Announce of it comes after that, and still
no Sync two intervals (at least 1 s) later, its Syncs are said not to
come: `PtpEvent::NoSync`, counted in `ClockStatus::no_sync`. From then
on no time is given from it and no lock is claimed, until a Sync is
measured. At the profile's 8 Syncs a second and Announces once a second
that is 3 to 4 s after the last Sync; for a master that never sends
one, 9 to 11 s after it was first followed. What happens next depends
on whether another master is there:

- No other qualified master is known (`NoSync { barred_ns: None }`):
  it is not barred and is still followed, its last fit held. Nothing
  serves in its place while it announces, not even a clock of last
  resort: barring the only grandmaster would be worse than the gap. The
  first Sync measured locks again at once if it came within 16 s of the
  last one (the fit's window, `WINDOW_NS`), joined to the time given
  before by the usual rule (a slew of up to 1 ms, no new generation).
  After a longer gap the fit starts afresh and locks after eight Syncs,
  as on first following it.
- Another qualified master is known (`NoSync { barred_ns: Some(..) }`):
  that one is followed at once, and this one barred: 10 s, doubling each
  time it is barred again within 10 minutes of its last bar ending, up
  to 60 s. While barred its Announces are not followed, do not count
  towards qualifying, and do not hold back a clock that could serve;
  then it is heard afresh, and must qualify before it displaces anyone.

A master whose Syncs and Announces stop together has gone, and is lost
at the Announce receipt time-out exactly as before (6 s at 1 s); one
back from an outage sends its Sync soon after its first Announce and is
kept.

A serving Paradiso sends the Follow_Up of every two-step Sync, as IEEE
1588-2019 7.3.8.3 requires of a Sync flagged two-step, stamped with the
middle of its send call. A send that took over 200 µs
(`ordinary_clock::LATE_SEND_NS`) gives a stamp that may be off by up to
half of it; it is sent all the same, and counted
(`ClockStatus::late_sync_stamps`) and said (`PtpEvent::LateSyncStamps`,
at most every 10 s), so a host sees it. A Paradiso follower takes such a
time like any other: once locked, one beyond the lock's bound (1 ms, or
wider where the scatter is wider) does not pull the time given, and
counts towards withdrawing the lock (as for any outlier); before
locking, it enters the fit unless 50 ms or more off. These rules are
unchanged. Before, such a Follow_Up was withheld (up to three in a row,
then one stamped if its send took at most 1 ms, never if slower): the
two-step flag had already promised it, standard followers discarded the
Sync, and a machine whose every send took over 1 ms left its followers
saying `NoSync`.

The numbers (8 intervals; 10 s to 60 s; 10 minutes) are for the
owner to confirm (release gate P-B-21).

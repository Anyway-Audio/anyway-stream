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
| SDP sample rate | `sdp::MAX_SAMPLE_RATE` = 192 kHz | stream left out | receivers size buffers by it; AES67 uses 44.1 to 96 kHz |
| SDP packet time | 1 frame to 1 s | 1 ms taken instead | a frame count is added to 32-bit values |
| Received channels | `receive_session::MAX_CHANNELS` = 256 | receive refused | the ring is rate x channels |
| RTSP description | 64 KiB, 2 to 3 s for the whole exchange | fetch fails | a description is a few KiB |
| SAP sessions | `discovery::MAX_SESSIONS` = 1024 | new one dropped and counted; held ones still refresh | far more than a LAN announces |
| SAP description bytes | `discovery::MAX_DIRECTORY_BYTES` = 4 MiB | new one dropped and counted | 1024 real descriptions take under 2 MiB; datagram-sized ones would take 80 MiB |
| SAP session lifetime | `discovery::EXPIRY_NS` = 300 s unheard | removed | announcements repeat about every 30 s |
| RAVENNA sessions, DNS-server browse | `ravenna::MAX_ENTRIES` = 1024 | new one dropped and counted | as SAP |
| RAVENNA host addresses, DNS-server browse | `ravenna::MAX_HOSTS` = 1024; only hosts a session is at, forgotten with the last | dropped and counted | never more hosts than sessions |
| mDNS browse state | `BrowseLimits` (3.46 MB at the defaults) | see `paradiso-dns` README | stated there |
| mDNS responder state | `ResponderLimits` (428 432 bytes at the defaults) | see `paradiso-dns` README | stated there |
| PTP foreign masters | 16 | an unqualified one heard longest ago goes first; a qualified one only if all are | a LAN has a few masters |
| PTP records kept | 64 s after the last Announce | forgotten | four of the profile's longest intervals |
| PTP clocks waited for before serving | 16 | the one heard fewest times goes | as foreign masters |
| PTP masters barred for sending no Sync | 16, 60 s each | the bar ending soonest gives way | rarely more than one |
| PTP signs of an identity twin | 2 (`CLASH_EVIDENCE`) | oldest dropped | only "two within 4 s" is asked |
| PTP Sync samples, delays, gaps | 256 (and 16 s), 16, 4 | oldest dropped | the fit's window |
| PTP events kept | 64 | oldest dropped, gap shown in the sequence | readers poll often |
| RTP sequence numbers remembered | 1024 | overwritten | duplicate or late |
| Bench control line | 4096 bytes, 96 fields, 400-byte texts | line refused | stated in `wire.rs` |

Nothing above is held or changed on an audio thread: the readers that
feed tables run on the threads that receive SAP, DNS and PTP, and the
receive thread's per-packet state is fixed in size when the stream
starts.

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
  followed. A master that announces and sends no Sync is now dropped
  and barred (below); one that sends forged Syncs is followed.

## A master that announces but sends no Sync

A master is followed on its Announces. If its Syncs (or the Follow_Ups
that give their times) never come, or stop while it goes on announcing,
it is unusable: before, the follower kept it, and kept saying it was
locked on its last fit, for as long as the Announces came.

Now a Sync is overdue 8 Sync intervals after the last one measured: the
interval the master states (held to the media profile's 62.5 ms to 2 s),
or the longest of its last four gaps up to 2 s; 1 s before its first
Sync; and at least 2 s. If an Announce of it comes after that, and still
no Sync two intervals (at least 1 s) later, the master is dropped:
`PtpEvent::NoSync`, counted in `ClockStatus::no_sync`, no time given
from it, no lock claimed. It is barred for 60 s (its Announces are not
followed, do not count towards qualifying, and do not hold back a clock
that could serve), and the election moves on to the best other qualified
clock, or to serving by the usual rules (a clock of last resort still
serves at priority 255/255). At the profile's 8 Syncs a second and
Announces once a second that is 3 to 4 s after the last Sync; for a
master that never sends one, 9 to 11 s after it was first followed.

A master whose Syncs and Announces stop together has gone, and is lost
at the Announce receipt time-out exactly as before (6 s at 1 s); one
back from an outage sends its Sync soon after its first Announce and is
kept. The numbers (8 intervals, 60 s) are for the owner to confirm
(release gate P-B-21).

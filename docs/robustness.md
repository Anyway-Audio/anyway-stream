# Robustness against the network

Anyway Stream is for a trusted LAN: anyone on it can announce streams, forge
PTP and multicast DNS, and send audio, and the protocols give no way to
tell a forged packet from a real one. What it does promise is that no
packet, however malformed, makes it panic, and that nothing it holds
because of the network grows without bound. This page lists the readers
of network bytes, the tables the network fills, and the bound of each.
Long fuzzing of every reader is a 1.0 gate (P-1-09), not done yet.
The network's part (switches, ports, QoS, edges) is in [network-guide.md](network-guide.md).

## The readers

Each is fed, in a normal test, every cut of a real message, lengths and
counts that promise more than is there, the largest values its fields
hold, and a few thousand random changes from a fixed seed (no fuzzing
framework). None panics; each refuses with a typed error or reads.

| Reader | What it reads | Tests |
|---|---|---|
| `anyway_stream_proto::rtp::RtpPacket::parse` | RTP header, CSRCs, extension, padding | `anyway-stream-proto/tests/hostile.rs`; `receiver::tests::hostile_packets_are_refused_or_taken_without_a_panic` |
| `anyway_stream_proto::sap::SapPacket::parse` | SAP header, origin, authentication, payload type | `anyway-stream-proto/tests/hostile.rs` |
| `anyway_stream_proto::sdp::Sdp::parse`, `Sdp::streams` | session descriptions | `anyway-stream-proto/tests/hostile.rs` |
| `anyway_stream_proto::ptp::parse` | PTPv2 header and the five messages used | `anyway-stream-proto/tests/hostile.rs`; `follower::tests::hostile_timestamps_do_not_panic` |
| `anyway_stream_proto::rtsp::Response::parse` | RTSP DESCRIBE responses | `anyway-stream-proto/tests/hostile.rs` |
| `anyway_dns::Message`, `anyway_dns::wire` (also `anyway_stream_proto::dns`) | DNS and mDNS messages, names and compression | `anyway-dns/tests/hostile.rs`, `responder_fuzz.rs`, `allocation.rs` |
| `anyway_link_core::wire::Message::read`, `rtcp::read_nacks` | a link's own messages and its requests for lost packets | in Anyway Base: the crate's own tests (every cut, random bytes) and the fuzz target `link` |
| `anyway-bench` control lines (`wire::Request`, `wire::Reply`) | the bench tool's own protocol | `wire::tests::hostile_lines_are_refused_without_a_panic`, `random_changes_to_every_line_are_read_or_refused` |

What reading one message sets aside is at most 64 bytes per input byte
plus 8 KiB for the readers in `anyway-stream-proto` (counted by a test
allocator), and is stated per message in `anyway-dns`'s README for DNS.

## Two-leg receive (ST 2022-7)

`ReceiveSession::start_redundant` merges two to four legs. The merger
checks that packets are well formed and not handed on twice; it does not
tell a lying leg from an honest one, and the two networks must both be
trusted. What a lying leg can still do (the merger module's own list;
`Disagreement::Stop` turns byte disagreements into a stop, and only
authenticated audio defends fully):

- Carry the stream ahead, up to the ring in one step or further by
  chained steps, so that the honest leg's packets come behind the stream
  and, past the ring, are stale. The honest leg then no longer delivers
  the stream, and the liar may take it anywhere, for the rest of the
  session, while the honest leg is healthy.
- Substitute audio with copies that come first.
- Take the stream elsewhere while the honest leg is down.

Redundancy therefore protects against loss, not against a hostile host on
either network: a second leg on a shared or less trusted network lets
that network take over the stream.

Each leg also takes only packets sent to its own address or group where
the system says where a datagram was sent: on Linux and macOS. On
Windows that check is off. A multicast leg is bound to `0.0.0.0`
(Windows cannot bind a group address) and takes a unicast datagram to its
port arriving on any interface, so a host on one network can feed what is
counted as another multicast leg; a unicast leg is bound to its own
address and is not open to this. The per-leg counts and
states are not evidence of which network a packet came from there.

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
| RAVENNA description fetches | 16 at once; an attempt tries at most 2 addresses at once, 2 s each, the next attempt the next ones; 5 tries, 1 to 8 s apart; at most 1024 waiting and 64 withdrawn ones remembered for 60 s | the others wait their turn, the one due longest first | a session found is described within 22 rounds of 2 s with 256 sessions held (multicast DNS), 70 with 1024 (DNS server), however many never answer |
| DNS answer over TCP | one at a time, off the browse thread; 2 s for the whole exchange | another cut-short answer meanwhile is left, its question asked again at the browser's next interval (the list at least every 30 s, a session's records until known); a late answer dropped | a DNS server answers in milliseconds |
| SAP sessions | `discovery::MAX_SESSIONS` = 1024 | new one dropped and counted; held ones still refresh; a quarter more for senders with few while another has many | far more than a LAN announces |
| SAP description bytes | `discovery::MAX_DIRECTORY_BYTES` = 4 MiB | new one dropped and counted; a new version of a held session that does not fit is dropped and counted, and the old version removed (`Event::Removed`) | 1024 real descriptions take under 2 MiB; datagram-sized ones would take 80 MiB |
| SAP session lifetime | `Session::expiry_ns`: ten of its intervals (the lower median of its latest 8 gaps), at least `EXPIRY_NS` = 300 s, at most `MAX_EXPIRY_NS` = 1 h unheard | removed | announcements repeat about every 30 s; a sender at RFC 2974's 300 s or more is held through its gaps; the hour is a ceiling, not RFC 2974 3.2's floor, so a stream gone without a deletion is not offered for an hour |
| RAVENNA sessions, DNS-server browse | `ravenna::MAX_ENTRIES` = 1024 | new one dropped and counted | as SAP |
| RAVENNA host addresses, DNS-server browse | `ravenna::MAX_HOSTS` = 1024; only hosts a session is at, forgotten with the last | dropped and counted | never more hosts than sessions |
| mDNS browse state | `BrowseLimits` (3.46 MB at the defaults) | see `anyway-dns` README | stated there |
| mDNS responder state | `ResponderLimits` (428 432 bytes at the defaults) | see `anyway-dns` README | stated there |
| PTP foreign leaders | 16 | an unqualified one heard longest ago goes first; a qualified one only if all are | a LAN has a few leaders |
| PTP records kept | 64 s after the last Announce | forgotten | four of the profile's longest intervals |
| PTP clocks waited for before serving | 16 | the one heard fewest times goes | as foreign leaders |
| PTP leaders barred for sending no Sync | 16, remembered 10 min after a bar ends; 10 s, doubling on a repeat, at most 60 s | the bar ending (or ended) soonest gives way | rarely more than one |
| Late Sync stamps said | one `PtpEvent::LateSyncStamps` per 10 s at most | the ones between are counted into the next; `ClockStatus::late_sync_stamps` counts every one | a loaded machine would otherwise say it 8 times a second |
| PTP signs of an identity twin | 2 (`CLASH_EVIDENCE`) | oldest dropped | only "two within 4 s" is asked |
| PTP Sync samples, delays, gaps | 2048 (and 16 s: 16 s of Syncs at 128 a second, ST 2059-2's fastest), 16, 4 | oldest dropped | the fit's window |
| PTP events kept | 64 | oldest dropped, gap shown in the sequence | readers poll often |
| PTP grandmaster allow-list | `MAX_ALLOWED_GRANDMASTERS` = 64 identities, a fixed array (off by default) | `TooManyGrandmasters`, nothing changed | a network has a few grandmasters; fixed so `PtpConfig` stays `Copy` |
| PTP grandmasters refused, shown | 8 (`REFUSED_KEPT`), each forgotten 60 s after it was last heard; `PtpEvent::GrandmasterRefused` at most once a minute per identity and 8 a minute in all | the one heard longest ago goes; events beyond the 8 a minute not said (still listed) | a flood of made-up identities fills neither the table nor the events |
| PTP Delay_Reqs awaiting an answer, for `delay_resps_missing` | 32, each counted missing 1 s after it left unanswered | the oldest counted missing and dropped | the fastest rate asked (8 a second, waits up to twice that) sends fewer in 1 s |
| PTP worse Announces from the leader followed | 2 in a row (distinct sequenceIds, no better one between) before a clock that may serve takes the role over; the same for Announces naming an unlisted grandmaster before the leader is left | one is counted, nothing changes | one stray or forged Announce changes nothing (SMPTE ER 1009 5.11) |
| PTP Syncs measured | from the leader followed: a token bucket of 512 a second (refilled steadily, holding a second's worth) for new Syncs and another for exact copies of Syncs already heard, spent when a measurement is made (a one-step Sync, or a two-step one once its Follow_Up pairs with it); up to 64 two-step Syncs held for their Follow_Ups at once, and 64 Follow_Ups read before their Syncs, paired by sequenceId (each list made once at its full size) | dropped and counted (`syncs_refused`) | a bound on the work a flood causes only: four times ST 2059-2's fastest rate, so a forger at 256 measurable Syncs a second, in a burst or spread out, leaves room for every Sync of an honest leader at up to 128 a second; two-step Syncs that no Follow_Up completes spend nothing; it bounds measurements, not packets: each Sync or Follow_Up still costs a fixed amount of work to read and watch (a scan of at most 64 messages and 64 held); which Syncs are measured is otherwise as in 0.1.0-beta.1 |
| PTP contest detection | 64 messages and 4 numberings remembered; contested on 4 conflicts (one sequenceId, two contents, within 100 ms), two numberings each advancing 8 times since the later began, or 16 numberings begun, within 2 s | the oldest forgotten | detection only: what is measured does not change |
| PTP path delay | -1 ms to 10 ms, answer within 1 s of its request | not used, counted (`delay_resps_refused`); by multicast, at the third in a row over 10 ms after the Syncs moved beyond the lock bound, and at the sixteenth if they did not, the one held goes too, and with it the time | one way across a LAN is under a ms to a few; 10 ms is the widest lock bound |
| PTP path delay change | the lock bound (1 ms by default) from the delay the lock stands on; at most one in 10 s | lock withdrawn, `PtpEvent::PathDelayChanged`, relocked; within 10 s of one, the delay the lock stands on is kept | the time given never moves by it unannounced |
| PTP grandmaster changes of one leader | reported when named in 2 Announces in a row, at most once in 10 s | the report waits: the old grandmaster is reported one announce interval more, and a second change within 10 s up to 10 s late; the leader's Syncs are measured all along, so its time is followed at once | each report is a new session version of every stream sent |
| PTP Delay_Reqs answered when serving | 128 a second and 32 at once per requester (a port identity from one address); 256 a second and 64 at once per address; then either 2 a second and 4 at once reserved to each established requester (answered twice, the first at least 500 ms before), which needs no token of the address, or 1024 a second and 256 at once shared by all (with the address's token); at most 1536 a second in all; 256 requesters' (at most 8 from one address, its idle or not-established records giving way to a new one, so at most 8 x 2 a second paid from reserves towards one address beside its 256) and 64 addresses' rates kept, in tables made once (an address being spent is never pushed out, so its 256 a second holds); an established requester is never pushed out by a new one, only forgotten 64 s after its last answered request (a refused one does not count); a new requester while all 256 are established is answered from the shared total alone, untracked | unanswered, counted (`delay_reqs_refused`) | ST 2059-2's fastest Delay_Req rate is 128 a second; the reserve keeps a follower already answered answered through a flood from spoofed addresses and identities |
| PTP arrivals | the service's interface, by index (Linux and macOS; Windows does not say, and there it is not checked), with `IP_MULTICAST_ALL` off on Linux; with `PtpConfig::on_link_only` (`--ptp-on-link-only`, off by default) also a source on a subnet of the interface's addresses as they are now, or link-local (only link-local while the interface holds no address; not checked where the system does not list the interface); the interface looked up again by its address when it comes back and, at most once a second, when a message comes in on another index (an adapter plugged in again, a bridge rebuilt), and a new index taken. The same for the port of `--lead-on` on its own interface, whose sockets are held to it and which hears nothing of which the system does not say the interface | not heard, counted (`off_link_discarded`; at that port `LeadingPort::from_elsewhere`); while the interface cannot be found, heard unchecked and counted (`arrivals_unchecked`) | off by default because AES67 lets a leader be routed from another subnet, and a device on a link-local address beside a host with a DHCP one is common |
| RTP sequence numbers remembered | 1024 | overwritten | duplicate or late |
| Bench control line | 4096 bytes, 96 fields, 400-byte texts | line refused | stated in `wire.rs` |

Nothing above is held or changed on an audio thread: the readers that
feed tables run on the threads that receive SAP, DNS and PTP, and the
receive thread's per-packet state is fixed in size when the stream
starts.

Streams left out for a limit are not dropped without a word:
`Sdp::left_out` gives them, `StreamEvent::LeftOut` says each once per
session version, `Browser::left_out` counts them, and `anyway-stream
discover` prints them marked `!` with the limit passed.

## Text from the network on a terminal

Names and other text from the network (SDP `s=` and clock values, RAVENNA
session names, RTSP reasons, DNS names, and errors that quote what they
read) are shown escaped by every `Display` of the library and every line
the command prints: `anyway_stream_proto::text::shown` writes C0, DEL and C1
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
(`Browser::choose`; `Browser::find` gives `None` then, and `anyway-stream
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
qualified PTP leader is not pushed out by leaders heard once, and the
mDNS browser displaces only instances that hold nothing but their PTR.
What cannot be avoided on a network where the origin of a packet is not
known:

- A host can fill the SAP directory (1024 sessions or 4 MiB),
  but not from one address: a quarter more is kept for senders with few
  sessions, of which one sender takes at most half of what is left. It takes
  about ten sender addresses, forged or real, to fill that too, or sixteen
  with a sixteenth of the list each, and then a new device is not listed for
  as long as they go on, and for 5 minutes to an hour after (ten of their
  own intervals). A device away for over 5 minutes counts as new.
  What is listed already stays, but for a new version of its own of over
  2 KiB that finds no room. The count of dropped sessions shows it. It can
  not replace or delete a session another address announced, unless it
  forges the address it sends from too: see "Who sent an announcement" in
  [how-it-works.md](how-it-works.md).
- A host can list RAVENNA sessions whose descriptions never come. A
  real session is still described within the bound above (about 45 s
  over multicast DNS), and a fetch goes only to an address on the link
  the listing was heard on (a subnet of the interface, or link-local),
  never to this host's own addresses, loopback, unspecified, multicast
  or broadcast addresses or port 0. The bound holds only while the
  session's own records are not forged: a host answering for the real
  device's name can delay it further. A forged listing can still make
  this host send one fixed-format RTSP DESCRIBE to another host and port
  on that link.
- A clock first heard during a flood of Announces from new identities is
  pushed out before its second Announce, so it cannot qualify until the
  flood stops.
- A packet stream from a second sender to a stream's group is counted
  (`other_senders`) and, after 50 in a row with nothing from the first,
  taken for its successor. A description with `source-filter` (or the
  receiver's `only_from`) refuses other senders.
- PTP has no authentication: a forged Announce of a better clock is
  followed once it qualifies (two Announces within four of its
  intervals) and, while the leader followed is healthy, only once its
  first Sync is measured (make before break, below). A better identity
  heard once displaces nobody, and one that announces without Syncs
  displaces nobody either: it waits, the leader's lock kept, until its
  Syncs are found missing (below), and is barred. A stray better clock
  announcing every 7 s and never syncing costs a follower nothing in 600 s
  (it was 136 s unlocked with switching at qualification, 570 s before
  the Sync rule). A forged better clock that also sends Syncs is
  followed. With no leader followed, the first heard is followed. The only leader
  heard that sends no Sync keeps every follower unlocked for as long as
  it announces: a forged one, alone, stops the network's time. One that
  sends forged Syncs is followed.
- Announces forged with a serving clock's own clockIdentity, two within
  4 s, look like a twin (two machines with one identity), and are judged
  before the grandmaster allow-list, which cannot help: this clock's own
  identity is always listed. A clock whose identity this program made (no
  `--clock-id`) then takes a random one and listens again before it
  serves, once in a run (`PtpEvent::IdentityRenewed`). An Announce that
  carries the random one is forged, as nobody else can have it: dropped,
  counted (`ClockStatus::forged_announces`), and the clock serves on,
  however long they come (two hours at one a second, simulated). So a
  forger costs it one change of identity (a new grandmaster ID in every
  stream's description) and one listening time a run. What remains:
  - A clock with an identity it was given (`--clock-id`), or with an
    allow-list of its own, keeps its identity and stops serving for as
    long as the forged Announces come. (With a list, because other clocks'
    lists would refuse the new identity and each would lead beside it.)
  - So give an identity to a clock that has no list itself but is named in
    the lists of others: one that changes is refused there.
  - The clocks that follow hear the forged Announces too, under their
    leader's identity: see the next point.
  - A virtual machine copied while it runs, after such a change, leaves
    two clocks with one random identity, each taking the other's Announces
    for forged. Restart one.
- An Announce naming a clock's own identity as the grandmaster, from any
  other port, is never followed: the clock would follow itself.
- PTP is unauthenticated. A host on the same network that sends Syncs
  (or Follow_Ups or Delay_Resps) under the grandmaster's identity can
  pull the time given, by as much as it likes; Anyway Stream does not prevent
  this. What it does: it says when the leader looks contested
  (`PtpEvent::LeaderContested`, once a minute;
  `ClockStatus::leader_contested`), which changes nothing measured;
  it bounds the measurements Syncs can cause (512 and 512 exact copies
  a second, from a steadily refilled bucket; each packet still costs a
  fixed, small amount of work to read and watch, whatever the rate); it bounds the path
  delay it uses and says a large change of it; and it limits the
  Delay_Reqs it answers while serving. A forger at 256 measurable Syncs
  a second does not shut the grandmaster's own out (before, 256 a second
  in a burst at the start of each second filled a fixed window and every
  real Sync of the second was refused). In a flood of measurable
  forgeries above 512 a second, the grandmaster's Syncs get a share of
  the bucket in proportion to their rate; two-step forgeries with no
  Follow_Up spend none of it. They are held, though: up to 64 two-step
  Syncs wait for their Follow_Ups, the oldest giving way, so a forger
  that lands 64 of them between each of the leader's Syncs and its
  Follow_Up (512 a second at 8 Syncs a second, timed to a gap of tens to
  hundreds of microseconds; blind, about 64 per gap length a second,
  over 100 000 a second for gaps under 640 us) still loses the leader's
  measurements; the same holds for 64 forged Follow_Ups between a
  Follow_Up read first and its Sync. A forged two-step Sync carrying the
  leader's next sequenceId, read before the leader's own, is paired
  with the leader's Follow_Up (the oldest held is paired first): F-17's
  steering, which `LeaderContested` may show as a conflict. One-step
  forgeries far from the fit, three between two of the leader's Syncs,
  restart the fit (F-17): measured is not the same as locked. The contest is found from the messages alone, so it
  can be missed (a host that sends in place of the leader rather than
  beside it is not seen). Exact copies of a message, loss, reordering
  and a wrap are not taken as one; a restart of the numbering rarely
  is, and a false report changes nothing but the report. A known false
  report: Syncs delivered twice through two transparent clocks, whose
  correction fields differ. A host that stops the leader's own Syncs
  reaching this machine is followed.
- New since 0.1.0-beta.1: on a link whose filtered path delay wanders by
  more than the lock bound (some Wi-Fi), the lock is withdrawn and
  regained, at most once in 10 s (`PtpEvent::PathDelayChanged`; the
  count to watch is `ClockStatus::path_delay_changes`).
- The grandmaster's quality (`GrandmasterQuality`: the traceability and
  timescale flags, the UTC offset, clockClass, clockAccuracy, timeSource)
  is what the leader's Announces say. A forged Announce under the
  leader's identity can set all of it, the traceability flags included:
  PTP is unauthenticated. "Traceable" in a sender's description is only
  as trustworthy as the PTP domain it was learned from.
- Messages that came in on another interface are not heard (Linux and
  macOS; Windows does not say which interface, so there they are). On
  Linux, while this clock serves, the system itself keeps away an event
  message sent by unicast that came in on another interface, so it is not
  counted in `off_link_discarded`. By
  default a host on the same link but another subnet, or one routing PTP
  onto the link, is heard; `--ptp-on-link-only` stops those (not a host
  that takes an address on the link's subnet or a link-local one). An
  interface address whose netmask is 0.0.0.0 gives no subnet: with only
  such addresses, only link-local sources are heard, as while the
  interface holds no address (it does not let every source in), and the
  command says so once at start (`PtpService::on_link_warning`). A mask
  that is short but not 0 (/1 to /7) still takes in most addresses.
- Delay_Reqs with a spoofed source address are limited only by the
  shared total (1024 a second): each address's own limit is keyed by an
  address the sender chooses. A flood of them, each from a new address
  and identity, drains only that shared total: a follower already
  established (answered twice over at least 500 ms) is answered from its
  own reserve of 2 a second, which needs no token of its address. A
  requester is a port identity from one address, so requests under a
  follower's identity from another address spend nothing of that
  follower's, and requests spoofing its address under other identities
  spend only the address's bucket, which its reserve does not need. At
  most 8 requesters are recorded for one address: a new identity there
  takes the place of the address's records idle over 64 s, else of its
  record not established answered longest ago, so records never
  answered, or left by a host whose identity changes at each start, do
  not hold the address; only with 8 established and live records there
  is a new identity untracked. Answers towards one address are at most
  256 a second and 64 at once through its bucket, however many other
  addresses come between (an address whose bucket is being spent is
  never pushed out of the table of 64; with no address to push out, a
  new one has no token until one refills, within 250 ms), plus 8 x 2 a
  second (and 8 x 4 at once) from reserves. Not protected: a follower
  that first asks during such a flood (it may not be answered until the
  flood stops); during a flood, a newcomer at an address from which a
  forger sends requests under new identities at about 16 a second (8 in
  each 500 ms, with no record of its own established): each new record
  takes the place of the oldest not established, which is the
  newcomer's, so it is pushed out before its second answer and never
  becomes established (it is still answered from the shared total when
  there is no flood); a newcomer at an address where a forger has
  established 8 records and keeps them answered (16 answers over 500 ms
  to establish them, then one answer for each every 64 s, 8 in all, to
  keep them); a host restarting with a new identity more than 8 times
  in 64 s, each one established; a forger that spoofs both an
  established follower's address and its identity, which spends its
  reserve (2 a second) during a flood, or its own bucket (128 a second)
  otherwise (after 64 s of refusals the follower's record and reserve
  are forgotten, and it must be answered twice over 500 ms again to
  regain them); followers beyond the first 256 established (a
  leader with more than 256 followers, or records a forger has
  established and keeps answered at any time), which are answered from
  the shared total alone and starve in such a flood; and an established
  follower whose address changes (a new DHCP lease), which starts afresh
  as a new requester.
- Under ST 2059-2 a leader is timed out by the announce interval it
  states, but a shorter one is taken only once every Announce under its
  identity has stated it for a whole time-out (a longer one at once),
  and a leader newly followed is timed by no less than the profile's
  default of 1 s until then. So forged Announces stating a short
  interval cannot drop a leader between two of its own Announces; its
  own Announces, stating its real interval, keep the longer time-out.
  A forger can still state a longer interval, which only makes a leader
  that really goes slower to be dropped.

## Changing leader: make before break

A better leader that qualifies while the leader followed is healthy
(its Syncs measured, none overdue) is not followed at once. It waits,
and the leader followed stays the parent (`Status::leader`,
`grandmaster`) and keeps its lock, until the better one's first Sync is
measured (for a two-step leader, its first Sync with its Follow_Up).
Then the better one is followed, measured afresh from that Sync (one
resync, as before), and locked after 8 Syncs and a delay exchange: at
the media profile's 8 Syncs a second about 1 s after its first Sync, at
1 a second about 8 s. Only the best one waits; a better still replaces
it. If its Syncs do not come by the rule below (8 intervals after it
qualified, at least 2 s, then an Announce and a window: 9 to 11 s at
1 s Announces) it is barred as below, the lock on the leader followed
never dropped. If the leader followed goes meanwhile (its Announces
stop, or its Syncs are found missing), the one waiting is followed at
once. A leader that is not healthy, or none, is replaced as before, at
qualification.

IEEE 1588-2008 makes the new leader the parent at the state decision
(the port goes UNCALIBRATED, then TIME_RECEIVER once it has synchronised;
9.2.5, 9.3.5, TO VERIFY): the parent data set changes at once and the
port claims no lock meanwhile. Here the parent reported stays the old
leader until the switch, a deliberate difference: a clock reported as
parent that has sent no Sync gives no time, and the old one still does.

## A leader that announces but sends no Sync

A leader is followed on its Announces. If its Syncs (or the Follow_Ups
that give their times) never come, or stop while it goes on announcing,
it gives no time: before, the follower kept it, and kept saying it was
locked on its last fit, for as long as the Announces came.

A Sync is overdue 8 Sync intervals after the last one measured: the
interval the leader states (held to the media profile's 62.5 ms to 2 s),
or the longest of its last four gaps up to 2 s; 1 s before its first
Sync; and at least 2 s. If an Announce of it comes after that, and still
no Sync two intervals (at least 1 s) later, its Syncs are said not to
come: `PtpEvent::NoSync`, counted in `ClockStatus::no_sync`. From then
on no time is given from it and no lock is claimed, until a Sync is
measured. At the profile's 8 Syncs a second and Announces once a second
that is 3 to 4 s after the last Sync; for a leader that never sends
one, 9 to 11 s after it was first followed. What happens next depends
on whether another leader is there:

- No other qualified leader is known (`NoSync { barred_ns: None }`):
  it is not barred and is still followed, its last fit held. Nothing
  serves in its place while it announces, not even a clock of last
  resort: barring the only grandmaster would be worse than the gap. The
  first Sync measured locks again at once if it came within 16 s of the
  last one (the fit's window, `WINDOW_NS`), joined to the time given
  before by the usual rule (a slew of up to 1 ms, no new generation).
  After a longer gap the fit starts afresh and locks after eight Syncs,
  as on first following it.
- Another qualified leader is known (`NoSync { barred_ns: Some(..) }`):
  that one is followed at once, and this one barred: 10 s, doubling each
  time it is barred again within 10 minutes of its last bar ending, up
  to 60 s. While barred its Announces are not followed, do not count
  towards qualifying, and do not hold back a clock that could serve;
  then it is heard afresh, and must qualify before it displaces anyone.

A leader whose Syncs and Announces stop together has gone, and is lost
at the Announce receipt time-out exactly as before (6 s at 1 s); one
back from an outage sends its Sync soon after its first Announce and is
kept.

A serving Anyway Stream sends the Follow_Up of every two-step Sync, as IEEE
1588-2019 7.3.8.3 requires of a Sync flagged two-step, stamped with the
middle of its send call. A send that took over 200 µs
(`ordinary_clock::LATE_SEND_NS`) gives a stamp that may be off by up to
half of it; it is sent all the same, and counted
(`ClockStatus::late_sync_stamps`) and said (`PtpEvent::LateSyncStamps`,
at most every 10 s), so a host sees it. A Anyway Stream follower takes such a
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

## Opt-in PTP controls (SMPTE ER 1009)

Two controls are off by default, because each can stop a real
grandmaster being followed; [trust-and-the-network.md](trust-and-the-network.md)
says what they guard against and what they do not.

**The allow-list** (`PtpConfig::allowed_grandmasters`) is checked on
every Announce before anything else reads it: an Announce naming an
unlisted grandmaster is not given to the follower (so it never
qualifies, is never a leader waiting to take over, and is never
followed), not recorded by the guard that holds a clock back from
serving, and not shown as a lesser clock. This clock's own identity
always counts as listed. A leader followed that names an unlisted
grandmaster is left at its second such Announce in a row; one forged
Announce changes nothing. When the list changes, the follower's records
and the guard's that it refuses are forgotten, and a leader followed that
it refuses is left at once: the best other listed leader already
qualified is followed at once (measured afresh), or, with none, this
clock serves carrying on the time it followed (if it was locked), once
the guard lets it.

**The step guard** (`PtpConfig::max_step_ns`) acts where a new time meets
the one given before, the same place that decides between a slew and a
`TimeStepped`. How it composes with the rules already there:

- A measurement more than 50 ms from the fit is dropped unless three come
  in a row (`STEP_STRIKES`); the third restarts the measurements, and
  the follower locks again on the new time. A smaller step withdraws the
  lock through the lock windows (one window of 8 all on one side). Either
  way the time given stops, and the next lock is joined to the old time.
  With the guard on, that join holds a change beyond the limit while
  the grandmaster's identity is unchanged: `PtpEvent::StepHeld`, and the
  old time is given on at the leader's rate. So a step must first pass
  the three strikes, then the guard.
- A false lock (`PtpEvent::LockFailed`: two Syncs 50 ms or more off a
  lock claimed within 16 s) withdraws the time in the same way; the next
  lock is judged by the guard against the time given before, which may
  be the false lock's own. A false lock that was itself a jump beyond the
  limit was held when it was claimed, so it is never given.
- While a step is held the follower keeps measuring. The hold ends
  without a step if the leader's time comes back within the limit (the
  usual slew joins them); it ends with a `TimeStepped` when the host
  accepts it (`PtpService::accept_step`), or when the guard is turned off
  or raised past it. It ends, and the time is joined as usual, when the
  grandmaster changes (a new grandmaster is followed as ever) or this
  clock stops following (it then carries on the held time if it serves).
- After a sleep the first time given is always a step (the local clock
  stopped, not the leader's), and the guard does not hold it; a step
  held when the machine slept is let go, since the time held stopped
  with the local clock.
- Between the step and the hold, the time given stops as it always has
  while the follower relocks (about a second at 8 Syncs a second, after
  the three strikes); hosts carry on with the last model meanwhile.
- Differences under 1 ms are slewed, never stepped, and the guard's
  limit is taken as at least 1 ms.
- `ClockStatus::locked` stays true while a step is held: the follower is
  locked to its leader; the time given is the held one.


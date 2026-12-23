<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Audio links between sites: design

Status: phases 0 and 1 are built. The rest is planned, in the order below. How to use what there is: [../linking-sites.md](../linking-sites.md).

## In short

One "link" between two Anyway engines. One end calls, the other listens on one UDP port, and audio goes either way or both over that port. It is AES67's own audio (RTP, L16 or L24). Lost packets are **asked for again**. The receiver measures the line at the start, picks a delay and **holds** it. It follows the sender's rate, or uses common time when both ends have traceable PTP. PTP, SAP, AES70 and web pages never cross.

## Phases

| Phase | What | State |
|---|---|---|
| 0 | Documents for linking through a VPN, SRT or RIST gateways; `send --ttl`; a warning for plain streams to public addresses | Built |
| 1 | Repair and delay, unencrypted, **private and VPN addresses only** | Built |
| 2 | Keys and the open internet: DTLS-SRTP, pairing once with a pasted line and six spoken digits. Only after an independent security review | Planned |
| 3 | Links in Anyway Route: the page, AES70, and any AES67 stream on the local network through the link | Planned |
| 4 | RIST Main, for other makers' gateways | Planned |
| 5 | Two providers at once (SMPTE ST 2022-7) | Planned |
| Later | A relay or hole punching, for two ends that neither can be reached | [Where it would attach](#where-a-relay-or-hole-punching-would-attach) |

## Where the code is

| Part | What |
|---|---|
| `anyway-link-core`, in [Anyway Base](https://github.com/Anyway-Audio/anyway-base) | All protocol logic: no sockets, no clock reads, no threads, `no_std` with `alloc`, no dependencies |
| `anyway_stream::link_session` | The socket, two threads, and the ring and clock audio is played from |
| `anyway_stream::stream_clock` | The sender's rate from its packets, and the rule for a path that changes |
| `anyway link` | The command |

## The port

One UDP port carries three things, told apart by the first two bytes (RFC 7983, RFC 5761): RTP, RTCP, and the link's own messages, which begin with 10. Phase 2's DTLS (20 to 63) fits beside them. Everything else is dropped and counted.

The link's messages are a closed list: hello, challenge, accept, refuse, state, goodbye, path check, path answer. None changes a setting, a name or a patch at the other end. In phase 2 they travel inside DTLS.

RTCP carries requests for lost packets (the generic NACK of RFC 4585 6.2.1, alone in a datagram as RFC 5506 allows) and ordinary sender and receiver reports (RFC 3550 6.4) every 5 s, for tools that watch RTP. The link goes by its own state messages, five a second each way: they carry the round trip, the clock, and what arrived.

## Without keys: what a stranger can't do

Phase 1 has no keys, so it runs where the network itself keeps strangers out. Inside that network, or that VPN, someone may still be hostile.

**Only private addresses.** An allow rule, not a deny list, for the address called, the addresses allowed to call, the socket's own address, and the source of every datagram. The table is in [linking-sites.md](../linking-sites.md#which-addresses). Decisions in it:

- 100.64.0.0/10 is allowed because Tailscale uses it. An internet provider's carrier-grade NAT uses it too, so an address there can be a stranger's.
- `fc00::/8` is refused, though it is half of the unique local block: RFC 4193 leaves it undefined, and public overlay networks use it.
- 6to4, Teredo and NAT64 addresses are refused whatever they hold: public machines carry them.
- An IPv4 address written as IPv6 is judged as the IPv4 address.
- The rule looks at addresses only. **A private address is not a private path**: an unencrypted tunnel, a routed private network, or a router that forwards a public port and rewrites its source all pass. The user page says so and what to do ([which addresses](../linking-sites.md#which-addresses)).
- A network's broadcast address is refused, and a link-local IPv6 address counts only on the network the link is bound to.

| A stranger tries to | What stops it |
|---|---|
| Make an engine send | The listener answers only addresses named with `--from`; anyone else gets silence, not even a refusal. A named address gets nothing but a challenge (a random 64-bit number) until it gives that number back, so a forged source gets no audio |
| Make it take memory | Nothing is allocated for an address not named. For one that is: one call waiting, one link at a time, and memory taken only once the challenge is answered. Its most follows from this end's own settings: the longest delay, and the channels and sample rate it takes. A call that offers more is refused |
| Keep it busy | On Linux the system drops what isn't from an allowed address before the link sees it (a source filter on the socket): it takes no time of the link's and no room of its packets. Elsewhere the link looks at each one itself. Either way it reads at most 256 datagrams a millisecond on average, sleeps when they run out, and runs at ordinary priority |
| Use it to flood someone else | An answer is never longer than the hello that asked for it (a short hello is ignored), and there are at most 50 a second. Audio goes only to an address that answered a challenge. It ends when 30 s pass without one of our tokens coming back (as RFC 7675 has it) |
| Ask for endless copies | A request counts only from the link's present address and with both ends' source numbers. Copies take at most a quarter of the stream's rate over time, and at any moment at most twice that rate beside the stream (so the line sees up to three times), and none are sent before the round trip is known |
| Move a link to itself | A new address is used only if it is allowed, and only after it gives back a new random number together with a proof (SipHash-2-4) that it knows the link's number. The check doesn't say that number, so someone who knows only the audio's source number learns nothing from it |

**What is left.** Someone who can read the packets between the ends can listen in, and can forge. So can someone who can send and receive as an allowed address. Someone who can only forge an allowed address can disturb a call being made, and can flood: from about 256,000 datagrams a second on, or less on a slower machine, audio goes missing. The far end's sender goes on all the same: the end that is flooded says so in its reports, and what is lost meanwhile isn't held against the line. Phase 2's keys end all three.

**What phase 2 must bring** before a link may leave private networks (from the security review of phase 1):

1. Every datagram authenticated and encrypted, the link's own messages, RTCP and requests included, with replay protection.
2. A cookie that costs the listener no state, and limits on answers for each source, so that a forged source can't keep a call from being made.
3. The packet budget and the source filter stay, and authenticating a datagram is counted against the budget. An end that anyone may call can't filter by address until the caller is known.
4. A cap on the memory of all links of a machine together, set there.
5. The cap on the peak of copies stays.
6. Pairing takes the place of the address rule and of `--from`: who may call is known by key.

## Repair

The sender keeps what it sent, for as long as the longest delay, and sends the same bytes again when asked: copies take a quarter of the stream's rate at most over time, and at any moment at most twice it. With the stream itself the line then sees up to three times the stream's rate. The cap is there so that the answer to a long break is no burst that causes the next one. The receiver:

- asks once a gap has stood for the time of three packets, or for longer than packets on this path have lately come out of order (a quarter more than the longest seen in 10 to 20 s), but never so long that a request couldn't work;
- asks again every 10 ms until an answer could no longer come in time. A request is small, and the way back loses packets in bursts too. The sender sends a copy only once a round trip, so this brings no more copies. (An earlier plan asked once each round trip. In simulation a burst on the way back then cost several round trips.)
- leaves packets it asked for out of the clock and out of the measured lateness: they always come late.

## The delay

`delay = spread of arrivals (99.9th percentile, 10 s) + 2 x round trip + cover`

The cover is 10 ms (Short), 150 ms (Normal) or 400 ms (Safe). At least 20 ms, at most 2 s; a small device may set a ceiling down to 500 ms. Nothing plays while it measures.

It is then held (AES67-2023 7.4 asks for a constant link offset). It changes only:

- **slowly upward**, at 500 parts per million, when less than half the cover has been left for 10 s and nothing is late yet. It stops when the reason passes;
- **upward in one step**, when 20 ms of audio in a row came too late: one gap;
- **back**, only from what a full line did to it: when the sender stopped for want of bandwidth, the raises of the minute before are undone, in silence.

On common time it never bends, because that would break the alignment.

**A path that changes.** When the path grows or shrinks by a step, the receiver's clock stays where it is, and only the margin changes. Nothing is heard within the margin; beyond it there is one gap. Up to 0.1.0-beta.7 a step of more than 20 ms made the clock start over (about 5 s of settling), in `anyway receive --stream-clock` too; that is fixed in both. A stream whose headers break (a sender that restarted) still starts the clock over.

**Memory**, all of it taken when the other end's format is known, on a thread that does nothing else:

| Channels, ceiling | Receive ring | Sent packets | Account of missing packets |
|---|---|---|---|
| 2, 1 s | 1 MiB | 0.32 MiB | 36 KiB |
| 2, 2 s | 2 MiB | 0.63 MiB | 72 KiB |
| 8, 2 s | 8 MiB | 2.3 MiB | 72 KiB |

The rows are for 48 kHz in 1 ms packets. The most an end takes at the defaults (8 channels at 48 kHz, or as many samples a second in fewer channels) is 8 MiB of ring and 144 KiB of account, whatever the other end describes; a test tries every format. The memory for sent packets follows from what this end sends.

## Clocks

- **Following the sender** is the normal case: the rate comes from the earliest arrivals, and the resampler takes up the difference.
- **Common time** needs PTP at both ends with a grandmaster that says it is traceable, and is chosen only when the link starts to play. Audio then plays at its timestamp plus the delay. When either end loses it, playing goes on from the same place by the sender's rate. An end that claims traceable time and drifts more than 10 ppm from ours for a minute is not believed, and the status says so.
- What the other end says of its clock is shown as its claim. It never reaches PTP, and nothing recovered from a link is ever called traceable.

## A line that is too small

PCM has one rate. If less than nine tenths of what was sent arrives in each of five seconds in a row, the sender stops, says `Not enough bandwidth` with what it needs, and tries again after 30 s, then twice as long each time up to 10 minutes. Seconds in which the other end says its port is crowded aren't judged: a flood must not leave a good line unused for minutes. This stands in for the congestion breaker of RFC 8083 4.3, whose limit (what TCP would reach) many good lines with repaired loss would trip.

## Where a relay or hole punching would attach

Two ends behind carrier NAT and no VPN can't be linked today, and there is no relay of ours. Phase 1 keeps the way open:

- **A link is not an address.** The caller gives it a number of its own; the session has another; audio is known by its source numbers. No message holds an IP address.
- **An address is only the link's present path.** It may change while audio plays: a valid message from another allowed address is answered with a path check, and the path moves when that is answered. Audio lost in between is asked for again. The tests run links through a relay whose port changes, and the listener never sees the caller's address.

So these would attach without a change to repair, delay or clocks:

| Way | Where |
|---|---|
| Hole punching | More candidate addresses for the same path check: each end sends checks to the addresses it was told, and the first pair to answer becomes the path. Missing: something both ends can reach to swap those addresses |
| A relay | One more path: datagrams go to the relay, which passes them on whole. It needs to see only a routing number in front of them. With phase 2's keys it can't hear the audio |
| A meeting point | Any engine with a public address, run by the owner of the two others, could do either job |

Both need phase 2 first. The address rule and the `--from` list are policy beside the protocol: phase 2 replaces them with keys.

## What may be said of it

| We may say | Because |
|---|---|
| "AES67 audio carried between sites" | The audio is AES67's RTP and L16 or L24 (AES67-2023 7.1, 7.2) |
| "Follows the recommendations of AES-R20-2021" on clock from timestamps (5.1.3), a generous buffer (5.2.1) and repeated packets (5.2.2) | It is a report of recommendations, with no requirements to conform to |

| We may not say | Because |
|---|---|
| "AES67 conformant over the internet" | AES67 has a local network and a common clock in view (clauses 1, 4, 5). A repaired link is our own |
| "Synchronised", when following the sender's rate | The offset to the other end is unknown. "Constant delay" is right |
| "Works with SRT, RIST or RAVENNA devices" | It doesn't. A gateway does that |

## What was tested

**In network namespaces**, with the `anyway` command itself, a router between the two ends and netem on it: `scripts/wan-lab.sh`. Stereo L24 both ways, one hour each, all at once on one machine that was also compiling, 2026-12-22. The recording at one end is compared sample by sample with the tone sent at the other. (The fixes of the security review came after these runs, slower copies among them. With those fixes, all six cases passed again for 150 s each.)

| Case | Asked for | Result |
|---|---|---|
| 0.5 % lost in bursts of 5, round trip 40 ms, Normal | No dropout | None, in either direction. 17,788 and 18,270 packets lost, all repaired. Delay 241 ms |
| 1 % lost in bursts of 10, and everything for 150 ms every 30 s, round trip 80 ms, Safe | No dropout | None, in either direction. 58,839 and 59,030 packets lost, all repaired. Delay 571 ms |
| One packet in twenty 40 ms ahead of the rest, Normal | No dropout; under 1 % asked for | No dropout. Copies were 0.08 % of the packets sent |
| The path to one end 60 ms longer for half an hour, and back, Normal | Nothing heard | No gap, no restart. The delay grew slowly from about 240 to 388 ms, for the longer round trip |
| The line cut for 100 ms, 1 s and 30 s, Normal | None, one gap, one gap; back within 2 s | None; one of 0.8 s; one of 31.0 s |
| Half the rate the stream needs for 20 s, with a deep queue | Stops within 10 s, says why, starts again by itself | Stopped within 8 s, with the reason; sending again 30 s later, at the delay it had before (240 ms) |

**Between two machines**, a Mac and a Linux laptop over Tailscale, 5 minutes, 2026-12-22: about 300,000 packets each way, none lost. Once the way held packets back both ways for a little longer than the delay. The laptop's recording has a gap of 4 ms there; the Mac's has none, because it reads a little later than a sound card would. Both ends counted a dropout. A dropout is now counted by what was really played or recorded, and by when each frame was due if nothing plays.

**In made-up time**, against a made-up path, on every system (`link_session::tests`): the first four cases, the cuts, and

| Case | Result, in an hour of stream time |
|---|---|
| A sender 50 ppm fast that wanders by 1 ppm | The delay stays within 2 ms |
| A longer path beyond the margin | One gap, one move |
| Common time, and its loss | Within 1.5 ms of timestamp plus delay; no break when it is lost |
| A far end that claims traceable time and runs 40 ppm fast | Not believed after a minute |

Ten hours of the second case above gave one dropout.

**With PTP**, in network namespaces, both ends following one ptp4l that said it was traceable: the link chose common time, and when that clock was switched off it went on by the other end's rate. The tone recorded over the whole of it, 38 s, has no break.

**Over loopback, through a relay** (`tests/link_relay.rs`): audio both ways with 2 % lost while the relay's port changes; a line too slow; a cut; strangers get no answer; public addresses refused; IPv6. **No allocation** on any of a running link's threads: `tests/link_no_alloc.rs`. **Under a flood** (Linux, loopback, a release build): from an address not allowed at 16,000, 50,000 and 250,000 datagrams a second, no packet of audio was lost. From a forged allowed address at the same rates there was no dropout, and at the highest 16 packets were lost and repaired. The far end's sender never stopped (`tests/link_flood_audio.rs`). With 800,000 a second the link's thread took under 1 % of a core for a stranger's, and 16 % for a forged source's (`tests/link_flood.rs`). **On a real sender's arrivals** (another computer's crystal, over Wi-Fi, 150 s), a path 60 ms longer and back moves nothing: `stream_clock::tests`. **Fuzzing**: target `link` in Anyway Base, two ends of an up link and the parts behind it, 5 minutes, 1,262,048 inputs, no crash.

**Not tested**: the real internet; two machines for an hour; playing to a sound card over a link; whether a delay growing by 500 ppm can be heard; common time with real GNSS receivers; macOS and Windows beyond the tests that run in CI, and floods there, where no source filter helps. UNVERIFIED until someone does.

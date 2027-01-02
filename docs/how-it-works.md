<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# How it works: design notes and limits

Moved here from the README on 2026-12-19, unchanged but for links. The README's former "State" section, less the parts now in [formats.md](formats.md), [sound-cards.md](sound-cards.md) and [hardware-results.md](hardware-results.md).

## Playout and the sound card's clock

Working and tested without hardware: every wire format, the PTP follower
against a simulated leader, the receiver under loss and reordering, a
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

A change of the delay is a restart: the read position jumps, and that is
heard. A delay that is longer than it need be can come down without one
(`LinkOffset::lower_network` and `Playout::glide`): the playout reads
0.05 % fast until it is there, 1 ms in 2 s, which shifts the pitch by
under a cent. The loop that follows the card's clock does not see it, so
it keeps what it has learned. The other way is not used for a delay that
has proved too short, as audio would be missing until it had grown. No
command asks for either yet.

Streams that arrive together, such as the channels of one desk sent as
several streams, have to come down together. One command to the mixer
names them all (`MixerCommand::LowerNetwork`): they come down by the same
time, the most that every one of them can, in the same blocks, so they
are in step at every moment of it. If one cannot come down, none does.
Told one by one they would end apart, by milliseconds, as one stream's
packets may need more time than another's. A delay raised later is raised
for its own stream only, as before, and ends the step between them.
A stream that is held meanwhile (its description awaited, its interface
away, the machine asleep) goes straight to the new delay when it plays
again, while the others are still on their way: until they are there, it
is ahead of them by what is left.

## Receiving without PTP, and the media clock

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
separately; see [hardware-testing.md](hardware-testing.md).
Runs of an hour, and measurement through it, are untried.

## Synchronisation failure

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

## Traceable time, channel order and timestamp mode

A sender says traceable time when its grandmaster does (SMPTE ST 2110-10
clause 8.2): while the followed grandmaster's Announce says the PTP
timescale, timeTraceable and a clockAccuracy of 250 ns or better, the
description has a second line, `a=ts-refclk:ptp=IEEE1588-2008:traceable`,
after the one naming the grandmaster and domain (which AES67-2018 clause
8.2 requires, and receivers built to it read), and drops it when that
ends, also when the grandmaster is gone and none takes over (the last one
stays named: the stream runs on from its time, on the computer's own
clock); each change is a new version, announced at once (and written again
by `--sdp-out`). AES67 devices and computers do not say traceable, so
with them nothing changes. `send --name-grandmaster` leaves the second
line out, for receivers that take only one. Tested on loopback, with
this program's own clock announcing traceable time through a test hook;
no real traceable grandmaster has been tried. `send --channel-order` (ST 2110-30 clause 6.2.2, for example
`51,ST`) and `send --timestamp-mode` (`TSMODE=NEW` and `TSDELAY`, ST
2110-10 clause 8.7: the packet time, and with `--input` the capture
delay too; refused with `--card`) add an `a=fmtp` line; neither is written by default,
and no device's reaction to one has been tried.

## Keywords and channel names in a send's description

`SendConfig::keywords` writes one session-level `a=keywds:` line (RFC 8866
clause 6.1), and `SendConfig::channel_names` the media `i=` line as a Dante
device writes it: `i=2 channels: Amp L, Amp R`. Neither is written by default,
and a description with neither is byte for byte what it was. The names must be
one for each channel, each 1 to 31 bytes with no comma, NUL, CR or LF
(`SendError::ChannelNames`; `check_channel_name` asks about one name); the keywords
at most 64 bytes with no NUL, CR or LF (`SendError::Keywords`; `check_keywords`).
The bounds keep the description inside one SAP datagram. A receiver reads the keywords with
`Sdp::keywords`, so a program can tell a stream it made from one a Dante device
announces (`a=keywds:Dante`).

`SendSession::describe` changes the session name and the channel names of a send
that is open: a new version of the same session, announced with the next packet
and in a burst after (as at a new grandmaster), with nothing withdrawn in between.
The RTP stream runs on, each sequence number and timestamp after the last (heard
on loopback, `tests/describe_while_sending.rs`). No Dante receiver has been tried
with it yet.

## What captured audio is stamped with

A sound card's input is sent a fixed time after it was captured (25 ms by
default), so that the card's blocks have arrived when a packet needs
them. Each packet's timestamp says when its audio was captured, as AES67
means it, so it arrives the 25 ms and a packet time after its timestamp:
26 ms, measured on loopback. A receiver plays a packet a fixed delay after
its timestamp, so one whose delay is shorter than that drops every packet
as late; a Dante device in AES67 mode has 2 ms.

A program that sends through the library can ask for the time of sending
instead (`CaptureSource::stamped(CaptureStamp::Sent)`): the packet
arrives 1 ms after its timestamp, with the same audio. The stream then no
longer tells when a sound was captured. Inputs sent with one capture
delay stay in step with each other; one stamped as captured beside one
stamped as sent is that delay apart.

`send --input` stamps the capture time. `send --card` (Linux) stamps the
time of sending: it runs its card on the network's clock and sends what
the card has just been given. So does a tone, and so do the sends of the
Mac's sound card (`card`), whose audio left the program 3 ms before.

A Dante adapter has played a stream sent from Linux, clean, with a peak
latency of 1.3 ms in Dante Controller. No captured input has been tried
with one, stamped either way, nor a send of the Mac's card.

## Sending a received stream on

The library can send channels of streams it receives as a stream of its
own (`anyway_stream::relay`): a receiver subscribed to that one stream
hears whatever it is made to carry. A sample received with a timestamp is
sent with that timestamp plus a fixed shift, each counted from its own
stream's media clock offset. Both streams follow one PTP leader, so
nothing is resampled and a sample keeps its bits.

The shift is what the received packets are given to arrive. A packet is
needed when the packet that carries its last sample on is due, so a
source whose packets come 3 ms after their timestamps needs a shift of 3
ms, wherever its packets start. What was not there in time is silence and
is counted as late, apart from what never came. A silence begins with a
ramp down from the last sample and ends with a ramp up over the first
audio after it, 1 ms each.

A change of what a channel carries is a straight fade over one packet
(1 ms) from the old to the new. The stream sent has to have the relay's
channels and 48 kHz, or it is silence (`SendSession::accepts` says so
beforehand). A stream that stops, loses PTP or is held
for its timestamps is silence on its channels, and the stream sent goes
on.

Where another computer sends the same stream, a relay can leave a packet
out in place of a hole (`RelayControl::leave_out_holes`; off unless asked
for): silence would take the place of the other's packet, which may have
the audio. The packets sent are then the sources' samples to the bit,
with no ramps. One channel without audio keeps the whole packet back, so
a channel whose source nobody has must be given nothing instead.

A channel set just after the clock stepped back is silent until its
source's timestamps are past where they were.

A received stream may keep only the channels that are used. A channel that
is sent on is kept for as long as it is, by the relay's own hold on it, so
what a program says it plays need not name it.
One that was not kept has no audio from before, so a route to it begins
with silence for the length of the shift, unless it is asked for that long
ahead.

`relay_no_alloc` checks that the sending thread neither allocates nor
frees, also while the routes change. Eight channels from eight streams of
eight cost it 3 to 4 µs a packet on a laptop under load. No command uses it
yet, and it has been tried on loopback only.

## Finding streams: RAVENNA, DNS servers and unicast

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
unicast (RTSP SETUP or SIP) is not built. Unicast
receive (a description whose connection address is not a multicast
group: nothing is joined, the port is bound on every address) is tested
on loopback only, from a description file and over RTSP, bit for bit; a
description read again that names another source in its source filter is
followed with no group to join (before, that change was attempted as a
multicast join and failed). Only one receiver per unicast port on a
machine: the port is bound for sharing, as for multicast, and the system
would share a unicast stream's packets between two such receivers rather
than copy them. Untried with a device.

A unicast sender watches its receiver and stops when it is gone (AES67-2023
clause 6.3; `crates/anyway-stream/src/keepalive`). The two ends exchange RTCP
reports. The sender's report carries its time, and the receiver's answer names
that time, so an answer proves that the receiver was alive after the question,
and nobody who has not seen the question can write it. An old answer played
again proves nothing new. All of it runs on a thread beside the one that sends;
"port unreachable" is read on a second socket on the same port, because on the
sending socket the error would take the place of a packet. The rules are in
[COMMAND.md](COMMAND.md#is-the-receiver-still-there-unicast---dest).

### Reports to a multicast group

AES67-2023 clause 6.3 recommends RTCP on every stream, and ST 2110-10 clause
6.2 allows it. To a group nothing is sent unless asked for (`send --rtcp all`,
`SendConfig::multicast_reports`):

- A report gives a wall clock time and the RTP timestamp of that instant. The
  description says the same already (`a=mediaclk:direct=0`, and exactly), but
  a receiver is to believe the report before it (RFC 7273 section 5.2).
- The standards do not agree on that time. RFC 3550 section 6.4.1 has it in UTC,
  ST 2110-10 clause 4.15 on the reference clock, which for PTP is TAI. A
  receiver that reads it the other way is 37 s off. No other maker's
  has been tried.

Asked for, each leg reports about every 5 s, at random from 2 to 6, to the
port after the stream's, marked and reaching as far as the stream: about 70
bytes. The time is PTP's in UTC, not the computer's own, so that a receiver
that follows RFC 3550 and knows the leap seconds ends where the description
does. It runs on a thread of its own and says no goodbye, which RFC 3550
section 6.3.7 allows, as another sender may go on with the stream.

A receiver here never reports to a group. Every other receiver would get each
report, and the sender, which would have to join its own group to read them,
does nothing with them. RFC 3550 section 6.2 lets receivers' reports be turned off
where that is fitting, though it does not recommend it; AES67-2023 says that
neither it nor RFC 3550 requires them (annex F). Reports of other makers' devices on
the network disturb no receiver.

## The grandmaster's identity, and timestamps

`--grandmaster` serves at `--priority1` (default 250, a computer's; 248 or
less leads a Dante unit at 249).
Its identity comes from the network card, so it is the same clock each
run (except over Wi-Fi on macOS, which hides the card's address;
`--clock-id` sets one by hand). When the grandmaster changes, a sender
announces a new version of its stream that names the new one.

Arrival times come from the kernel, on macOS and on Linux. Departure times are still read by the program, which is
now the larger share of the clock's noise.

## When the machine sleeps

**When the machine sleeps** (a laptop's lid closed, suspend, macOS
sleep), the clock Anyway Stream times everything by stops, while the network's
time runs on. Anyway Stream notices on waking (Linux: `CLOCK_BOOTTIME` against
`CLOCK_MONOTONIC`; macOS: `CLOCK_MONOTONIC_RAW` against
`CLOCK_UPTIME_RAW`; Windows, untested on a real machine: interrupt time
against unbiased interrupt time; elsewhere nothing is noticed) and stops trusting what
it measured before. Following PTP, it gives no time until it has relocked
(about a second), then says the time stepped; serving PTP, it stops at
once and listens again for 6 s as at start. If it hears a leader then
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

## When the network interface goes away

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
leader (6 s), then starts again as after any loss.

## Packets numbered from the clock

A stream begins with an identity (SSRC) and a sequence number at random,
as RFC 3550 asks, so each time it is opened it is another stream to a
receiver. With `SendConfig::numbered` it has the identity given, and each
packet the number of its place: the media frame it begins at, counted in
full since the PTP epoch, divided by the frames of a packet, modulo 2^16.
All senders cut their packets at the same frames, so:

- Several computers that follow one PTP leader and send the same audio in
  the same format make the same packets, byte for byte.
- A stream opened again goes on where it would have been, and a receiver
  counts the packets between as lost.

The number comes from the full count and not from the timestamp, which
comes round every 2^32 frames (about a day at 48 kHz): that is no whole
number of packets of 48, so a number taken from it would jump there.

The numbers follow the clock wherever it goes. If it steps back by more
than 100 ms, numbers and timestamps sent before come again with other
audio (a smaller step is waited out). This library's receiver stores
what comes: at once if the step is within its buffer, after 50 packets
if it is longer. What other makers' receivers do is not known. While PTP
is lost the stream goes on by the last reading of the clock, and is
numbered by it.

**Not for a stream that is received on two paths**, by this library in a
release that does not follow such a step there: it takes the numbers for
ones it has had, and is silent for as long as the step was.

## When the sending thread is woken late

A sender sleeps until each packet's time. When the system wakes it late,
the packets that fell due meanwhile are sent at once, back to back, with
the sequence numbers and timestamps they would have had: no audio is
left out. Only when it finds itself more than 100 ms from a packet's time
(the machine stalled, or the clock stepped) does it give those packets
up and rejoin the present; the packets not sent are skipped in the
sequence numbers too, so a receiver counts them lost.

What a listener hears, for a wake late by L at a receiver whose buffer
holds B of audio:

- Sent back to back: the receiver runs dry for L less B, and nothing if
  its buffer is deeper than the wake was late. The burst of packets has
  to fit the receiver's queue and the switches on the way.
- Given up: all of L is silence, at every receiver, however deep its
  buffer.

So sending the backlog never loses more audio than giving it up, and
that is why 100 ms stays the default.

With `--conformance strict` (or `aes67=strict`, or `SendConfig::late_burst`
off) the sender keeps the clause's limit instead: packets later than that
are given up and skipped in the sequence numbers, as after a stall, and
those still within it are sent.

A packet is 1,480 bytes at most, which an interface of the usual 1,500
takes whole. Where the interface takes less (its MTU; a VPN's is often
1,420) `send` and `card` warn, with what would fit, and the system sends
each packet in fragments. With `--conformance strict` (or `st2110-10=strict`,
or `SendConfig::fragments` off) the send is refused, as SMPTE ST 2110-10
clause 6.3 asks, and no router cuts its packets either (DF; Linux and
Windows).

On Linux the size of a stream's packets goes by its own interface alone. What
the network says of a later link (ICMP type 3, code 4) is not believed, since
anyone can send that: forged ones neither stop a stream nor have it sent in
fragments (`scripts/path-mtu.sh`). AES67-2023 6.1.2 says a sender should stop
at one; this one does not, on purpose. macOS and Windows have not been tried.

The default departs from AES67-2023 clause 7.5 (`aes67.late-burst`; a sender's packets within 17
packet times of their time, 17 ms at most), which a computer without
real-time scheduling does not keep: on a loaded Windows desktop without
it (and with another test suite running beside the load), 5,104 of
4,800,000 wakes for 125 µs packets came later than that
limit of 2.125 ms in ten minutes, and giving the backlog up at each
would have been about 8 dropouts a second. With real-time scheduling
granted the same machine never passed it when loaded, and passed it 43
times in ten minutes when idle, on a machine that was not quiet (a
virtual machine ran beside the measurement), so that figure is to be
measured again. The figures are
in [hardware-results.md](hardware-results.md#how-late-a-sending-thread-is-woken).
A sender does not yet count its late wakes or say when they are frequent.

## When a sender changes its format first

A receiver knows the channels, the encoding and the packet time only from
the stream's description. A sender may change them before the new
description is here, or without ever giving one (a device that lists its
sessions over RAVENNA and does not list the changed one again). Packets
whose payload type stays and whose payload still divides into whole frames
would then be played as noise.

The receiver finds this from the RTP timestamps, which move by the frames
sent (RFC 3550 section 5.1). When three packets that follow each other
make two steps that don't match the frames read in them, and that make the
payloads whole frames of one other size, the stream is in another format:
its packets are stored as silence, those three too, and counted in
`ReceiveCounts::misframed`. So nothing of it is heard while the link offset
is more than two packets longer than the way through the network. The
stream plays again from the second packet that fits. On two paths (ST
2022-7) it is the same.

One step that doesn't match is not enough, since a sender that restarts,
or whose clock steps, makes one. Lost, doubled and late packets, packet
times that change, and short packets make none. With loss it takes longer
to find, as it needs three packets in a row.
A sender whose timestamps jump by the same wrong amount twice running, by
one that would fit another format, is silenced for those packets.

What it can't find:

- a format whose frames are as long in bytes: 6 channels of L16 for 4 of
  L24, or AM824 for F32;
- another sampling rate, whose timestamps move by its own frames;
- a stream in which three packets in a row never arrive.

A program that sees `misframed` go up should read the description again,
and say that the sender's format doesn't match it.

## Who sent an announcement

A SAP packet names the host it is announced for, and anybody can write any
address there. `Browser` compares it with the address the packet came from.
When they agree, the session's key is `SessionKey::Sap`; when they don't,
it is `SessionKey::SapBy`, with the `sender`. Each sender's sessions are its
own: one never replaces or ends another's, and a deletion of another's
session changes nothing and is told as `StreamEvent::WithdrawnByAnother`.

The library doesn't judge who is right. A gateway or a controller that
announces for devices, and a device with two addresses, send such packets
too. What a program should do:

- show such a stream with the address that announced it, apart from the
  origin's own;
- let it change or end nothing that plays from another key, unless a person
  has allowed that sender to announce for others;
- if it believes a deletion told so, treat the session as gone and call
  `Browser::forget`, so that it is found again if it goes on.

That both addresses agree is no proof: a host on the same network can forge
the address it sends from. SAP is received over IPv4 only; an announcement
that names an IPv6 origin always comes as `SapBy`. A receive session that
reads its description again (`redescribe`) has its own rule: the address
the stream's packets come from is believed first.

## Reading a stream's description again

Known limits of reading a stream's description again. One forged RTP
packet with the stream's SSRC and a far timestamp, followed by a forged
announcement of another offset, can move a stream that plays well onto
that offset for as long as it takes the sender's next real announcement
to come (up to about 30 s), after which it is re-anchored on the real one.
A sender that changes format but keeps its payload type and a packet size
the receiver accepts (L24 to L16 on one channel, 48 frames, for example)
and its offset is neither refused nor impossible, so it plays as wrong
audio until the session is restarted.

## Source filters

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
dropped on arrival. `anyway receive` and `anyway card` take the filter
from the description however they come by it, for a stream found by name
too. `receive` listens for a moment who else sends when nothing comes from
the addresses named, and says so (`Packets come to ... from ..., but the
stream's description names ... as its sender: they are not played.`; not
on Windows, nor for a unicast stream). A program that finds streams with
the library's `Browser` reads the sources from the description's text
(`StreamDescription::from_sdp`), and one that uses the card bridge gives
it the sources (`FeedSpec::sources`, `Bridge::remember_description_from`). A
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

## When a message left

PTP needs the time an event message (Sync, Delay_Req, Pdelay_Req,
Pdelay_Resp) left this machine; a Follow_Up or a Pdelay_Resp_Follow_Up
carries it and is not timed itself. The best stamp there is, is used:

1. The network card's own (Linux, a card with a PTP hardware clock).
2. The kernel's software stamp (Linux), taken as the driver is handed the
   packet: `SO_TIMESTAMPING` with `SOF_TIMESTAMPING_TX_SOFTWARE`, read back
   from the socket's error queue. Most wired drivers give it, and so does
   loopback. It is used too when a card that stamps misses one, or for a
   peer on this machine.
3. The middle of the send call. The packet left somewhere in it. A call
   that ends late, because the thread lost the processor after the packet
   had gone, moves this stamp by half as much, and a link delay measured
   from it by a quarter.

The third is the only one on macOS, iOS and Windows today. Apple
documents receive stamps only. Windows has transmit stamps
(`SIO_TIMESTAMPING`, `SIO_GET_TX_TIMESTAMP`), but only with an adapter
whose driver supports them and with stamping turned on for the adapter;
they are not used yet.

`PtpService::departure_stamps` counts each kind and gives
`uncertainty_ns`, half the longest send call among the last 64 departures
taken the third way. `anyway ptp` says when that happens, and
`--measure` prints `tx_card`, `tx_kernel`, `tx_middle`,
`tx_dropped` and `tx_uncertainty_ns`. The offsetScaledLogVariance this clock measures while
it follows, and announces when it serves, has the send calls' error in it
where the third way is used; a serving clock that loses the kernel's
stamps states it again, wider, after 256 sends without one.
clockAccuracy is announced as unknown unless the host states one; a host
that does must allow for `uncertainty_ns` itself.

Where a driver stamps and one stamp does not come within 20 ms, a Sync or
a Pdelay_Resp goes on the middle of its call; a Delay_Req's or a
Pdelay_Req's measurement is dropped (`dropped`, `tx_dropped`), as the next
one comes soon. After eight in a row have not come, stamps are asked for
but not waited for, the middle is used for all, and they are waited for
again every 30 s. A driver that has never given one is waited for 1 ms.

`scripts/ptp-tx-stamps-check.sh` checks all this on a machine with a card
that stamps.

## PTP: where the defaults depart from AES67 and IEEE 1588

By default Anyway Stream follows and serves PTP under the AES67 media
profile with its own defaults. Six of them depart from AES67 Annex A
or IEEE 1588-2019 on purpose (`--conformance strict` turns each off):

| What | AES67 Annex A or IEEE 1588-2019 | Anyway Stream's default | Why |
|---|---|---|---|
| priority1 when serving by quality | 128 (A.2.2) | 250 | A computer's software-timestamped, free-running clock should rank behind any device left at its defaults (see [COMMAND.md](COMMAND.md)) |
| logAnnounceInterval | 1, every 2 s (A.2.2) | 0, every second | Followers notice a leader gone sooner |
| announceReceiptTimeout | 3 intervals (A.2.2) | 4 intervals, and never under 6 s | One or two lost Announces do not unseat a leader, including one that announces every 2 s |
| A better clock heard while another serves (9.3.3, Figure 33) | it goes to TIME_TRANSMITTER at the next state decision | it follows the leader serving until locked, then takes over carrying that leader's time on | The network's time does not step when a better clock joins |
| A leader-capable clock whose leader has gone (9.2.6.12 expiry) | it may go to TIME_TRANSMITTER at once | `ServeGuard` keeps it from serving while a better clock heard lately may still be there: as long as a follower would hold that clock, and 48 s while fewer than two gaps of it are known; records go 64 s after its last Announce | Two clocks do not serve at once after a lost Announce or two |
| The leader followed starts to announce a worse clock than this one (9.3.3, Figure 33; the data set comparison of 9.3.4) | a clock that may serve goes to TIME_TRANSMITTER at the state decision after that Announce | it waits for a second worse Announce in a row (distinct sequenceIds, no better one between), then takes over carrying the time on; the same for Announces that name a grandmaster not on the allowed list (`PtpConfig::allowed_grandmasters`) before the leader is left | One stray or forged worse Announce changes nothing (SMPTE ER 1009 5.11; [robustness.md](robustness.md)) |

Both modes follow a leader only once it has qualified (two Announces
with distinct sequenceIds within four of its intervals, IEEE 1588-2019
9.3.2.5), the first leader included. Both modes also add a random part
of up to one interval to the receipt time-out (9.2.6.12 as amended by
1588a-2023). Up to 0.1.0-beta.5 the default mode followed the first
leader on its first Announce and had no random part. Under `--ptp-profile st2059-2` the
follower keeps ST 2059-2's own values and never serves.

The cost of the 9.3.3 departure is the better clock's lock time before
it serves: 2.9 s on loopback (below). The cost of the guard is up to 48 s
without a leader when a better clock heard only once or twice vanishes,
and up to 64 s when one returns from an outage and dies at once
([STATUS.md](STATUS.md), "waiting to serve"). The cost of
waiting for a second worse Announce is one more of the leader's Announce
intervals before the takeover: 1 s measured at an interval of 1 s.

`--aes67-defaults` (`PtpProfile::Aes67Defaults` in the library) uses
Annex A's values instead:
- priority1 128 when serving by quality, and with `--grandmaster`
  unless `--priority1` is given;
- Announces every 2 s (logAnnounceInterval 1);
- a leader dropped three of the intervals it states after its last
  Announce, plus the random part, with no 6 s floor (log 0 to 4 taken
  as stated; a shorter interval than 2 s for a leader just followed is
  taken only once stated for a whole time-out);
- domain 0, 8 Syncs a second, Delay_Req once a second.

The three departures in serving (follow before taking over, the
guard, and the second worse Announce) stay under `--aes67-defaults`. It is for `ptp`, `receive` and
`send`; `card` and `--ptp-profile st2059-2` refuse it.

Measured on 2026-12-20, between two processes over loopback in a
network namespace (`crates/anyway-stream/tests/ptp_leader.rs`, three
runs, Linux):

| | Default mode | `--aes67-defaults` | ST 2059-2 follower |
|---|---|---|---|
| Follower locked, from its start | 2.87 to 2.88 s (1.9 to 2.0 s before the first leader had to qualify) | 4.89 s | 2.87 to 2.88 s |
| Leader lost, from the kill | 5.47 s, then serves, carrying the time on (5.1 to 5.4 s before) | 5.43 to 5.45 s | 2.46 s |

The server served 6.02 s after it started in every run. The follower's
offset over 10 s after lock was a mean of -0.3 to +0.1 µs, largest 0.3
to 0.8 µs. Loopback says nothing of a wire's path delay.

### PTP messages Anyway Stream ignores

In every mode, a PTP message whose transportSpecific bit 0 is set
(IEEE 1588-2008 D.4, the mark of version 1 timestamping hardware; kept
in 1588-2019 only as the C.4 option) is dropped as another SDO's,
neither followed nor answered, and counted with the messages not for
this clock. A 2008-era device that sets it is not interoperable with
Anyway Stream; this is declared, not planned to change.

### PTP's two delay mechanisms: delay request-response and peer delay

A port measures its path delay one of two ways (IEEE 1588-2019 11.3 and
11.4; AES67-2023 A.2.3 has the first by default and asks that the second
be implemented too):

- **Delay request-response (E2E)**, the default: the follower sends
  Delay_Req to its leader and reads the Delay_Resp.
- **Peer delay (P2P)**, with `--ptp-delay-mechanism p2p`
  (`PtpConfig::delay_mechanism`) or under `--ptp-profile 1588-p2p`: the
  port measures the link to the port at its other end with
  Pdelay_Req, Pdelay_Resp and Pdelay_Resp_Follow_Up, sent to 224.0.0.107
  (IEEE 1588-2008 Annex D, Table D.2), event messages on port 319 and
  the follow-up on 320. It sends one every 2^`--ptp-pdelay-interval`
  seconds (portDS.logMinPdelayReqInterval: 0 by default, 0 to 5, IEEE
  1588-2008 J.4.2 and AES67-2023 Table A.1), leader or follower alike,
  and answers every Pdelay_Req it hears, at most 256 a second.
  The follower takes the link delay as its path delay (11.4.2 f).

How the P2P port works, by clause:

- Its answers are two-step, t2 and t3 sent in the messages (11.4.2 c 7,
  option B): the Pdelay_Resp carries t2 and a correctionField of 0, the
  Follow_Up t3 and the request's correctionField. The Follow_Up goes
  even when the card did not stamp the Pdelay_Resp (the software time
  then, counted), since its requester waits for it.
- It reads one-step answers (turnaround in the Pdelay_Resp's
  correctionField), two-step answers with the times in the messages, and
  two-step answers with the turnaround in the Follow_Up's correctionField
  (11.4.2 c 6, option A).
- The link delay is 11.4.2's: ((t4 - t1) - (t3 - t2)) / 2, less the
  correctionFields of the Pdelay_Resp and its follow-up. Beyond 11.4.2,
  the peer's turnaround is divided by neighborRateRatio: the peer's
  rate against this clock, from the t3 and t4 of two answers at least a
  second apart (16.10.2 NOTE 7). 11.4.2 does not ask for this. The
  effect on the link delay is at most the turnaround times
  |ratio - 1|, halved: for example 50 ns for a 1 ms turnaround at
  100 ppm. It is done because a software peer's turnaround can be a
  millisecond. A ratio further than 0.1 % from 1 is not used.
- A link delay outside -1 ms to 10 ms is refused. See "How meanLinkDelay
  is filtered" below for the rest.
- An answer that does not match the request (sequenceId, domain,
  requestingPortIdentity), or that comes after 1 s, is refused. A request
  with no answer is counted. The peer is the port whose answer was used
  last.
- More than one responder (11.4.3, item c 2, the choice left to the
  implementation; no FAULTY state):
  - A complete answer is used only when its 1 s response window ends,
    or when the next request goes. A second port's Pdelay_Resp to the
    same request at any time in the window keeps the round from use,
    whichever answer came first and whether one-step or two-step. So
    does a second port's Pdelay_Resp_Follow_Up alone, its Pdelay_Resp
    lost.
  - Such a request also empties the link delay filter, the peer delay
    mechanism's and the follower's own. The follower goes on with the
    delay it last used until a new one is measured.
  - After it, no answer is used until 16 requests in a row, the
    filter's size, have each been answered by one port. An answer from
    a port other than the last to answer alone starts the count again,
    so a second responder heard alone now and then (behind a bridge
    that is not PTP-aware) never gets its link's delay in.
  - A request with more than one answer is remembered for 64 request
    intervals (four holds). A change of the port answering alone in
    that time starts a hold again, even after the last one ended: it is
    likely the second responder heard alone, not a new peer.
  - Otherwise a change of responder empties both filters, since it
    means another link, and the new link's delay is used at once.
  - Counted in `PeerDelayStatus` as `multiple_responders`,
    `rounds_held` and `clean_rounds_needed`, shown by `anyway ptp` (see
    below).
  - The cost is that each link delay is used up to 1 s after its
    exchange.
- A P2P port answers no Delay_Req and an E2E port no Pdelay_Req; each
  counts the other mechanism's messages (`PeerDelayStatus::other_mechanism`).
  One mechanism a link: a P2P follower of an E2E leader gets no path delay
  and does not lock, nor does an E2E follower of a P2P leader.
- With hardware timestamps (Linux, a card that stamps), every event
  message is stamped on a P2P port, Pdelay_Req and Pdelay_Resp included;
  an exchange with a peer on the same machine, heard back over
  loopback, is timed in software as the Delay_Req to a local leader is.
- portDS through management: delayMechanism 2 (P2P, 2008 Table 21),
  peerMeanPathDelay (meanLinkDelay) and logMinPdelayReqInterval.
  While no link delay is kept (answers held, or a new peer not yet
  measured), meanLinkDelay gives the delay the follower still uses;
  `PeerDelayStatus::mean_link_delay_ns` is then `None`.
  `anyway ptp query` prints them. `anyway ptp` prints the link delay
  when it changes, the peer and the interval (and, while answers are
  held after more than one port answered, how many more requests must
  be answered by one); `--measure` adds `link_delay_ns`,
  `last_link_delay_ns`, `negative_link_delays`, `neighbor_rate_ppm`, `pdelay_multiple`,
  `pdelay_held` and `pdelay_clean_needed`.
- `card` (macOS) uses the request-response mechanism only.

How meanLinkDelay is filtered: each exchange gives one link delay.
One below 0 is used as 0, since a link cannot have a negative delay:
such a figure is the error of a software timestamp. It is not hidden:
`PeerDelayStatus::last_link_delay_ns` gives each as it came out and
`negative_link_delays` counts them (for a request-response path,
`Status::last_path_delay_ns` and `negative_path_delays`). The meanLinkDelay
given (portDS, `PeerDelayStatus::mean_link_delay_ns`) is the least of
the last 16 taken (within at most 128 s), and the follower filters it
again as it filters a request-response path delay. The least, not the
mean, because a host's scheduling and a switch's queues only ever add
delay to an exchange, so the smallest one seen lately is the closest to
the wire's own. A real change of the link (a new cable or switch path) is
seen within 16 exchanges. IEEE 1588 sets no filter for meanLinkDelay:
11.4.2 gives the computation of a single exchange, and 1588-2019's
informative Annex A says that delay fluctuation can be reduced by
averaging (A.5.3.3) and that the averaging algorithm is outside the
standard's scope (A.7). The averageMeanLinkDelay of 1588-2019's
optional performance monitoring (Annex J, J.2, Table J.2) is a 15-minute
record, not a filter, and is not kept here. On
loopback with software stamps the least is often 0; on a wire with
hardware stamps it is expected to be the link's delay, but that has not
been measured yet.

`--ptp-profile 1588-e2e` and `1588-p2p` are IEEE 1588-2008's two default
profiles (J.3 and J.4). Their defaults are domain 0, logSyncInterval 0 (a
Sync a second), logAnnounceInterval 1, announceReceiptTimeout 3,
priority1 128 (as `--aes67-defaults`: when serving by quality and with
`--grandmaster`), logMinDelayReqInterval or logMinPdelayReqInterval 0,
and the delay request-response or the peer delay mechanism. The profile
identifier in CLOCK_DESCRIPTION is 00-1B-19-00-01-00 or 00-1B-19-00-02-00.
Every range J.3.2 and J.4.2 give can be configured
(`PtpConfig::intervals`, `PortIntervals`; the flags in
[COMMAND.md](COMMAND.md)):

| portDS field | Flag | Range | Default |
|---|---|---|---|
| logAnnounceInterval | `--ptp-announce-interval` | 0 to 4 | 1 |
| logSyncInterval | `--ptp-sync-interval` | -1 to 1 | 0 |
| logMinDelayReqInterval | `--ptp-delay-req-interval` | 0 to 5 (J.3.2; taken under J.4 too) | 0 |
| announceReceiptTimeout | `--ptp-announce-timeout` | 2 to 10 | 3 |
| logMinPdelayReqInterval | `--ptp-pdelay-interval` | 0 to 5 (J.4.2; under ST 2059-2 the Sync interval to 5 more, 6.5.2) | 0 (ST 2059-2: the Sync interval) |

A value outside its range is refused with the reason. So is any of the
first four under another profile, since the AES67 and ST 2059-2 modes
keep their own values. What each one does:
- The Announce and Sync intervals are the ones the clock states and
  sends at when it serves.
- logMinDelayReqInterval is stated in its Delay_Resps, and its
  followers' Delay_Reqs average one an interval (IEEE 1588-2019
  9.5.11.2).
- announceReceiptTimeout sets how many of a leader's intervals it is
  kept after its last Announce, plus the random part (9.2.6.12). It
  also sets how long a clock that may serve listens before serving:
  that many of its own Announce intervals (9.2.6.12), and never less
  than the 6 s it always listens. So at logAnnounceInterval 0 with a
  time-out of 2 it still listens 6 s, and at 4 with 10 it listens
  160 s.

All of these are read back through PORT_DATA_SET. They are tested at
both ends of every range, in the library's simulation and its
configuration checks, and through the command's flags.

Tested: in the library's simulation (two clocks on P2P ports lock with
the link as the path delay; E2E and P2P ports do not measure each
other; management reads the fields); on loopback between two of our
clocks (`crates/anyway-stream/tests/peer_delay.rs`); against linuxptp
4.4's `ptp4l -P`, software stamps, each serving in turn, on loopback in
a network namespace of its own, in CI; and a recorded exchange between
two `ptp4l -P` clocks read and answered (`peer_delay::tests`). Measured
on loopback (2026-12-21, Linux, software stamps, one run each): the
two-clock test passed in 8.0 s from start to the checks, with the
follower 574 ns from the leader and a last link delay of 1.2 µs; against
ptp4l, our last link delays were 0.9 and 1.0 µs, ptp4l's
peerMeanPathDelay of our answers 723 and 84 ns; the meanLinkDelay
given was 0 (the least of the window, a software stamp's error making
some samples negative). Not
tried: a hardware P2P device, or hardware timestamps on a P2P port.

### A time that is off, and how it is said

The time followed is a line through the Syncs of the last 16 s. A leader whose
own clock is being corrected bends away from it: at 185 ppm, as an NTP client
does it, the line was 0.5 ms off and seconds late, and called locked.

- *The Syncs say it.* Noise puts Syncs on both sides of the line. When the last
  four or more, over at least 350 ms, are all on one side, and far (10 us and 3
  times the usual scatter if early; 30 us and 5 times if late, as a queue makes
  them late too), the time may be off; three are enough if they span 2 s, and two
  early ones 10 scatters off. The state is `LockState::Unsure` once the last is
  over 50 us off, and if they are late, once they span 1 s: a copy over the
  network is mostly over by then. It is `Locked` again after 2 s and 8 Syncs
  without.
- *The rate is at its end.* No more than 500 ppm is followed. While the line runs at
  that, the leader may run faster still, and the time is `Unsure`.
- *The way to the leader says it*, by two rules. An exchange of a Sync and a
  Delay_Req says where the leader's time is, to within what it took longer than
  the quickest of the last two minutes, so the time given is off by no more than
  it is away from there and that. When the line through the Syncs, or the path
  delay, moves after that, the time may be off by as much more, as nothing tells
  yet whether it was the leader's time that moved or only the way to it. Over
  50 us and 4 times the usual scatter that is `Unsure` too, until it is half: with
  the Syncs, with a lock claimed again, or once it lasts 1 s. (A copy of 60 MB over
  a gigabit network moves the line by up to 40 us for some seconds: that is in the
  figure, and no reason for the word.)
- *Our own stamps.* Where the system stamps no departure (macOS, Windows, some
  Linux drivers) it is taken at the middle of the send call, and may be off by
  half of it: a call that was held up can make an exchange look quicker than any
  was. So half of the call is added to how long the exchange took before it is
  compared with the quickest, and before the path delay to use is chosen; and half
  of that half, as much as it can move the result, to how far off it may be.
- *What follows from them.* If only the Delay_Reqs are held up, the Syncs show
  that the time is right: it stays `Locked`. If the way takes longer in both
  directions, or for good, the time stays `Unsure` until the quickest exchange
  is two minutes old, though it may be right by then: a right time called unsure
  is better than a wrong one called locked. Over 10 ms it stays so for as long as
  the way does.
- *What counts as noise.* More than 4 times the usual scatter about the line, and
  over 50 us, is `Unsure`. A way that goes to and fro by 1 ms every 5 to 10 s makes
  that scatter itself, so the noise is never taken for more than what Syncs differ by
  from the one before.
- *There is a time all along.* Nothing a stream goes by changes: no event, no new
  generation. A path delay over 10 ms is never used, by multicast the one from
  before is kept, and how far off the time may be with it is said.
- *How far off* is `Status::time_error_ns`: twice the scatter, 5 us, what the last
  Syncs are off, and what the two rules give; while the time is unsure, also what
  a leader may move unseen since the last exchange (300 ppm while the Syncs move,
  50 ppm otherwise, for 32 s at most). One Sync has to show a change, and often a
  second, before it is in there: it does not wait for the state.
- *What cannot be seen.* A way that has always taken longer in one direction than
  in the other, "always" being two minutes: the time is off by half of the
  difference, and no exchange of messages shows it. Nor does a way that becomes
  longer slowly, where exchanges are rare: by 2 us a second, with a Delay_Req
  every 8 s or more rarely, the time was called locked while up to 0.33 ms off,
  as the line follows the Syncs and takes it for the leader's rate.
- *What is said instead.* One direction longer by G moves the mean path delay by G / 2
  and the time by as much; both longer by G move the mean by G and the time not at
  all. So a path delay that changed and stays changed bounds the error by its own
  change, and `Status::path_delay_change` has it, before and now, for as long as it
  lasts: over 50 us and 4 times the noise, counted the same as for `Unsure` above, for
  16 s. The path delay compared with is the one that held 16 s after the first lock to
  this leader, through a lock lost, a sleep or a silence; small steps do not move it.
  It is over after 128 s within half of that, so that a path going to and fro by a
  millisecond every few seconds does not make it come and go. The state stays
  `Locked`: `anyway ptp status` shows it as `path_delay_changed` beside "ready".
- *Put right.* When a Delay_Req since then says the same as the Syncs (which no
  queue makes happen), the line is made of the Syncs since then alone, once
  there are 8 over 2 s and they lie as close to it as the others did. The time
  goes there at 200 ppm, not at once. Not again within 16 s, nor so soon after a
  time that was off for another reason, nor when the Syncs are only back from a
  load that made them late: a noisy network must not pay for it. Not by address,
  and not with the peer delay mechanism, whose delays say nothing of the leader.
- *What it costs* (simulated: 60,000 random networks and leaders of 200 s each, far
  worse than a LAN, before and after on the same seeds). The time was off by more
  than stated, but for the first four Syncs after a change and what cannot be
  seen, in 15 of them, for 5 to 20 Syncs. It was called unsure for 21 % of the
  time, for 8 % while within 20 us; on ten networks that are only noisy, never but
  on the one with loads that last for many seconds. The shorter line made the
  largest error more than 1.3 times and 20 us smaller in 928 and larger in 14, none
  of them with a steady leader. 22,407 locks were lost, 22,431 before; a few worlds
  lost one more: a load within seconds of the slew bends the shorter line further.

### PTP by address

PTP goes by multicast, and most routers pass none. For a machine on another
subnet than its clock there is `--ptp-unicast-leader ADDR`: it asks the clock
at that address for its messages (IEEE 1588-2019 16.1, unicast negotiation;
17.4). Give it up to 8 times: the best of them is followed, as by multicast,
and another takes over when it goes.

- **What it costs.** The machine only follows: it gives no time to other
  devices, and neither hears nor sends PTP multicast. Devices that took
  their time from it need another clock. It needs UDP ports 319 and 320 to
  itself, and does not start beside another Anyway program or ptp4l (on
  Linux; not tried on Windows or macOS). It looks only as it starts: one of
  those started later gets none of the messages sent to this machine's
  address, and nobody says so.
- **Which clocks can be asked.** One that serves by address: another Anyway
  machine with `--ptp-unicast-serve` (below), linuxptp's
  `ptp4l` with `unicast_listen 1` (tried, version 4.4), or a grandmaster
  whose papers name unicast PTPv2 with negotiation (none tried).
- **What the network must pass.** UDP 319 and 320, both ways, between the
  two addresses. With 319 closed, `anyway ptp` says `granted, but no Sync
  comes`. No address translation (NAT) in between: the Syncs do not find
  their way back through it, unless both ports are forwarded to this machine.
- **How right it is.** Worse than on one switch. Each router may delay the
  two directions differently, and the clock is off by half the difference;
  nothing in PTP shows it. The timestamps are software's. A way of over 10 ms
  is refused, and said.
- **Who is heard.** Only the addresses given, and only what they granted. A
  router or a transparent clock that puts its own address into the messages
  makes them unheard; `anyway ptp` names the address they come from.
- **When a clock goes silent.** It is asked again at once, then after 1, 2, 4,
  8 and every 16 s; every 4 s while no time is given.

**When its time is taken, and when the lock goes.** These rules are for
clocks followed by address only.

1. *A path delay belongs to one way*: from one address of the clock to one
   address of this machine. With another address at either end, or after a
   sleep, everything is measured afresh (about 1 s without a time).
2. *A path delay counts* until its newest measurement is 128 s old, or until
   sixteen in a row were over 10 ms. It is in doubt when the Syncs, or a new
   measurement, move by more than the lock allows (1 ms; up to 10 ms on a noisy
   way), and after a way that was too long. An exchange of messages gives the
   clock's time whatever the length of the way, if that is alike in both
   directions. So if the next one puts the clock's time where those of the last
   30 s did, the way has changed, and its new length is known at once.
   Otherwise one new measurement that agrees with the old settles it (not one
   that shows the Syncs late and nothing else), or the shortest of three replaces
   it. If those are over 10 ms, there is none.
   While locked, the same shows a time that a creeping way has drawn off, by
   over 0.3 ms (more on a noisy way), and it is put right.
3. *It is locked* while a clock is followed, its Syncs come and agree, and it
   has a path delay that counts and is not in doubt. Otherwise not. One that
   falls silent altogether is called locked for 6 s more. A clock that no
   longer answers Delay_Reqs keeps the lock for those 128 s at most, and
   `anyway ptp` says so meanwhile.
4. *A clock is given up for another* when no time can be taken from it: its
   Announces stop; its Syncs do not come; or it has no path delay that counts,
   and refuses or does not answer Delay_Reqs (five in a row), or is over 10 ms
   away. This only if there is another. It is then not heard for 10 s, and up
   to 60 s when that happens again, but at once when no other is left. While
   there is a time, a better clock takes over only once its Syncs come and it
   has answered a Delay_Req within 20 ms, or 18 ms after it was given up as too
   far. A clock that is over 10 ms away on average is never used, however good
   it is.
5. *Of two addresses of one clock*, the one in use stays in use until
   something asked of it fails; then the other is used, and the first is not
   gone back to while that one works.

So a change of the way costs about 1 s without a time at 8 Syncs a second, and
7 to 15 s at one a second. Where the way creeps, or changes several times within
seconds, the time may be off while locked (all simulated): by up to 1.4 ms at 8
Syncs a second and once the clock has been followed for half a minute; by up to
2.6 ms just after another clock took over. In hours of random changes every 5 s
it was over 1 ms off for 0.6 % of the time, and 3.6 ms at worst; at one Sync a
second for 9 %, and 9 ms at worst. Of a change in one direction alone half
stays in the time for good: nothing in PTP shows that.

A busy line holds up one direction for a while and is free again. Up to three
seconds, at 8 Syncs a second, that moves the time by over 1 ms hardly ever: 5 s
in 12 hours with a hold-up every half minute, 1.5 ms at worst. The lock may go
for about a second when the Syncs are late by more than it allows. Held up for
longer, 3 to 12 s, the time was up to 0.7 ms off where this machine's
Delay_Reqs wait, and up to 3 ms where the clock's Syncs do.

The other end is `--ptp-unicast-serve`: while this machine's clock leads, it
gives its time to those that ask. Its multicast goes on as it was, for the
devices on its own subnet.

- **Who is served.** Any machine on its own subnet. Beyond it only those listed
  with `--ptp-unicast-client ADDR`; others get no answer. PTP has no proof
  of address: somebody who forges another machine's address in a request
  makes the clock send to that machine. So nothing goes beyond the link but to
  an address you listed. A neighbour that is not listed gets 10 s at first,
  then 60 s at a time, and Syncs only when it asks this clock by its name,
  which it learns from the first answer. A listed one gets up to 300 s.
- **How many.** 64 machines, with a place kept for each listed one; 2 at one
  address. A machine that is served is not put out for another. One that starts
  again holds a second place for up to a minute, so after a power cut of more
  than some 30 machines the last may wait that long.
- **What it sends each.** About 1.3 kB a second at the usual rates (8 Syncs
  and an Announce a second), and an answer a second; at most 16 Syncs a second.
- **On a busy link.** A Sync is timed as it leaves, not as it is sent, however
  long it waited in the queue: the Follow_Up goes when the system has said the
  time (Linux). Without that there is no Follow_Up, so no guessed time. Only
  until the first time has been said, where the driver never says it, or the system keeps it from programs without
  privilege (`net.core.tstamp_allow_data` 0), and on macOS and Windows, is the
  time of the send call given, which is off by as long as the Sync waited. A
  machine to which nothing left for about 3 s is taken to be gone, and is sent
  one Sync after 0.25 s, then up to 2 s apart, until one leaves.
- **Another PTP program.** It does not start beside one. One started later
  gets none of the messages sent to this machine's address; on Linux `anyway
  ptp` says that it is there.
- **When the clock does not lead.** It refuses, and withdraws what it gave
  when it stops leading. A follower given both addresses goes to the other.
- **Software timestamps** for these machines, also where the network card
  stamps the multicast messages; and for the Delay_Reqs that hybrid
  followers send to this machine's address.

### One clock for two networks

`anyway ptp --interface A --lead-on B` (in the library
`PtpService::lead_on`) gives the time of the network of A to the one of B, and
with a further `--lead-on C` to that of C too.
The computer has an interface in both. It works on Linux so far. Without the
flag nothing here runs, and the clock is as it was.

The clock at A goes on as ever, but for one thing: it drops an Announce that
has come through this computer (see Circles). Beside it, port 2 of the same
clock gives its time at B. That port never follows, and what is heard at B does
not reach the clock at A. Its sockets are held to the interface
(`SO_BINDTOIFINDEX`: without rights from Linux 5.7), and a message of which the
system does not say the interface is not heard. Its messages are stamped in
software. It hears the PTP group alone, but for the time in which it gives:
only then does it take what is asked by unicast at B's address, from another
PTP program there too. (The clock at A, with this flag or without, does so as
well: of two PTP programs on one computer the system gives unicast to one of
them, whichever interface it came in on.)

What it does in each of its seven states about all that can happen is one
table, `crates/anyway-stream/src/leading_port/table.rs`. In short:

| When | It |
|---|---|
| At the start, and after its cable or the computer comes back | listens for 6 s (up to 48 s for a clock that announces seldom), then goes on only if it hears something it knows of that network; after a minute it asks |
| The clock at A has been locked for 16 s, nobody better is at B | gives its time: Announce every second, 8 Syncs a second, in the grandmaster's name, one step further |
| That clock is unlocked, or sends no Sync, for less than 4 s (5 s if it states one Sync in 2 s, and at most 10 s while another clock at A announces itself, which takes over there without a gap) | goes on with the last line and the last name |
| It is lost, held back by the step guard, or runs in a circle | goes on with the time it had, in its own name: priority1 250, class 248, accuracy unknown |
| It steps by more than 1 ms, or another leads with another time | holds the old time in its own name until the new lock has stood for 16 s; then one step, or with `--lead-ask` a question first |
| It comes back at B and its time there would jump by more than 1 ms, or may | the same: 16 s of lock, then a step or a question |
| Only clocks of another PTP domain are at B | is off, and looks again when none was heard for 10 s or one of its own domain is there |
| Another carries the same time on, within 1 ms | gives it on under the new name at once |
| A better clock at B gives time, or one with the same grandmaster | is quiet, and begins again once that has gone |
| A better Announce at B, no Syncs | says so and goes on |
| Another time at B in the grandmaster's name | is quiet, and says so |

**A yes is for one jump.** With `--lead-ask` a jump has a number and a figure.
The question shows them, and the yes names them. Two clocks drift, so the figure
moves all the time: that is still the jump the yes was for. When it moves by
more than 1 ms at once, or the clock at A was lost, it is another one, a yes that
still waits for the 16 s is void, and it is asked again. A yes to what was read
earlier counts while the figure is like the one read, up to about twice as large
and 2 s away. `anyway ptp` prints a question once, and again when the figure has
doubled, moved by a second or changed its direction, when another network asks it
too, and after an hour. What the time at B is, is known from what this port
gave last or what another clock gives there. After a restart or a sleep, or
when that is so old that an ordinary crystal (10 ppm) may have left it by 1 ms
(100 s), the jump is not known: that is asked about too, without a figure.
Joining is itself the yes to the first jump, if the clock at A does not step
before it. A step that the step guard at A holds back and a person accepts there
is not asked about a second time.

**A jump that is not believed.** Without `--lead-ask` it goes on after 16 s by
itself, but for two cases, in which it holds the old time and asks as with
`--lead-ask`: the clock at A came back *worse* than it was (its time was
traceable and is not now, or its clockClass is a higher number) and more than
1 ms away, as one that lost its satellites and restarted in 1970; or it is the
third jump of the time at A within 10 minutes (figures that are still to be
tried). Worse is measured against the best that any clock said of the time that
stood: a standby that leads at A for a while with the same time, or this computer
itself, takes nothing from that. A yes does, or another time from a clock that is
no worse, or a day: when only lesser clocks, or this computer's own, have led A for
24 h in a row with the same time, the best that they said is what counts from then
on, so that a good clock that was there for a minute does not make a site ask
months later. The day begins anew when the better clock is back, when A is lost,
with a jump, and with a sleep.

*Nobody has to answer for the sound to go on.* While the question stands, every
network that had the time from here keeps the last good one, all of them the same,
for as long as it takes; it drifts as this computer's crystal does. When the time
at A comes back to within 1 ms of the one held, or, after a worse clock, one that
is as good as the first gives another time for 16 s, it goes on without an answer.
Waiting is no answer: what the crystal may have drifted since the time last stood
(10 ppm) is allowed for up to the moment the doubt began, and no more after it.
After a third jump the question ends by itself too, once the clock at A has been
steady for an hour (no jump, no loss), is no worse than what stood, and gave from the
start of that hour a time that the crystal may have drifted away from since the
time last stood (10 ppm, 36 ms an hour, and the 1 ms). For this alone
clockClass 7, holdover within its limits, counts as no worse than 6. A time further
off is asked about for as long as it takes, and so is a worse clock.
Only a network whose cable
was out meanwhile gets nothing until then, as does one that is joined in between:
joining is no yes to a clock in doubt. A sleep of the computer ends the time that
is held and not the question; with none open, it is asked after a sleep only if a
worse clock's time has gone back, as nobody knows how long the sleep was. A
restart of the program forgets both. On a machine that nobody attends,
`--lead-unattended` takes these jumps too after 16 s. `anyway ptp` says so at the
start when its standard input is closed, and `anyway ptp status` shows whoever comes
later what is asked, since when, which networks get no time until then, and how to
answer.

**What it says of the time.** Never better than within 1 ms, whatever the
grandmaster says: its own stamps are taken in software. When the time at A may
be off by more than that for 10 s (`Status::time_error_ns`, and what is left of a
slew) it says within 10 ms, and beyond that
unknown; better again only after 10 minutes under half of the limit, so that
its place among other clocks does not flutter. So a clock at B that is as good
as the one at A wins: `anyway ptp-look` says it beforehand, and a lower
priority1 at A settles it.

**Circles.** Two computers that pass time in opposite directions could keep a
dead clock's name alive between them. Two locks stop that: the list of clocks
that the time came through (path trace, IEEE 1588-2019 16.2), and the steps
from the grandmaster, whose name is left at 8 of them or when they rise by 2
within 3 s.

**What it does not do.** It takes no second place behind another computer
that joins the same two networks: one gives the time, the other is quiet, and
which one is the choice of the clocks' identities. It does not say goodbye, as
PTP has no such message: B misses it after 3 to 7 s. A network B that is
silent to PTP is recognised only by what a program adds
(`LeadingPort::recognised`), and asked about otherwise.

**It leads several networks** when `--lead-on` is given more than once, up to
8, each with an interface and a subnet of its own. Each has a port of its own,
numbered from 2 in the order given, with its own state, its own limits and its
own two threads. In common they have what is decided once
(`crates/anyway-stream/src/leading_port/core.rs`):

- *One time.* All that give time give the same line under the same name. When
  the clock at A is lost, the first port that finds it so sets the line that is
  held, and the others take that one: so the networks led stay together for as
  long as it is held and no other clock leads in one of them. In simulation the
  times given at one moment, by 2, 3 and 8 ports, were the same after 12 hours.
  The held line drifts from the true time as the computer's crystal does: 10 ppm
  is 36 ms an hour. What the clock at A says is taken in the order in which it
  said it, whichever port asked.
- *One step.* When the clock at A jumps, all go on together. A port that begins
  or comes back meanwhile waits until they do, unless they stand still (no pass
  for 2 s). One that stood still goes with the others when it wakes, or asks for
  its own network if they went on without a yes that was for it too.
- *One question* about a jump at A, or about whether A is still A, with one yes
  for all. A question about one of the other networks is that network's alone.

Nothing else is shared. A pulled cable, a rival, a flood or an end in one
network changes no packet in another. Sending never waits for an interface that
takes nothing more: that message is left out. The interfaces of the computer are
listed once a second by one thread, and what it found last is used until it
finds something else, so a driver that holds up the list holds up no port. A
port whose own thread hangs for 2 s is said to (`LeadStatus::stands_still_ns`).
Another address in the same subnet, as from a DHCP server, is the same network.
`anyway ptp` starts without a network whose address no interface has yet, says so,
and joins it when it is there.
All ports have one setting: another `--lead-ask`, say, for one of them is
refused in the library. Two of the networks led that are one (a wrong cable) are
not recognised yet. Its place among other clocks while it holds the time is
priority1 250, whatever `--priority1` says.

It departs from IEEE 1588-2019 in 9.2.2.2, 9.3.3, 9.3.5, 9.5.2.3 and 16.2.3:
[conformance/ptp.md](conformance/ptp.md) has the rows.

### PTP management

A clock answers IEEE 1588-2019 clause 15 management messages in its
domain, sent to it or to all clocks (AES67 A.2.3, ST 2059-2 6.3). It is
read-only and follows the rules from the review of SMPTE ER 1009:2023
(5.8, 5.9, 5.14, 5.15):
- GET of NULL_MANAGEMENT, CLOCK_DESCRIPTION, DEFAULT_DATA_SET,
  CURRENT_DATA_SET, PARENT_DATA_SET, TIME_PROPERTIES_DATA_SET and
  PORT_DATA_SET gets a RESPONSE carrying only the data asked for.
- CLOCK_DESCRIPTION carries the profile identifier: 00-0B-5E-00-01-00
  for AES67, 68-97-E8-00-01-00 for ST 2059-2, 00-1B-19-00-01-00 and
  00-1B-19-00-02-00 for IEEE 1588's two default profiles.
- SET of NULL_MANAGEMENT gets a RESPONSE and COMMAND of it an
  ACKNOWLEDGE, each with no data: IEEE 1588 allows all three actions for
  it, and it changes nothing (2008 and 2019 15.5.3.1.1).
- Every other GET gets a MANAGEMENT_ERROR_STATUS of NOT_SUPPORTED. So
  does every other SET and COMMAND. Answers to SET and COMMAND go at most
  once a second in all: nothing can be changed over PTP, priority1
  included.
- RESPONSE, ACKNOWLEDGE, error statuses, ST 2059-2's SM TLV and messages
  addressed to another clock get no answer, so two responders cannot
  answer each other in a loop.
- Every answer goes by unicast to the address and UDP port the request
  came from, never to the group, so that one multicast request cannot
  make every clock answer to the group. This is no departure: IEEE
  1588-2008 15.3 sets no addressing for replies, and 1588-2019 15.2 lets
  a response use other addressing than its request. The port is the
  request's (2008 D.2, 2019 C.2), so a manager need not hold port 320.
  A request whose sender's address is not known gets no answer.
- A clock that only follows (`--no-serve`, ST 2059-2, or a link that is
  Wi-Fi, of a kind not known, or absent, where it never serves) gives
  clockClass 255 in DEFAULT_DATA_SET, the class of a follow-only clock
  (2008 Table 5, 2019 Table 4), and sends no Announce.
- At most 8 answers a second go to one address (bursts of 16), and 64 a
  second in all; the rest are dropped.
- Every message is counted: received, answered, NOT_SUPPORTED, ignored
  and rate-limited (`ClockStatus::management`).
- `--ptp-management off` (`PtpConfig::answers_management`) turns
  answering off, for networks that block PTP management.

linuxptp's `pmc` reads all of these. That check runs in CI against
Fedora's linuxptp 4.4, on loopback (`crates/anyway-stream/tests/pmc_interop.rs`).
The manufacturerIdentity in CLOCK_DESCRIPTION is 00-00-00, since Anyway
Audio holds no OUI.

## Not built yet

Not built yet: encodings other than L16, L24, L20, AM824 and Anyway Stream's
F32 (32-bit integer samples, and a registered float payload, of which
there is none), sending data (non-PCM) in AM824, sending at 352.8 or 384 kHz, the Mac sound card
at a rate other than 48 kHz, unicast stream
setup, following PTP over Wi-Fi, kernel or hardware
transmit timestamps, receiving redundant streams in the sound cards
(ST 2022-7 sending and receiving are built in the library and the
command: see [st2022-7.md](st2022-7.md)), control (AES70, NMOS),
and Windows support, which is planned and in flight (see [platforms.md](platforms.md#windows)).

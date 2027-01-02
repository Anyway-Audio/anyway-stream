# Troubleshooting

What the `anyway` command prints when something is wrong, and what to
do. Every quoted line is the command's own text (from
`tools/anyway-cli/src/` and the library); `{...}` stands for what it
fills in. The fixes are what was found on the test bench (one Linux
laptop, one Mac, one Dante device in AES67 mode, one managed switch); a
fix marked "not tried" is reasoning only. If none of this helps, open an
issue with the bug report form, and say which section you tried.

This page describes 0.1.0-alpha.5 and later. 0.1.0-alpha.4 lacks
`--no-serve`, serving as a clock of last resort by default, the
`Counted:` and `Played:` lines, the `!` lines, `NAME@ADDRESS`, and the
messages about sleep and about a leader sending no Sync: install
0.1.0-beta.9 (see [HELP-WANTED.md](HELP-WANTED.md), "What to run").

Before anything else: which interface is in use? Without `--interface`
the command takes the first interface with an IPv4 address and says

    Using interface {name} ({address}); choose another with --interface

If that is not the interface on the audio network (a laptop with Wi-Fi
and a wired adapter, a VPN, a container bridge), nothing below will
work. `anyway interfaces` lists the choices, one `{name}  {address}  {link}`
line each, the link being `wired`, `wifi` or `unknown`; give the
address: `--interface 192.0.2.10`.

**Then run `anyway doctor`** (0.1.0-beta.4 and later). In
5 s it checks most of what this page covers: wired or Wi-Fi, link speed,
Energy-Efficient Ethernet, multicast, an IGMP querier (with root, and
`--long` to wait out a querier's 125 s), the PTP clocks on every domain
and which leads, two clocks with one identity, DSCP, the time service,
the sessions announced and the problems in their descriptions, the ports,
the firewall's settings, the `setcap` step and real-time scheduling. Each
line is OK, WARN, FAIL or SKIP with a fix; some name the section here
to read. It only listens, apart from a test group it joins
and a small packet a second to it; it sends no PTP and changes no
setting (unless you add `--stamp-test`). Every check and what it can see on each system is in
[COMMAND.md](COMMAND.md#anyway-doctor).

## Linux: permission for PTP's ports

    error: PTP needs UDP ports 319 and 320, and this system refused port 319: ports below 1024 are reserved. Give this program leave to use them, again after each rebuild: sudo setcap cap_net_bind_service+ep <path to this program> (add ,cap_sys_nice before +ep to keep real-time scheduling).

Anything that follows or serves PTP (`ptp`, and `receive` or `send` of
a PTP stream) needs these ports. Give the binary both permissions at
once:

    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway

**A rebuild removes them**, and a second `setcap` replaces the first
rather than adding to it: build, then run `setcap` once with both. After
`cargo install`, the binary is `~/.cargo/bin/anyway`. macOS does not
ask for this.

## Linux: is it the network card's time stamps?

When the clock falls back to software stamps, or another PTP program says it
timed out waiting for a transmit timestamp, ask `anyway doctor`: its `stamps`
line says whether the card can stamp PTP packets both ways, whether its
setting is on, and which right is missing, with the command that gives it. Then stop
any PTP program on that card and run `sudo anyway doctor --interface ADDRESS
--stamp-test`: it sends PTP on a domain nobody uses and says how late the
slowest stamp came and how many did not. Late or missing stamps are the
driver's: try a newer kernel, or use `--ptp-hardware-timestamps off`; raising
another program's waiting time only hides them. A card that stamps PTP 2.0
and not 2.1, as the Raspberry Pi 5's under a filter of "PTP version 2", is set
to stamp every packet by Anyway itself; for another program, do so with
`sudo hwstamp_ctl -i IFACE -t 1 -r 1`. The card's
clock, `/dev/ptpN`, is often readable by root alone; to let every user read it
after each restart too, put `SUBSYSTEM=="ptp", MODE="0644"` in
`/etc/udev/rules.d/60-ptp.rules` (not tried).

## Real-time scheduling refused

One of these, near the start:

    Real-time scheduling was refused; packet timing will be looser.
    Real-time scheduling was refused for the receive thread; on a busy machine packets will reach the player later.
    Real-time scheduling was refused; the card's timing will be looser.

The first is `send`, the second `receive`, the third the Linux PipeWire
card. The command carries on; what suffers is timing under load. On
Linux the fix is `cap_sys_nice`, given with the `setcap` line above. What
it changes, measured on the bench laptop sending on the wire with
real-time permission: in five minutes, six packets left 0.26 to 0.46 ms
late and the rest within 0.25 ms (docs/hardware-testing.md, check 3.2).
The same laptop without it was not measured for this page. A Dante
receiver allows 2 ms by default (the bench's device did) and drops
packets later than that.
Other ways to grant real-time scheduling on Linux (a real-time limit for
the user) are not tried. On macOS the Mac card prints its own line,
`Real-time scheduling was refused; the card may miss frames when the Mac
is busy.`

## PTP does not lock

`anyway ptp status`, in another window, says what the clock does, whether it is
ready, what stops it and what to do ([COMMAND.md](COMMAND.md#anyway-ptp-status)).

The once-a-second line says where the clock is:

| Line | Means |
|---|---|
| `PTP no leader` | No leader heard on this domain. |
| `PTP locking to {grandmaster} ({n} syncs)` | A leader is heard; not yet enough measurements. Locking takes about 1.4 s at 8 Syncs a second and about 9 s at one a second: 6 of the last 8 Syncs must agree within 1 ms, then a path delay is measured. A noisier link (Wi-Fi) waits 32 Syncs (4 s, or 32 s at one a second) and then locks within 4 times its scatter, at most 10 ms, with its jitter shown (not yet checked on real Wi-Fi). |
| `PTP locked {grandmaster}  delay {d} µs  jitter {j} µs  drift {p} ppm` | Locked. |
| `PTP unsure (its time may be {t} µs off, and by half of what one direction always takes longer) {grandmaster}  delay ...` | Locked, and streams go on, but the time may be off: the leader's own clock is being corrected, or the way to it has become longer. After a correction it is `locked` again a few seconds after the Syncs agree; after a longer way, when that is over, or two minutes later if it stays. Seen all the time, look at what sets the leader's clock and at what loads the network. What one direction always takes longer than the other shows in no message, and is never in the figure. |
| `PTP grandmaster (this machine) {id} (v2.1)` | This machine is serving time, sending PTP 2.1 (`(v2.0)` with `--ptp-minor-version 0`). |

Each line ends with whether this machine serves, and why not, such as
`(following; not serving: --no-serve given)` or `(not serving: the
interface is on Wi-Fi)`; under `--ptp-profile st2059-2` the reason is
`--ptp-profile st2059-2 follows only`.

**No leader heard.** In order:

1. **The domain.** PTP has numbered domains and the command listens on
   domain 0 unless given `--domain` (domain 127 under `--ptp-profile
   st2059-2`, the ST 2059-2 default). A device on another domain is never
   heard. Check the device's own settings (the bench's Dante device was
   on domain 0) and pass the same number.
2. **The firewall** drops PTP. See "Nothing is found" below for the
   firewalld lines (UDP 319 and 320).
3. **Another network.** The device and this machine must be on the same
   network (VLAN): PTP here is multicast and is not routed.

**This machine took over when you expected it to follow.** On a wired
link the command serves time whenever its clock is the best on the
network: it announces priority1 250, priority2 128 and its true quality
(clockClass 248, accuracy unknown), which ranks it behind any clock
announcing priority1 249 or less (simulated), and says so:

    PTP: took over as grandmaster, serving its own time

A device should have been the leader but was not heard (see the list
above), or it announces priority1 251 or more, or 250 with a quality or
priority2 no better than this machine's (the best timeTransmitter clock algorithm
compares priority1 first, then quality, then priority2; a Dante AVIO in
AES67 mode announced 249 on our bench, and is followed in simulation).
Add `--no-serve` to only follow: then it never serves. When a better
clock appears (a lower
priority1, such as a Dante unit or a GPS-locked grandmaster, or better
quality at the same priority1) it is followed and this machine yields:
`PTP: yielded to {grandmaster}`.

**A leader is heard but sends no Sync.** A leader that announces itself
and sends no time:

    PTP: grandmaster {grandmaster} announces but sends no Sync; still followed, no lock, until its Syncs return
    PTP: grandmaster {grandmaster} announces but sends no Sync; another leader is followed, and it is not for {s} s

The first when it is the only leader: no time is given and no lock
claimed until its Sync messages come back. The second when another
leader is there: that one is followed, and the silent one is left out
for the seconds given (10, doubling on each repeat, at most 60). Look at
the device named: a misconfigured device, one starting up, or a switch
dropping part of its traffic. The identities printed are PTP clock
identities, eight hex bytes; the device's controller software shows its
own, to compare.

**The lock comes and goes.** `PTP: lost grandmaster {grandmaster}`,
`PTP: lock lost`, `PTP: lock regained`, `PTP: time stepped by {t}`. A
leader is taken as lost four of its announce intervals after its last
Announce, never sooner than 6 s, plus a random part of up to one
interval (IEEE 1588-2019 9.2.6.12): 6 to 7 s at one Announce a second,
8 to 10 s at one every 2 s, and longer if its Announces were seen to
come further apart (the largest of its last four gaps counts; the
interval is held to AES67's 1 to 16 s). A SMPTE ST 2059-2 leader
announcing 4 times a second is therefore taken as lost 6 to 7 s after
its last Announce (measured against ptp4l on 2026-12-15, before the
random part: 6.04 s). With `--aes67-defaults` a leader is taken as lost
three of the intervals it states after its last Announce, plus the
random part, with no 6 s floor: 6 to 8 s at one every 2 s. With `--ptp-profile st2059-2` a
leader is taken as lost three of the announce intervals it states after
its last Announce, as ST 2059-2 asks, and a random part of up to one
interval more (IEEE 1588-2019 9.2.6.12): 375 to 500 ms at 8 a second, 3
to 4 s at one a second, 6 to 8 s at one every 2 s, with no 6 s floor; an
interval stated outside the profile's 125 ms to 2 s is held to that range
and lengthened by the gaps seen. A longer interval stated is taken at
once; a shorter one only once every Announce from the leader has stated
it for a whole time-out, and a leader newly followed is timed by no less
than the profile's default of 1 s until then (3 to 4 s), so a forged
Announce stating a short interval cannot drop the leader between two of
its own Announces. That is tested in simulation and on
loopback against this program's own clock only.

A leader that states a shorter Announce interval than it keeps is not
followed at all under `--ptp-profile st2059-2`: it qualifies only with two
Announces within four of the intervals it states (500 ms at 8 a second),
so one stating 8 a second and announcing less often than every 500 ms
never qualifies, and `PTP no leader` stays. The AES67 profile waits at
least 4 s and learns the gaps it sees, so it follows such a leader. Set
the leader's Announce interval to what it sends, or follow it under
`--ptp-profile aes67`. The lock is also withdrawn when more than half of
the Syncs in two windows of eight in a row lie beyond the bound it was
claimed with (1 ms on a wired link). Check cabling
and the switch. Over Wi-Fi the lock is not dependable at all; see
"Wi-Fi" below.

**A lock that was a false one.** Within 16 s of a lock, two Syncs in a
row 50 ms or more off the time just given withdraw it at once:

    PTP: the lock to {grandmaster} was a false one (a Sync {t} off it); no time until relocked

then the clock measures afresh and says `PTP: time stepped by {t}` and
`PTP: locked to {grandmaster}` when it has the time again. Seen when the
leader's own time moves just after it starts (a device restarting).

**The path delay changed.** When the measured delay to the leader moves
by more than the lock bound (1 ms unless set):

    PTP: the path delay to {grandmaster} went from {t} to {t}; no time until relocked

the lock is withdrawn and taken again on the next Syncs, with a step or
slew said as usual. A path through another switch, or a link renegotiated
at another speed, does this; so does a host on the LAN sending forged
Delay_Resps. A delay over 10 ms, or under -1 ms, is never used (it is
not a LAN's: by multicast the one from before is kept, and the time is called
`unsure` if the Syncs moved too), nor an answer more than 1 s after its request:
`ClockStatus::delay_resps_refused` counts them.

**Another host sending as the leader.** `PTP: another host seems to be
sending Syncs as leader {identity} port {n}` means messages came under
one leader's identity that no single leader sends: one sequence number
with two different contents, two numberings advancing at once, or many
numberings begun. A misconfigured device cloned from another does this,
or a host sending PTP in its name. PTP is unauthenticated: Anyway Stream
cannot tell which is the leader's, and the time given can be pulled by
the other (`docs/robustness.md`). Find the second sender (a capture of
port 319 shows the Syncs of one clock identity from two addresses).

**"another PTP program, or another Anyway, runs on this computer".**
Another program (ptp4l, a vendor's service, a second `anyway`) has UDP
port 319 as well (`sudo ss -ulnp sport = :319` names it). Two that only
follow do no harm. But they may not hear each other, so two that may
serve can both give the time in one domain, and followers that ask by
unicast reach one of them only: let only one serve. Linux only; looked
for every 5 s.

**PTP counts.** `anyway ptp` prints a line beginning `counted:` when
any of these counts changes: Syncs dropped beyond 512 measurements and
512 exact copies a second (`syncs_refused`), exact copies of a Sync
(`duplicate_syncs`: a network delivering packets twice, not an attack,
and still measured as before), Delay_Resps not used
(`delay_resps_refused`), messages that came in on another interface or,
with `--ptp-on-link-only`, from off its subnets (`off_link_discarded`),
messages heard without the interface check while the interface could
not be found (`arrivals_unchecked`), changes of path delay that withdrew
the lock (`path_delay_changes`: a path delay that wanders, as on some
Wi-Fi), Delay_Reqs unanswered while serving (`delay_reqs_refused`), and
times the leader was contested. A climbing
count of dropped Syncs or off-link messages with a leader behaving
normally means another host is sending PTP into the domain. On Linux an
event message sent by unicast that came in on another interface is not
in `off_link_discarded` while this clock serves: the system keeps it
away. If a leader
you expect is not heard with `--ptp-on-link-only`, it is on another
subnet: leave the flag off.

**A clock followed by address.** With `--ptp-unicast-leader`, `anyway ptp`
prints a line for each address when its state changes:

| It says | Look at |
|---|---|
| `asked, no answer for 12 s` | the address, the PTP domain (a serving Anyway counts those of another), the way to it, and UDP port 320 in both directions |
| `refuses; asked again` | the clock: it does not lead now, or serves no more clients |
| `granted, but no Sync comes (a firewall on UDP port 319?)` | UDP port 319 towards this machine |
| `granted, but Delay_Reqs get no answer` | UDP port 319 towards the clock |
| `granted, but no Announce comes` | the clock: it may be starting and not lead yet |
| `answers, second choice` | nothing: a better clock is followed |
| `followed; the way to it takes over 10 ms, ...`, or the same without `followed` | a clock nearer by |
| `followed ...; Delay_Reqs get no answer, its path delay is 40 s old ...` | UDP port 319 towards the clock: after 128 s its time is no longer used |
| `messages in its name come from ... and are not heard` | a transparent clock or a router that puts its own address in |

`another program on this machine holds PTP port 319` at the start means that
another Anyway program or ptp4l runs here: stop it, as both cannot have the
messages sent to this machine.

**The stream names another clock.** At the start of a `receive`:

    warning: the stream is timed by grandmaster {grandmaster}, but this network's grandmaster is {other}

The stream's description says which clock its sender follows. If the
two differ, sender and receiver are not on one clock: there are two
leaders, or the sender was started before the leader changed and has
not announced again. Find out which device is the leader (`anyway ptp
--no-serve --seconds 30`).

**A device ignores Anyway Stream's PTP.** Anyway Stream writes PTP version 2.1
(IEEE 1588-2019) by default. A device that does not answer it, or never
shows Anyway Stream as a leader or follower, may refuse 2.1: try
`--ptp-minor-version 0` (PTP 2.0, IEEE 1588-2008) on `ptp`, `receive`,
`send` or `card`. Each says which version it sends as it starts.

**No lock in time for a receive.** `receive` waits up to 15 s, then
times the stream from its own packets and says so:

    Timing from the stream's own packets: no PTP lock in 15 s.

The audio plays at a steady delay, not in step with other devices. If
the lock comes later: `PTP lock is now available; restart to use it.`

**The stream's media clock is the sender's own.** A description with
`a=mediaclk:sender` says the stream's timestamps are not tied to the
reference clock, so `receive` does not start PTP for it and times it
from its packets:

    Timing from the stream's own packets: its description says its media clock is the sender's own (mediaclk:sender), not derived from PTP.

That is expected, not a fault. A `mediaclk` form Anyway Stream does not know
is timed the same way, and says so. If a receive that started by PTP
later reads the stream's description again and it says `mediaclk:sender`
(after the sender restarted), it says `The stream's description changed
its media clock: direct=0 → sender.` and goes on from the packets, if
the stream was held or its packets no longer follow PTP; otherwise it
says the change was ignored and plays on by PTP.

**The description's address is not this machine's.** A unicast
description whose connection address is another machine's (some devices
write their own) prints `warning: the description says the stream is
sent to ...` at the start. The stream is still received on its port,
on every address of this machine; the warning only says the description
did not name it. The
reverse, for a receive started on a `mediaclk:sender` stream, is
followed only with a PTP time, which `receive` does not have there: it
says `... still played from the packets' arrival. Receive the stream
again to play it by PTP.`

## Nothing is found

`anyway discover` listens for 35 s (`--seconds` to change it) and
prints one line per stream:

    + {stream}  from {address}
    - "{name}" withdrawn
    ! {stream left out}  from {address}

then a count, `{n} session(s) announced over SAP, {m} listed by RAVENNA
devices.` Devices repeat announcements about every 30 s, so give it the
whole 35 s. `receive "name"` looks for up to 35 s and then stops with
`error: no stream named like "{name}" was found; heard: [{names}]`.

If nothing is heard:

1. **The interface** (see the top of this page).
2. **The firewall.** On Fedora Workstation the default zone opens UDP
   1025 and up, so only PTP needs opening; stricter zones need the rest.
   For a test session, on the wired interface's zone:

       sudo firewall-cmd --add-port=319-320/udp     # PTP
       sudo firewall-cmd --add-port=9875/udp        # SAP
       sudo firewall-cmd --add-port=5004/udp        # the audio
       sudo firewall-cmd --add-port=5005/udp        # RTCP, for unicast streams
       sudo firewall-cmd --add-port=5353/udp        # multicast DNS (RAVENNA browsing)
       sudo firewall-cmd --add-protocol=igmp        # or a stream stops after about a minute

   Without `--permanent` these last until the firewall reloads or the
   machine restarts. Other firewalls: the same ports and IGMP.

   On Windows the firewall drops what arrives for a program that has no
   inbound rule: PTP, announcements and audio, with no error (`PTP no
   leader` beside a leader that others follow). Sending needs no rule.
   `anyway doctor` reads the rules and prints the command that makes one,
   to be run in PowerShell as administrator:

       New-NetFirewallRule -DisplayName 'Anyway' -Direction Inbound -Action Allow -Profile Private -Program 'C:\path\to\anyway.exe'

   The rule is for the program at that path: one in another folder needs its
   own. Windows asks by itself only when somebody is signed in at the screen,
   not over SSH, and Cancel there makes a rule that blocks.
3. **The device is not in AES67 mode.** A Dante device announces AES67
   streams over SAP only when AES67 mode is on for it in Dante
   Controller, and only for the streams made as AES67 (multicast; the
   bench's device used a 239.69.x.x group and 1 ms packets).
4. **RAVENNA devices** are found over multicast DNS, which needs UDP
   5353. If the command prints `Not looking for RAVENNA sessions:
   {error}`, that part could not start (often another program holds the
   port without sharing it); SAP streams are still found. Without
   multicast at all: `--dns-domain` asks an ordinary DNS server for the
   sessions, and `receive --rtsp rtsp://{device}/by-name/{session}` or
   `--sdp {file}` skips finding altogether. Note: no RAVENNA device has
   been tried yet.
5. **The switch.** See the next section.

## A stream starts, then stops after about a minute

The status line shows `0 pkt/s`, PTP stays locked, nothing is counted
lost. This is multicast being cut off by the network, not Anyway Stream:

- **The machine's firewall drops IGMP.** The switch or router asks every
  so often who still wants each multicast group; if the question is
  dropped, the machine never answers and the network stops sending.
  Seen on the bench three times out of three, 64 to 71 s after the
  receive joined, with UDP 5004 open. Fix:
  `sudo firewall-cmd --add-protocol=igmp`.
- **IGMP snooping with no querier.** A switch that snoops IGMP sends a
  group only to ports that asked for it, and it learns that from the
  answers to a querier's questions. With snooping on and no querier on
  the network (a router or a switch set to be one), memberships lapse
  and streams stop. Turn on a querier on the switch, or turn snooping
  off. Not seen on the bench, and the fix not tried there: this is how
  IGMP snooping is meant to work.

A stream that stops after much longer than a minute (`No packets for 5 s:
the stream stopped after N s`), or while the network interface is away,
is the sender or the network stopping, not this: `receive` leaves out the
IGMP advice then. When packets return after such a stop, the sequence gap
is counted as `missed while the stream was away`, not as lost (a Dante
device power-cycled while received continued its numbers across the
restart, 22.5 s of them). The advice to raise `--link-offset-ms` is held
back for a few seconds after a stop, sleep, interface return or sender
restart.

## Late or lost packets on Wi-Fi

Receiving over Wi-Fi works only for listening or measuring, and only
with the stream timed from its own packets:

    anyway receive "name" --interface {wifi address} --stream-clock --play

It says `Timing from the stream's own packets: --stream-clock.`, and the
status line reads `stream-timed`. What was measured on one network (one
device, one laptop, five minutes each; docs/hardware-testing.md, section
5):

| Wi-Fi | Packets lost | Delay settled at |
|---|---|---|
| 2.4 GHz, multicast sent as multicast | 94 % | never |
| 2.4 GHz, multicast sent to each client separately | 4.3 %, in bursts | 500 ms (the most the receive then allowed) |
| 6 GHz, 160 MHz, multicast sent to each client separately | none of 300,201 | 118 ms, 232 ms after one stall |

So: use the 5 or 6 GHz band, and set the access point to send multicast
to each client separately (UniFi calls it Multicast Enhancement). The
delay rises when packets run late and says so:
`Delay raised to {ms} ms: packets were running late, or the sound card
needed longer.` Lost audio is faded at its edges and counted
(`{n} gaps faded`), not clicked.

Over Wi-Fi this machine never serves PTP (`not serving: the interface
is on Wi-Fi`), following PTP is not dependable, and **a stream sent over
Wi-Fi reaches a Dante receiver in pieces** (measured: packets took 19.8
ms on average and 174 ms at worst, against the receiver's 2 ms). Send
from a wired interface.

Late audio on a wired link that the delay cannot cover is said, at most
every 10 s:

    warning: audio is arriving {ms} ms late, beyond the {max} ms the delay can cover: it plays as silence (counted as packets late).

## A stream marked "!" in discover

    ! "{name}" (port {port}) left out: over the limit: {rate} Hz, over 384000 Hz
    ! "{name}" (port {port}) left out: over the limit: {rate} Hz and {channels} channels need a {n} MiB receive buffer, over 64 MiB

A stream can also be marked as protected:

    ! "{name}" (port {port}) left out: protected (SRTP): this build cannot read it

Its media line names a secure profile (`RTP/SAVP`, `RTP/SAVPF`), or its
description has an `a=crypto` or `a=key-mgmt` line: its audio is encrypted, and Anyway Stream cannot decrypt it. It is not
offered, and `receive` of it stops with `error: the stream ...; refusing
to receive it`, rather than play noise. Turn the sender's encryption
off to receive it. A stream playing when its description turns
protected goes silent with that reason, and plays again if a readable
description from the same sender follows; if it stays protected for 120 s,
or the stream stops, the session ends. A media line naming another profile than `RTP/AVP`
that is not secure (`RTP/AVPF`) is marked `! ... left out: transport
profile "RTP/AVPF" is one this build cannot read`.

Anyway Stream does not take streams beyond its limits: sample rates above
384 kHz, and streams whose receive buffer would pass 64 MiB (more than
256 channels at 48 kHz, 128 at 96 kHz, 64 at 192 kHz, 32 at 352.8 or
384 kHz). The stream is listed so you know it is there, and
`discover` ends with `{n} stream(s) left out (marked !): over a limit,
protected (SRTP) or in a profile it cannot read, not offered.` A `receive` of it stops with `error: the stream`
and the same words as the `!` line. These limits are fixed in this version
(see docs/robustness.md); if a real device needs more, open an issue.

## More than one stream with that name

    error: more than one stream is named like that: "{name}" from {address}, "{name}" from {address}; give a name exactly (as printed), or NAME@ADDRESS

`receive` matches part of a name, and never picks the first of several.
Give the whole name as `discover` prints it, or the name and the
sender's address: `anyway receive "Mix@192.0.2.20"`. Names from the
network are printed escaped, so a name with control characters shows
them as escapes; either form matches.

## Crunchy or stuttering audio at a Dante device playing our stream

The device plays the stream with crackles or breaks, and Dante
Controller shows latency peaks of tens of milliseconds, while `anyway-stream
send` reports its packets on time and PTP locked, but with a jitter
above about 10 µs on a wired link (the `PTP locked ... jitter ... µs`
line). The switch is interfering with PTP. `receive`, `send` and `ptp` say
so on Linux, once per run, when PTP has stayed locked on a wired link for 60 s with
the jitter above 10 µs (both figures come from one network and are not
verified on others); other devices may then disagree with this machine
about the time. If it has an AES67 or Pro AV
profile (or a setting for PTP or audio-over-IP traffic), turn it on.
The hint names this machine's own network adapter as the other cause (USB
adapters often add jitter). On macOS with a USB adapter, tens of
microseconds is normal and harmless, and the hint is not given there.
The machine that measures matters as well: load on it, and its power saving
(running on battery is one case), raise the jitter it reads. On one Linux
laptop with a USB network adapter, on the same network, the jitter was 24 to
108 µs while it was compiling on mains power and 4 to 8 µs when idle
(measured 2026-12-16). Measure on an idle machine, on mains power.
Seen with one maker's switch: after the change the jitter fell to about
2.5 µs and Dante Controller's peak latency to 1.3 ms, and the audio was
clean. Other switches have not been tried.

## The network interface went away

A cable pulled, an adapter unplugged, Wi-Fi dropped. `send` says

    The network interface went away: sending held (the stream keeps its time) until it is back.
    The network interface is back: sending again, and announcing the stream again ({n} packets held).

`receive` holds its playout, counts the silence as `the network
interface was away` and the packets missed as `missed away` (not lost),
and joins the stream again within about a second once the address is
back. If reading fails for another reason: `Reading from the network is
failing: {error}.` then `Reading from the network works again.` If the
receiving thread ends for good: `The receiving thread has stopped; no
more packets will arrive.` and the command ends with `error: stopped
receiving: {reason}`. A `send` whose every packet failed ends with
`error: no packet could be sent. Check that the interface is up and has
a route to the destination`.

A `send`'s sockets are bound to the interface's address and send
multicast out of it. On a Mac, the plain `send` recovered by itself on
its old sockets after a 49 s adapter pull; a `card` send once stayed at
0 packets a second after a 15 s pull (why is not known). So, as a
fallback only: while the interface is away, `send` looks for the address
at most once a second, and if its sends still fail a second after the
address is back, opens its sockets again, as they were opened at the
start. An open that fails (the
address not usable yet: `os error 49` on macOS, 99 on Linux, 10049 on
Windows) is not final: `send` stays held and tries again after 1 s,
then 2, 4, up to every 30 s, until it works or the command is stopped.
The stream keeps its time throughout: the packets held are numbered and
stamped as if sent, as before. A send whose every packet fails for
another reason for a second opens its sockets again the same way. A PTP
clock sets its sockets' sending interface again once its groups are
joined again, with the same retries, and counts as away until that
works.

So far this is tested with a faked loss on loopback (including sockets
that stay broken until opened again, and opens that fail three times),
and with the device's cable pulled on Linux (the sender kept sending and
relocked); pulling the machine's own adapter is not yet checked. **That
opening the sockets again makes a Mac's send recover after an adapter
pull is not verified on a Mac**: the pull has not been repeated since.

## The machine slept

A laptop's lid closed, suspend, macOS sleep. The command notices on
waking and says so:

    PTP: resumed after sleeping {t}; no time until relocked
    PTP: resumed after sleeping {t}; stopped serving, listening again

`send` holds until PTP has a time again:

    Holding after the machine slept: waiting for PTP.
    Sending again: PTP has a time after the sleep (held {n} packets, {t} s).

and if it waits long, `Still holding after {t} s: no PTP leader heard
since the machine slept, and this machine does not serve ({why}).`
`receive` counts the silence as `the machine slept` and the packets
missed as `slept`, not lost. After the wake nothing measured before it
is used: messages queued over the sleep are discarded, and the lock
needs 6 of 8 Syncs measured after it to agree within 1 ms, and a path
delay measured after them. One Linux laptop has been suspended while
receiving (19 s): it recovered by itself but not cleanly, PTP claiming a
lock while its measurements scattered by milliseconds; that is fixed on
`main`, not yet tried again on the machine. Suspend while sending is not
yet tested.
After a wake the system clock is often a second or more wrong, and an NTP
daemon (chrony, `journalctl -u chronyd`: `System clock wrong by ...`)
then slews it, by default at up to 8 % for some 15 s. On Linux
Anyway Stream times by `CLOCK_MONOTONIC_RAW`, which no NTP daemon moves, so
that correction does not move PTP's time (fixed on `main`, not yet tried
on hardware; up to 0.1.0-alpha.5 it timed by `CLOCK_MONOTONIC`, slewed
with the system clock, and a lock was withdrawn and took some 15 s to
settle after such a wake).

For a long run, keep the machine awake, and on mains power if you can:
waking also restarts what the machine powers over USB (a USB network
adapter, or a device powered from it).

    systemd-inhibit --what=sleep:idle anyway receive "name" --seconds 3600     # Linux
    caffeinate -i anyway receive "name" --seconds 3600                          # macOS

`--seconds` counts real time, any time asleep included.

## Dante specifics

- **Dante Controller does not list Anyway Stream's stream (Mac).** On a Mac
  with both Wi-Fi and a wired adapter up, Dante Controller was seen to
  join the announcement group (SAP, 239.255.255.255 port 9875) on Wi-Fi
  only, so it never heard announcements on the wired network. Put Dante
  Controller on the wired interface. Not confirmed as the whole cause;
  with that, it listed the stream.
- **A USB-powered Dante adapter powered over PoE does not appear as a
  sound card on a Mac.** Seen with a Dante AVIO USB-C adapter: powered
  over PoE it powers its USB-C cable instead and the Mac charges from
  it. Turn PoE off on its switch port so the computer powers it.
- **AES67 mode is multicast only** on Dante devices, so unicast cannot
  be tried with them.
- **Turn AES67 mode on, and restart the device.** In Dante Controller,
  AES67 mode must be on for the device, and the device restarted after.
- **Addresses and packets.** The streams use addresses in
  239.69.0.0/16, with 1 ms packets.
- **A device announces a stream only once a multicast flow is created
  for it.** Until then `discover` will not list it.
- **A managed switch with an "AES67" or pro-AV profile: turn it on.**
  Measured here on 2026-12-14 on a UniFi switch. Before: a Dante
  receiver showed 20.6 ms peak latency and crackling audio, and our PTP
  jitter was 11 to 18 µs. After: 1.3 ms peak, clean audio, jitter 1 to
  3 µs. See also "Crunchy or stuttering audio" above.

## Still stuck

Open an issue with the bug report form. It asks for the version, the
system, the network, the command and its closing lines. Replace the
addresses, host names and clock identities you do not want public
before you paste.

# Testing against hardware

How to check Anyway Stream against a real device, what has been checked so far,
and how to carry on from another machine. Written so that someone (or an
assistant) starting cold on a Linux laptop has everything needed.

## The bench

- A Dante AVIO USB-C adapter: a 2-in/2-out Dante device with one network
  jack, in AES67 mode. It is the only AES67 device on the bench.
- A managed switch network with DHCP (UniFi), IGMP snooping on.
- USB network adapters. The checks below were made with one (a 2.5 Gb
  Realtek RTL8156), moved between the computers.
- A Mac and a Linux laptop (Fedora). Dante Controller runs on the Mac only.

Before unplugging the network adapter from the Mac: Dante Controller must
still be able to reach the AVIO, so put the Mac's Wi-Fi on the same network
(VLAN) as the AVIO first. Without that, the steps that need Dante
Controller (routing Anyway Stream's stream to the AVIO, watching its clock
status) cannot be done while the adapter is on the Linux machine.

## What has been checked (2026-12-12, macOS, through one switch)

| Check | Result |
|---|---|
| Follow the AVIO's PTP clock | Pass. Locks in a few seconds; jitter 40-100 µs with the USB adapter and kernel arrival timestamps. The AVIO announces priority 249/120, class 248. |
| Find its stream over SAP | Pass. Listed as L24/48000/2, 1 ms, port 5004, group 239.69.x.x. |
| Receive it with a tone playing into the AVIO, 45 s | Pass. 44,980 packets, none lost, late or reordered, no gaps; PTP jitter 25-33 µs. The received tone is 1000.0000 Hz at -20.0 dBFS with no breaks. The AVIO's USB side is 16-bit, so a 24-bit file is rounded on the way in. |
| Send to the AVIO | Open. Dante Controller listed Anyway Stream's stream as an AES67 transmitter once, on 2026-12-13, with Dante Controller on the wired interface and a send running (`anyway card --send`). The AVIO playing a stream sent from the Mac is still unchecked. See "Known problems". |

Not yet checked on macOS: the AVIO accepting our stream, clock roles, long
runs.

## What has been checked on Linux (2026-12-12, Fedora 44, through the same network)

A Framework laptop, kernel 7.3, PipeWire 1.6, the same USB network adapter
(software timestamps only: `ethtool -T` shows no hardware clock, so
hardware timestamps cannot be tried on this bench). The numbers of the
checks are those under "The checks, in order".

| Check | Result |
|---|---|
| 1.1 Tests | Pass, after fixes. The first run found that Linux stamps a packet with the time it was read, not the time it arrived, for a short while after a socket asks for stamps (#12). |
| 1.3, 1.4 The AVIO as a sound card | Pass. Listed by `lsusb`, ALSA and PipeWire, 2 in and 2 out, 48000 Hz, 24-bit and 16-bit (so 24-bit audio is carried whole, unlike on the Mac). The raw ALSA device gives integer samples (#16); through PipeWire it is `--device pipewire`. |
| 2.1 Follow the AVIO's clock, 120 s | Pass, with permission (see "Setting up"). "Arrivals stamped by the kernel"; locked in 2 to 3 s; never unlocked. Jitter 100 to 235 µs while the adapter carries nothing else, 3 to 35 µs while a stream is being sent or received. Not explained. |
| 2.2 Find its stream | Pass. |
| 2.3 Receive a tone played into the AVIO, 60 s | Pass. 59,982 packets, none lost, late or reordered. The file holds 999.9999 Hz on both channels, no breaks, true 24-bit. |
| 2.4 The same, played on the laptop's speakers | Pass after fixes (#14). At the then default of 40 ms the speakers' own buffering left a negative margin and part of every block was silence; the default is now the card's own delay, measured, plus 10 ms (53 ms here, margin +9 ms, no resyncs). The maintainer listened: clean. |
| 2.5 Receive for one hour | Pass, for eight hours (2026-12-14, on Fedora 45 after an upgrade from 44, a build of main at ea01724, `receive --no-serve --seconds 28800`, unattended, sleep inhibited, the laptop busy with builds): 28,799,530 packets, none lost, late, reordered or duplicate, no sender restart; PTP locked on all 28,800 status lines, jitter 4.7 µs on average. The AVIO sends silence, so the audio was not checked. Before that, the first try stopped 71 s in and never resumed, for a reason outside Anyway Stream: the laptop's firewall dropped IGMP (see "Setting up"). |
| 3.1 Send | Pass. Dante Controller lists a stream sent from Linux as an AES67 source, and the AVIO subscribes to it with no clock warning. Seen with the laptop on Wi-Fi (below); on the wire only the sender's side was measured: 49 s on the AVIO's clock, packets 0.006 ms late typically, 0.02 ms at worst, no resyncs (with #24; before it, some runs had a fifth of their packets 0.3 to 0.7 ms late). |
| 3.2 The AVIO plays our stream | Pass on the wire. With the laptop sending from the wired adapter and real-time permission, the AVIO played the tone for 302 s, recorded from its USB side: 1000.0000 Hz, -20.00 dBFS, THD+N -129.5 dB on both channels, with no silences or steps. The sender followed the AVIO's clock with 6 to 9 µs of jitter; in those five minutes six packets left 0.26 to 0.46 ms late and the rest within 0.25 ms. Dante Controller was not watching (it needs the one wired adapter), so its latency figures and warnings were not read; the AVIO took the stream up by itself because it was sent to the address it had subscribed to over Wi-Fi (`--dest`). Not over Wi-Fi: with the laptop sending over Wi-Fi, the AVIO played the tone on both channels, recorded from its USB side, but in pieces: about a quarter to a half of the recording was silence, most of it holes of 1 to 5 ms and a few of over 100 ms. The AVIO allowed 2 ms; Dante Controller showed the packets taking 19.8 ms on average and 174 ms at most. So a stream sent over Wi-Fi does not suit a Dante receiver. |
| 3.3 An hour of 3.2 | Not passed. A run was stopped at 20 minutes: the AVIO played the tone but dropped 1 or 2 ms of it 286 times (about 450 ms in all), because the sender now and then sent two packets about 2 ms late and the AVIO allows 2 ms. The cause is outside Anyway Stream, in this laptop's display driver; see "Known problems". |
| 4.1 Grandmaster-capable at the default priority | Pass. Stays a follower of the AVIO. |
| 4.2 Grandmaster at priority 100 | The AVIO follows an outside PTPv2 leader: once Anyway Stream took over, the AVIO's own announcement named Anyway Stream's clock, and its stream, received for 30 s on that clock, lost nothing (29,977 packets). Anyway Stream's identity was the same in three runs. When Anyway Stream stopped, the AVIO was grandmaster again within about 20 s. |
| 4.3 Pull the AVIO's cable | Pass. With the cable out for 10 s the sender said that it heard no leader for 19 s, was locking for 2 s, then locked again (jitter 4 to 5 µs); it kept sending throughout, with no resync and no restart. The AVIO's output was silent for 21.1 s and then played the tone again by itself, clean for the 66 s recorded after. |
| The PipeWire sound card (`send --card`) on the AVIO's clock | Pass; see `linux-sound-card.md`. The AVIO plays what a program plays into the card: clean for 2 minutes, and for 5 minutes but for one 5 ms silence, cause not known. |

## Known problems

- **The AVIO does not appear as a sound card on a Mac when it is powered
  over PoE.** It then supplies power down its USB-C cable; the Mac charges
  from it (10 W) and never starts USB. An iPhone works. Fix, confirmed:
  PoE off on the AVIO's switch port, so the computer powers it. It then
  appears as "Dante USB I/O Module". Expect the same on Linux; check with
  `lsusb` and `aplay -l`.
- **Dante Controller did not list Anyway Stream's stream** (on the Mac, at
  first). It listed it once, as an AES67 transmitter, on 2026-12-13, with
  Dante Controller on the wired interface and a send running (`anyway-stream
  card --send`). A stream sent from Linux was listed earlier (check 3.1,
  the laptop on Wi-Fi). The AVIO playing a stream sent from the Mac is
  still unchecked. Found before that: with both Wi-Fi and the wired
  adapter up, Dante Controller on the Mac had joined the announcement
  group (239.255.255.255, port 9875) on Wi-Fi only, so it never heard
  announcements made on the wired network. Not yet confirmed as the whole
  cause. Compared with the AVIO's own
  announcement, ours differs only in lacking `a=keywds:Dante` and an `i=`
  line, in attribute order, and in ending lines with LF or CRLF.
- **Send timing is uneven on the Mac.** Most seconds the worst packet
  leaves 0.05 ms late; some seconds reach 9-12 ms (on battery). On Linux
  with real-time permission the worst is about 0.2 ms, once the sender
  stopped letting the processor fall into a deep sleep between packets
  (#24).
- **On a laptop with AMD graphics, the screen can hold up the sender for
  2 ms.** Seen on the Framework (Fedora 44, kernel 7.3): about twice a
  second, in stretches lasting minutes, two packets leave 1.7 to 2.8 ms
  late, with or without PTP, whatever CPU the sender is on and with
  real-time priority. A kernel trace (`trace-cmd`, events `sched`,
  `irq`, `timer`, `workqueue`) showed why in all 33 stalls it caught: the
  display driver's `amdgpu_dm_crtc_vblank_control_worker` runs on the
  sender's CPU for 2.1 to 2.5 ms with interrupts off, so the timer that
  should wake the sender cannot fire. The stalls fall on a half-second beat and
  came while the lock screen or a terminal was showing, so the likely
  trigger is a blinking cursor waking the panel from its power saving
  twice a second; that was not confirmed. One 7-minute stretch had a
  single late second. A Dante receiver set to 2 ms
  drops those packets. Not yet tried: turning the panel's power saving
  off (the driver's `dcdebugmask` option) was tried afterwards, with the
  sound card runs in [linux-sound-card.md](linux-sound-card.md): no packet
  left more than 0.6 ms late in about 18 minutes of sending, which is
  encouraging and not proof, and an hour has not been run. Not yet tried: a
  receiver set to 5 ms, which should ride through it.
  Anyway Stream cannot prevent it from inside.
- **The first status line of `anyway receive` shows gaps of about 18 ms.**
  Start-up only: reading begins before the first packets are in. To fix.

## Setting up the Linux machine

    sudo dnf install -y gcc alsa-lib-devel git ethtool tcpdump alsa-utils
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh     # if Rust is not installed
    git clone https://github.com/Anyway-Audio/anyway-stream && cd anyway-stream
    cargo test --release          # first run of the tests on Linux: record every failure
    cargo build --release

The tests that send and receive real multicast (`crates/anyway-stream/tests/sessions.rs`
and one in `receive_session.rs`) run on the loopback interface by default,
so that no device on a real audio network hears their announcements and
audio (groups 239.69.250.x, and SAP's 239.255.255.255). The first of them
checks that multicast works on loopback by sending one packet to a private
group and hearing it; if it does not, they print `skipped: set
ANYWAY_STREAM_TEST_INTERFACE` and pass without running. To run them on a real
interface, say which by its IPv4 address, on a network where that does no
harm:

    ANYWAY_STREAM_TEST_INTERFACE=192.0.2.10 cargo test -p anyway-stream --test sessions

The variable is never guessed from the machine's interfaces. A value that is
not an IPv4 address fails the tests.

The firewall will silently drop what Anyway Stream listens for. Fedora
Workstation's default zone already opens UDP ports 1025 and up, so there
only the PTP line is needed; the rest are for stricter zones. For the test
session, on the wired interface's zone:

    sudo firewall-cmd --add-port=319-320/udp     # PTP
    sudo firewall-cmd --add-port=9875/udp        # SAP
    sudo firewall-cmd --add-port=5004/udp        # the audio
    sudo firewall-cmd --add-port=5353/udp        # multicast DNS (RAVENNA browsing)
    sudo firewall-cmd --add-protocol=igmp        # or a stream stops after about a minute

(Without `--permanent` these last until the firewall reloads or the
computer restarts; after a restart `send` says there is no PTP leader.) If a step
below hears nothing, check this first, then IGMP snooping on the switch.

The IGMP line is needed even where the ports are open, Fedora
Workstation included. The network asks every so often who still wants
each multicast stream; the firewall drops the question, the computer
never answers, and the network stops sending. Seen here three times out
of three: the AVIO's stream stopped 64 to 71 seconds after `receive`
joined it and never came back, while PTP stayed locked and nothing was
counted as lost. With the line added it ran on.

Two things need permission on Linux, and one command gives both:

    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway

- PTP's ports (319 and 320) are below 1024, which Linux keeps for root.
  Without `cap_net_bind_service`, anything that follows or serves the
  clock (`ptp`, and `receive` or `send` of a PTP stream) stops with an
  error naming the ports. macOS does not ask.
- Real-time scheduling. Without `cap_sys_nice`, `anyway send` says it
  was refused and timing is looser.

A second `setcap` replaces the first rather than adding to it, and a
rebuild removes both: build first, then run it again.

## The checks, in order

`A` below is the wired adapter's address, from `target/release/anyway
interfaces`. Every command takes `--interface A`. Keep the exact command and
its last ten lines for each step.

### 1. Linux itself

1. `cargo test --release` passes. Also run the one test that needs the
   internet: `cargo test -p anyway-stream --release -- --ignored real_dns`.
2. `ethtool -T <adapter>`: record what timestamps the adapter offers. This
   decides whether hardware timestamps can be built with this bench.
3. `lsusb` and `aplay -l` with the AVIO's USB plugged in: is it a sound
   card here? With PoE on and with PoE off.
4. `target/release/anyway devices`: are the AVIO's input and output
   listed, and at 48000 Hz? (PipeWire may own the card; that is fine if
   it is listed.)

### 2. Listen only (nothing is sent that could disturb the network)

| # | Do | Pass |
|---|---|---|
| 2.1 | `anyway ptp --interface A --seconds 120` | Says "arrivals stamped by the kernel" (first real run of that path on Linux). Locks within 15 s. Record delay, jitter, drift; compare with the Mac's 40-100 µs. |
| 2.2 | `anyway discover --interface A` | The AVIO's flow is listed within 35 s. |
| 2.3 | Play a tone into the AVIO: `speaker-test -D <AVIO device> -c 2 -t sine -f 1000` (set a modest level with `alsamixer`). Then `anyway receive "AVIO" --interface A --wav avio.wav --seconds 60` | 1000 pkt/s, lost 0, late 0, gaps 0 after the first line. Peak is not "silent". The WAV holds an unbroken 1 kHz tone. |
| 2.4 | 2.3 with `--play --device "<built-in speakers>"` | Margin stays positive at the default (the card's own delay, measured, plus 10 ms); resyncs 0; sounds clean. |
| 2.5 | 2.3 for one hour (`--seconds 3600`) | Same figures throughout; the "card" ppm figure settles and stays. |

### 3. Send to the AVIO (needs Dante Controller on the Mac)

| # | Do | Pass |
|---|---|---|
| 3.1 | `anyway send --interface A --name "Anyway test" --level -20` | Dante Controller lists "Anyway test" as an AES67 source. First proof that a real device accepts our announcement. |
| 3.2 | Route it to the AVIO's two receive channels. Record the AVIO's input: `arecord -D <AVIO device> -f S24_3LE -r 48000 -c 2 -d 30 in.wav` | Subscription goes green; no clock or late-packet warnings; the recording is a clean tone. |
| 3.3 | Leave 3.2 running an hour; read the subscription's latency histogram. | No late packets. |

If 3.1 fails, keep the output, a screenshot of Dante Controller, and a
capture of both announcements for comparison:
`sudo tcpdump -i <adapter> -w sap.pcap udp port 9875`.

### 4. Clock roles

| # | Do | What we learn |
|---|---|---|
| 4.1 | `anyway ptp --grandmaster --interface A` | Anyway Stream should stay a follower: the AVIO (priority 249) outranks the default 254. |
| 4.2 | `anyway ptp --grandmaster --priority1 100 --interface A` | Whether the AVIO follows an outside PTPv2 leader (watch Clock Status in Dante Controller). Either answer is a result. Anyway Stream's identity should come from the adapter's hardware address and be the same every run. |
| 4.3 | With 3.2 running, pull the AVIO's network cable for 10 s. | Anyway Stream reports it, relocks, and carries on without a restart. |
| 4.4 | 4.2 with the default `--ptp-minor-version 1` (IEEE 1588-2019 headers) | Whether the AVIO still follows when every message says PTP 2.1. Then 3.2 at the default (Anyway Stream following the AVIO): the status line should read `(v2.0)` for the AVIO's version, and the AVIO should answer Anyway Stream's Delay_Req. If either fails, 2.1 goes back off by default. Both checks done and met (record: Linux, Anyway Stream sent 600 s and a Pi running Anyway Stream received it, 0 lost, and Anyway Stream received an AVIO stream 600 s at 2.1, 0 lost, 0 late, the AVIO's grandmaster answering its 2.1 Delay_Reqs; macOS 27.3, receive and send 600 s each at 2.1, 0 lost, one lock, path delay measured; Dante AVIOs followed Anyway Stream serving at 2.1). Other makers' gear at 2.1 is untested. |

### 5. Receiving over Wi-Fi (5.1 run on 2026-12-12 and 13; the rest not yet)

For a laptop that only needs to hear or measure a stream. The laptop's
Wi-Fi must be on the same network as the stream: multicast does not
cross between networks unless it is routed. Nothing here follows PTP, so
the delay is steady but unknown, and the output does not line up with
other devices.

| # | Do | Pass |
|---|---|---|
| 5.1 | `anyway receive "name" --interface W --stream-clock --play` (W is the Wi-Fi address) | Says "Timing from the stream's own packets". Within 10 s the line reads "stream-timed" with a rate in ppm that settles and stays. |
| 5.2 | 5.1 for one hour | After the first minute: no "Delay raised" line, resyncs unchanged. Lost audio shows as "lost" and "gaps faded", not as clicks. |
| 5.3 | 5.1 with `--device` naming a loopback device that a measurement program reads | The program's delay finder gives the same delay at the start and end of 5.2. |
| 5.4 | 5.3 with `--hold-delay`, when the reference signal reaches the measurement program by another path | Phase at high frequencies drifts more slowly than without it. |

What the first runs showed, on a UniFi network with a laptop playing a
device's stream through its own speakers for five minutes:

| Wi-Fi | Packets lost | Delay settled at | Heard as |
|---|---|---|---|
| 2.4 GHz, multicast sent as multicast | 94 % | never | nothing usable |
| 2.4 GHz, multicast sent to each client separately | 4.3 %, in bursts every few seconds | 500 ms (the most allowed) | plays, drops out often |
| 6 GHz, 160 MHz, the same setting | none of 300,201 | 118 ms, 232 ms after one stall | clean, three short dropouts |

So two things are needed, and neither is in Anyway Stream's hands:

- **The access point must send multicast to each client separately**
  (UniFi calls it Multicast Enhancement or multicast-to-unicast). Without
  it the stream is sent at the slowest rate and almost none arrives.
- **Use the 5 or 6 GHz band.** On 2.4 GHz the laptop stopped hearing the
  access point for a few hundred milliseconds every few seconds, and
  what was sent meanwhile was lost; no delay makes up for that.

Even on a good link, packets reach a laptop in bunches some 80 ms apart,
so the delay settles above 100 ms. It is raised when packets run later
than it allows and is not lowered again.

If the stream is not found, the announcements (SAP) may not be reaching
Wi-Fi: give the description directly with `--rtsp` or `--sdp`. If no
packets come, the access point may be holding multicast back; look for a
setting that sends multicast to each client separately.

### 6. ST 2022-7: one stream on two legs (not yet run)

Anyway Stream to Anyway Stream: one machine sends on two legs, another
receives both and plays each packet from whichever leg brings it first.
Two forms; the first needs nothing beyond the bench, the second a second
wired adapter on each machine (a USB Ethernet adapter will do) and, for
two real networks, a second switch or a VLAN.

- **Two groups on one network.** Sender S (address A) and receiver R
  (address B), both wired. The legs are two multicast groups from one
  interface: the copies share every cable, so this shows the merge and
  the counts, not protection against a failed network.
- **Two networks.** S has A1 and A2, R has B1 and B2, each pair on its own
  network. On Linux set `rp_filter` loose on R's second adapter
  (`sysctl net.ipv4.conf.<adapter>.rp_filter=2`) if both adapters are on
  one subnet, or the kernel may drop leg B (not verified on these
  machines).

Impairment is `tc netem` on S's egress, one leg at a time, matched by the
leg's destination group, and its counters are read on S
(`tc -s qdisc show dev <adapter>`) to compare with R's per-leg counts:

```
sudo tc qdisc add dev <adapter> root handle 1: prio
sudo tc qdisc add dev <adapter> parent 1:3 handle 30: netem loss 5%
sudo tc filter add dev <adapter> parent 1:0 protocol ip u32 match ip dst <GROUP_A>/32 flowid 1:3
# later: change the netem line to `delay 9ms` (inside Class A), `delay 15ms` (beyond it)
sudo tc qdisc del dev <adapter> root      # always, at the end
```

| # | Do | Pass |
|---|---|---|
| 6.1 | S: `anyway send --interface A --name "Pair test" --secondary-dest 239.69.77.2 --level -20` (two networks: `--interface A1 --secondary-interface A2`). R: `anyway discover --interface B` | The stream is listed once, ending `[ST 2022-7, 2 legs; also secondary 239.69.77.2:5004]`. |
| 6.2 | R: `anyway receive "Pair test" --interface B --wav pair.wav --seconds 600` (two networks: `--interface B1 --secondary-interface B2`) | Starts with `ST 2022-7: 2 legs, Class A ...` naming both legs. Every status line ends `legs A 0 missed / B 0 missed | ... | protected`; `lost 0`, `late 0`. |
| 6.3 | 6.2 with netem loss 5 % on leg A, then on leg B | `lost 0` throughout; the leg's `missed` and `filled in` grow with netem's dropped count (a whole cut is booked when the leg returns). The WAV is an unbroken tone. |
| 6.4 | 6.2 with netem `delay 9ms` on leg B, then leg A's netem at `loss 100%` for 30 s and removed | `lost 0`, `late 0`; `Leg A is silent`, `not protected`, then `Leg A is heard again after 30.x s` and `Protected again`. No `Delay raised` line, no resync. |
| 6.5 | 6.4 with `delay 15ms` on leg B | `leg B's packets come 15.x ms behind the stream, more than the receiver class allows` is said, and `NOT protected`; with leg A cut, the cut plays as silence counted `late`, and the delay is not raised. |
| 6.6 | Two networks only: pull R's first adapter's cable for 30 s, then S's second's | `Leg A's network interface went away; the other leg plays.`, then back; `lost 0`; playout never held. Each machine in turn. |
| 6.7 | 6.2 with `--play` for an hour, every pull and netem step of 6.3 to 6.6 in it | The card's margin stays positive, resyncs 0, and the tone sounds unbroken through every cut. |

Keep each run's first and last ten lines, the final `Leg A:` and `Leg B:`
lines, and the netem counters. What this cannot show: another maker's
ST 2022-7 sender or receiver (none on the bench), two physically separate
networks if both legs share one switch, and Class B or a stream timed from
its own packets on hardware.

### 7. The card's clock on the audio leader (`anyway ptp audio`; not yet run on a card)

Needs a Raspberry Pi 5 (or a computer with an i210 or i226) whose wired port
`eth0` is in the audio network, a leader there (a Dante unit in AES67 mode), and
no other PTP program on it: `pgrep -l 'ptp4l|phc2sys|ts2phc|timemaster'` prints
nothing. Not the computer that is the network's grandmaster. A terminal by another
way than `eth0`, or a screen, for 7.6. First keep how it was:

```
snap() { ls -l /dev/ptp*; getent passwd | grep anyway; find /etc /opt /usr/local -newer /tmp/start 2>/dev/null; sudo hwstamp_ctl -i eth0; }
touch /tmp/start; snap | tee /tmp/before
```

| # | Do | Pass |
|---|---|---|
| 7.1 | `sudo anyway ptp audio --interface eth0` | Names the card's clock, the leader and its date; "nothing found" in the way; changes nothing (`snap` as before). |
| 7.2 | `sudo anyway ptp audio on --interface eth0`, answer `y` | "follows the leader" within a minute. Record the time it took and the figure it was off. |
| 7.3 | `anyway ptp status --json` once a second for ten minutes: `card.offset_ns`, `card.steps` | It stays within 1 µs or so; `steps` does not rise. That is agreement with the leader, not accuracy. |
| 7.4 | `timedatectl`, `chronyc tracking` before and an hour after | The time of day is NTP's all along. |
| 7.5 | PipeWire's AES67 with the lines that `on` shows (`pipewire-aes67`), for an hour, with 7.3 beside it | The announcement has `ts-refclk:ptp=IEEE1588-2008:` and the leader; the figures of 7.3 do not get worse; a Dante unit plays and is heard. |
| 7.6 | Cable out for a minute; then another leader (switch AES67 mode off at the first unit) | `status` says what is missing, and follows again by itself; the journal gives the size of any step. |
| 7.7 | Start the computer again | It follows without anybody signing in. |
| 7.8 | `sudo anyway ptp audio off`; `snap \| diff /tmp/before -` | "Everything ... is taken back". Only files of the system's own differ (`/etc/passwd-` and the like). |

To put it back at any point: `sudo anyway ptp audio off`; it may be run twice, and
after a crash. Should the command be gone: `sudo /opt/anyway/bin/anyway ptp audio off`.

## The Linux sound card driver

The aim: Anyway Stream appears on Linux as a sound card, so any program can
play to and record from the network. The maintainer wants this part in
the Linux kernel eventually, once it is tested and ready.

Where it stands: both cards exist in user space, as PipeWire cards behind
the `pipewire` build feature, `anyway send --card` (programs play to it)
and `anyway receive --card` (programs record from it). The questions
this section once set (what a user-space-only card gives, what already
exists, what the kernel would accept) are answered, with measurements, in
[linux-sound-card.md](linux-sound-card.md), which also says where that
leaves a kernel driver. No kernel code has been written; there is none in
the repository.

What is settled, and holds for any driver:

- Everything that speaks the network stays in user space, in the existing
  crates: PTP, discovery, SDP, RTP. A kernel driver would hold only the
  sound card and its timing.
- The audio path is lock-free already (`crates/anyway-stream/src/ring.rs`): a
  single-writer ring addressed by RTP timestamp. A driver exchanges audio
  with that, not with sockets.
- The card's clock is the PTP media clock, not a local crystal. Programs
  must see a card that runs at the network's rate.

Keep kernel work in its own directory with its own licence (the kernel
needs GPL-2.0 compatible code; this repository's AGPL-3.0-or-later is not
compatible with GPL-2.0-only), and say so in any design.

## What this bench cannot check

RAVENNA devices, unicast audio (Dante's AES67 mode is multicast only),
redundant streams, a second real grandmaster. Anyway Stream against Anyway Stream
through the switch, unicast included, needs a wired adapter on each
machine; no such run is recorded here yet.

## L20 and F32 against other gear

Neither has been tried against hardware; both are tested on loopback
only (`crates/anyway-stream/tests/rates.rs`).

- **L20** (RFC 3190) is not an AES67 encoding. Gear that takes RFC 3190
  L20 should read a Anyway Stream L20 stream (payload type 120 by default);
  AES67 and ST 2110-30 gear may refuse it. None on this bench has been
  tried.
- **F32** (`x.anyway-F32`) is Anyway Stream's own 32-bit float and is not
  AES67. It is for Anyway Stream to Anyway Stream only: other makers' gear has no
  way to know the name and will refuse the stream (or, given its payload
  type alone, misread it). The Dante device here should not be
  subscribed to one. Anyway Stream's own sound card paths take it once
  batch 1 is merged, after the card-output guard (see `docs/STATUS.md`).

## Working conventions

- Fix what the tests find on a branch, with a test that fails first where
  one can be written. Commit locally; the maintainer says when to push and
  open a pull request.
- New network features must have a way to work without multicast.
- Results that name addresses or devices stay out of the repository
  (`.superpowers/` is ignored by git; keep notes there).

# Testing against hardware

How to check Paradiso against a real device, what has been checked so far,
and how to carry on from another machine. Written so that someone (or an
assistant) starting cold on a Linux laptop has everything needed.

## The bench

- A Dante AVIO USB-C adapter: a 2-in/2-out Dante device with one network
  jack, in AES67 mode. It is the only AES67 device on the bench.
- A managed switch network with DHCP (UniFi), IGMP snooping on.
- One USB 2.5 Gb network adapter (Realtek RTL8156), moved between computers.
- A Mac and a Linux laptop (Fedora). Dante Controller runs on the Mac only.

Before unplugging the network adapter from the Mac: Dante Controller must
still be able to reach the AVIO, so put the Mac's Wi-Fi on the same network
(VLAN) as the AVIO first. Without that, the steps that need Dante
Controller (routing Paradiso's stream to the AVIO, watching its clock
status) cannot be done while the adapter is on the Linux machine.

## What has been checked (2026-12-12, macOS, through one switch)

| Check | Result |
|---|---|
| Follow the AVIO's PTP clock | Pass. Locks in a few seconds; jitter 40-100 µs with the USB adapter and kernel arrival timestamps. The AVIO announces priority 249/120, class 248. |
| Find its stream over SAP | Pass. Listed as L24/48000/2, 1 ms, port 5004, group 239.69.x.x. |
| Receive it for 30 s | Pass on transport: 29,976 packets, none lost, late or reordered; packets arrive 1-2 ms after their timestamps. Audio was silent (see below). |

Not yet checked: receiving real audio, sending to the AVIO, clock roles,
long runs, anything on Linux.

## Known problems

- **The AVIO does not appear as a sound card on a Mac when it is powered
  over PoE.** It then supplies power down its USB-C cable; the Mac charges
  from it (10 W) and never starts USB. An iPhone works. Untested fix: PoE
  off on the AVIO's switch port, so the computer powers it. Check the same
  thing on Linux with `lsusb` and `aplay -l`.
- **The first status line of `paradiso receive` shows gaps of about 18 ms.**
  Start-up only: reading begins before the first packets are in. To fix.

## Setting up the Linux machine

    sudo dnf install -y gcc alsa-lib-devel git ethtool tcpdump alsa-utils
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh     # if Rust is not installed
    git clone https://github.com/TheChaseFiore/paradiso && cd paradiso
    cargo test --release          # first run of the tests on Linux: record every failure
    cargo build --release

The firewall will silently drop what Paradiso listens for. For the test
session, on the wired interface's zone:

    sudo firewall-cmd --add-port=319-320/udp     # PTP
    sudo firewall-cmd --add-port=9875/udp        # SAP
    sudo firewall-cmd --add-port=5004/udp        # the audio
    sudo firewall-cmd --add-port=5353/udp        # multicast DNS (RAVENNA browsing)

(Without `--permanent` these last until the firewall reloads.) If a step
below hears nothing, check this first, then IGMP snooping on the switch.

Real-time scheduling needs permission; without it `paradiso send` says it
was refused and timing is looser:

    sudo setcap cap_sys_nice+ep target/release/paradiso

## The checks, in order

`A` below is the wired adapter's address, from `target/release/paradiso
interfaces`. Every command takes `--interface A`. Keep the exact command and
its last ten lines for each step.

### 1. Linux itself

1. `cargo test --release` passes. Also run the one test that needs the
   internet: `cargo test -p paradiso --release -- --ignored real_dns`.
2. `ethtool -T <adapter>`: record what timestamps the adapter offers. This
   decides whether hardware timestamps can be built with this bench.
3. `lsusb` and `aplay -l` with the AVIO's USB plugged in: is it a sound
   card here? With PoE on and with PoE off.
4. `target/release/paradiso devices`: are the AVIO's input and output
   listed, and at 48000 Hz? (PipeWire may own the card; that is fine if
   it is listed.)

### 2. Listen only (nothing is sent that could disturb the network)

| # | Do | Pass |
|---|---|---|
| 2.1 | `paradiso ptp --interface A --seconds 120` | Says "arrivals stamped by the kernel" (first real run of that path on Linux). Locks within 15 s. Record delay, jitter, drift; compare with the Mac's 40-100 µs. |
| 2.2 | `paradiso discover --interface A` | The AVIO's flow is listed within 35 s. |
| 2.3 | Play a tone into the AVIO: `speaker-test -D <AVIO device> -c 2 -t sine -f 1000` (set a modest level with `alsamixer`). Then `paradiso receive "AVIO" --interface A --wav avio.wav --seconds 60` | 1000 pkt/s, lost 0, late 0, gaps 0 after the first line. Peak is not "silent". The WAV holds an unbroken 1 kHz tone. |
| 2.4 | 2.3 with `--play --device "<built-in speakers>"` | Margin stays positive at the default 40 ms; resyncs 0; sounds clean. |
| 2.5 | 2.3 for one hour (`--seconds 3600`) | Same figures throughout; the "card" ppm figure settles and stays. |

### 3. Send to the AVIO (needs Dante Controller on the Mac)

| # | Do | Pass |
|---|---|---|
| 3.1 | `paradiso send --interface A --name "Paradiso test" --level -20` | Dante Controller lists "Paradiso test" as an AES67 source. First proof that a real device accepts our announcement. |
| 3.2 | Route it to the AVIO's two receive channels. Record the AVIO's input: `arecord -D <AVIO device> -f S24_3LE -r 48000 -c 2 -d 30 in.wav` | Subscription goes green; no clock or late-packet warnings; the recording is a clean tone. |
| 3.3 | Leave 3.2 running an hour; read the subscription's latency histogram. | No late packets. |

If 3.1 fails, keep the output, a screenshot of Dante Controller, and a
capture of both announcements for comparison:
`sudo tcpdump -i <adapter> -w sap.pcap udp port 9875`.

### 4. Clock roles

| # | Do | What we learn |
|---|---|---|
| 4.1 | `paradiso ptp --grandmaster --interface A` | Paradiso should stay a follower: the AVIO (priority 249) outranks the default 254. |
| 4.2 | `paradiso ptp --grandmaster --priority1 100 --interface A` | Whether the AVIO follows an outside PTPv2 master (watch Clock Status in Dante Controller). Either answer is a result. Paradiso's identity should come from the adapter's hardware address and be the same every run. |
| 4.3 | With 3.2 running, pull the AVIO's network cable for 10 s. | Paradiso reports it, relocks, and carries on without a restart. |

## What this bench cannot check

RAVENNA devices, unicast audio (Dante's AES67 mode is multicast only),
redundant streams, a second real grandmaster. A second network adapter
would allow Paradiso against Paradiso through the switch, unicast included.

## Working conventions

- Fix what the tests find on a branch, with a test that fails first where
  one can be written. Commit locally; the maintainer says when to push and
  open a pull request.
- New network features must have a way to work without multicast.
- Results that name addresses or devices stay out of the repository
  (`.superpowers/` is ignored by git; keep notes there).

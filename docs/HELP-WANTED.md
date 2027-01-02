# Help wanted: hardware and setups we could not test

Anyway Stream has been tested on one small bench: a Linux laptop, a Mac, one
Dante device in AES67 mode (Audinate's), and one managed switch. So far
it is **tested with Audinate's stack only**. Everything below is untested
or barely tested, and a report from any of it, working or not, is the
most useful thing you can send. Use the
[hardware report form](https://github.com/Anyway-Audio/anyway-stream/issues/new?template=hardware-report.yml).

## What we would most like reports for

| Hardware or setup | Why | What to run (see below) |
|---|---|---|
| **RAVENNA devices**, any maker | Never tried: RAVENNA discovery (multicast DNS and RTSP) has run against stand-ins only (a system's DNS responder, a test RTSP server, Anyway Stream's own responder) | 1, 2, 3; and `discover` must list it with `(RAVENNA session "...")` |
| **Other AES67 implementations**: devices from any maker other than Audinate, other software senders and receivers | Every check so far is against one device | 1, 2, 3, and 5 if it can play a stream |
| **A hardware receiver playing our stream**, from macOS in particular | Done from Linux only (five minutes); never from a Mac | 5, recorded at the device's output |
| **Managed switches with IGMP snooping**, with and without a querier | Streams that stop after a minute are the commonest failure | 3 for at least five minutes |
| **PTP-aware switches and boundary clocks** | Anyway Stream has only followed a device's clock through an ordinary switch | 1, for ten minutes |
| **Other grandmasters**: a dedicated PTP grandmaster, `ptp4l`, another vendor's device as leader | Only one real leader has been followed | 1 |
| **Sample rates other than 48 kHz** (44.1, 96 kHz and up) and more than 2 channels from hardware | All hardware streams so far were 48 kHz, 2 channels | 2, 3 |
| **SMPTE ST 2110-30 devices**, and an **ST 2059-2 grandmaster** (one that says its time is traceable, in particular) | Levels AX to CX (96 kHz, 125 µs, up to 64 channels) and the ST 2059-2 profile are shown on loopback only ([st2110-30.md](st2110-30.md)) | 1 with `--ptp-profile st2059-2`, then 2 and 3 at the device's level |
| **Linux distributions** other than Fedora 44 and 45, other kernels and PipeWire versions, ARM machines | One distribution and kernel tried | 1, 3, and the PipeWire sound card if built |
| **macOS** versions other than 27.2.1, **Intel Macs** (never run) | One Mac, Apple silicon | 1, 2, 3 |
| **Windows machines** | Windows is planned, not yet supported: CI builds and tests it, and its tests pass on one Windows 11 machine on loopback; on a real network one machine has sent, received and followed PTP for 10 minutes at a time (#25) | 1 and 2, as a first sign of life; expect problems |
| **Two machines running Anyway Stream**, other systems and switches | The bench tool's standard plan has passed between one Linux laptop and one Mac over a wired link; nowhere else | 4 |
| **Take-over and hand-back between Anyway Stream clocks** on a network with no other leader | Shown on one wired bench only, in a PTP domain of its own on a shared switch: between a Linux laptop and a Mac, and among three computers (a Linux laptop and two Raspberry Pi 5, 2026-12-16). Never on other switches or systems, nor beside other makers' clocks | `anyway ptp --seconds 600` on both, stop one after a minute, start it again |
| **Long runs**: more than an hour each way between two machines, a device's stream for hours | Eight-hour receives of one device's stream (a Dante AVIO USB-C adapter): once on Linux (2026-12-14) and twice on macOS (2026-12-17; 2026-12-20 on the 0.1.0-beta.5 code), none losing a packet. Between two machines, an hour each way | 3 with `--seconds 3600` or more; 4 with the soak plan, as shown under 4 |
| **Wi-Fi**, any access point, 5 and 6 GHz | One network tried; receive only, timed from the stream | 3 with `--stream-clock` |
| **IPv6, unicast streams, unicast PTP** | IPv6 not built. Following a PTP clock by address (`--ptp-unicast-leader`) and serving by address (`--ptp-unicast-serve`) are built and tried against linuxptp only, never with a grandmaster or a device you can buy. Sending a stream to a unicast address is built, with a watch on the receiver ([COMMAND.md](COMMAND.md#is-the-receiver-still-there-unicast---dest)), and tried between Anyway Stream programs only; asking a device to send one is not built. A report that your device needs one of them helps us choose | Say what the device offers |

Machine sleep and an unplugged network adapter are handled in the code
and tested by simulation only; a report of either happening during a
run (the lines the command printed) is welcome too.

## What to run

**Use 0.1.0-beta.18 (the current release) or later.** 0.1.0-alpha.4 does not have
`--no-serve` and prints no `Counted:` line, so the commands below would
be refused by it. Install the command with
`cargo install anyway-cli@0.1.0-beta.18`; the bench tool is not
published, so build it (and, if you like, the command) from a checkout:

    git clone https://github.com/Anyway-Audio/anyway-stream && cd anyway-stream
    cargo build --release -p anyway-cli -p anyway-bench

The programs are `target/release/anyway` and
`target/release/anyway-bench` (written as `anyway-stream` and
`anyway-bench` below). You need Rust 1.95 or later and, on Linux, a C
compiler and the ALSA development files: on Fedora
`sudo dnf install gcc alsa-lib-devel git` (other distributions: their
names for these; not tried). On macOS, Xcode's command line tools.

On Linux, give both programs leave to use PTP's ports (319 and 320, below
1024) and real-time scheduling, again after every build (a rebuild
removes it):

    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway
    sudo setcap cap_net_bind_service,cap_sys_nice+ep target/release/anyway-bench

and open the firewall as [TROUBLESHOOTING.md](TROUBLESHOOTING.md) says
(PTP, SAP, the audio, IGMP). macOS asks for neither.

Find your interface's address with `anyway interfaces` and give it to
every command as `--interface ADDRESS`.

**Do not let Anyway Stream serve time on a network with other gear unless you
mean to.** Add `--no-serve` to every command below: it then only follows
the network's clock. Without it, on a wired link, an `anyway` command
serves time whenever its clock is the best on the network, at priority1
250 with its true quality: behind any clock announcing priority1 249 or
less (a Dante unit in AES67 mode announced 249 on our bench), ahead of a
device announcing 251 or more (simulated; only that Dante unit has been
measured).

1. **The clock**, two minutes:

       anyway ptp --interface ADDRESS --no-serve --seconds 120

   Send the first lines (until `PTP locked ...`), any line starting with
   `PTP:`, and the last few status lines.

2. **Finding streams**, 35 s:

       anyway discover --interface ADDRESS

   Send every line. It shows each stream's name, format and the address
   it came from.

3. **Receiving a stream**, ten minutes (part of its name in quotes):

       anyway receive "NAME" --interface ADDRESS --no-serve --seconds 600

   Send the first lines (up to the first status line), any `warning:` or
   `error:` line, the last status line, and the two closing lines: one
   starting `Done:`, then one starting `Counted:` (or `Played:` when the
   audio is played). With `--wav out.wav` it also records a 24-bit file;
   with `--play` it plays to the default output. A recording of a known tone lets us
   check the audio itself: say what was played into the device.

4. **Two machines testing each other**, with the bench tool
   (`cargo build --release -p anyway-bench`; see
   [its README](../tools/anyway-bench/README.md), which also lists the
   firewall ports it needs, TCP 47067 among them). On machine B:

       anyway-bench listen --interface ADDRESS_B

   On machine A, on the same subnet:

       anyway-bench run --interface ADDRESS_A --peer ADDRESS_B --plan quick

   The quick plan checks that both follow the same clock, then sends 30 s
   each way at 2 channels and checks every sample. The bench tool only
   follows the clock unless given `--allow-serve`, so on a network with
   no leader it stops at its PTP step and says so. Send the whole text
   report it prints (each step's PASS, FAIL, INVALID, STOPPED or NOT
   RUN, the reasons and the figures). `run` exits 0 only if every step
   passed.

   For the soak plan (the standard plan, then 60 minutes each way; set
   another length with `--soak-minutes`), both sides need the same
   `--token`, because a listener without one takes no stream over 15
   minutes. Choose your own token; `CHOOSE-A-SECRET` is a placeholder.
   On B:

       anyway-bench listen --interface ADDRESS_B --token CHOOSE-A-SECRET

   On A:

       anyway-bench run --interface ADDRESS_A --peer ADDRESS_B --plan soak --token CHOOSE-A-SECRET

   The token is sent in the clear: it keeps out a mistaken connection,
   not an attacker. Keep both machines awake for the whole run (see
   TROUBLESHOOTING.md, "The machine slept").

5. **A device playing our stream**, ten minutes:

       anyway send --interface ADDRESS --no-serve --seconds 600

   It sends a test tone as an announced stream (L24, 48 kHz, 1 ms
   packets; `--name` names it). Subscribe the device to it in its own
   software, record the device's output if you can, and send the
   command's first lines and its closing lines (the line starting
   `Stopped after`), what the device's software showed (latency, clock
   warnings), and whether the tone played without breaks.

With each report, paste the output of `anyway doctor --interface
ADDRESS` run as yourself, and on Linux and macOS of `sudo anyway doctor
--interface ADDRESS --long` too, which is the run that checks for an
IGMP querier (0.1.0-beta.4 and later). Under `sudo` the
`permissions` check is skipped, as root has every permission: the first
run is the one that checks the `setcap` step. Between them they answer
most of the questions below. It holds addresses and clock identities:
see the next section. Then say: the version (`anyway --version`) or commit; the
system and its version, the machine (Apple silicon or Intel, x86-64 or
ARM) and its network adapter; the devices (maker, model, firmware, mode),
which one is the PTP leader, and the switch (maker, model, IGMP
snooping, querier, PTP-aware); wired or Wi-Fi.

## What not to paste

The tools' output holds **network addresses** (yours and your devices'),
**multicast groups**, **stream and device names** (which often carry a
room or a person's name), **interface names**, and **PTP clock
identities** (eight hex bytes such as `00-00-5E-FF-FE-00-00-01`, often
derived from a device's hardware address). The bench tool's report
file (`anyway-bench-report.txt`) holds the machines' addresses and the
clock identities too. None of that is needed as it is. Before pasting,
replace what you do not want public, the same way each time so the lines
still make sense: addresses with `192.0.2.x`, clock identities with
`xx-xx-xx-FF-FE-xx-xx-xx`, names with `Device A`, `Stream 1`. Say that
you did. Security problems go through
[private reporting](../SECURITY.md), not an issue.

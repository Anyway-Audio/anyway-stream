# Your first hour

Written 2026-12-15. Not yet tried by someone following only this page.

This page takes you from a fresh Linux or Mac account to two things: you
hear a hardware device's AES67 stream, and a hardware device plays a tone
that Anyway Stream sends. Every command here is in the `--help` of the command
it names. Where a step has a known problem, a link goes to
[TROUBLESHOOTING.md](TROUBLESHOOTING.md).

## What you need

- A computer with a wired network port (a built-in jack or a USB
  adapter). Wi-Fi is not enough for this page.
- A network switch that the computer and the device both plug into.
- One AES67 device. The one this page was written against is a Dante
  device with AES67 mode turned on in Dante Controller, and restarted
  afterwards. Turning it on and not restarting leaves it silent.
- If the switch is a managed one with an AES67 or pro-AV profile, turn
  that profile on. Without it, audio at a Dante receiver was crackling in
  our test ([TROUBLESHOOTING.md](TROUBLESHOOTING.md), "Dante specifics").

## Install

From 0.1.0-beta.4 on, Linux (x86-64, arm64) and Apple silicon Macs can
skip steps 1 to 3 and install a prebuilt `anyway` into `~/.local/bin`:

    curl -fsSL https://raw.githubusercontent.com/Anyway-Audio/anyway-stream/main/scripts/install.sh -o install.sh
    less install.sh      # read it first
    sh install.sh

If `~/.local/bin` is not on your `PATH` (the script says so), add it:
`export PATH="$HOME/.local/bin:$PATH"` in `~/.profile`, then open a new
terminal (some systems need a new login). Then go on with step 4. On
Linux, the `setcap` line below names `~/.local/bin/anyway`, which the
script prints. More, and what the binaries leave out: [install.md](install.md).

1. Install Rust with rustup (version 1.95 or later):

       curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

   Open a new terminal afterwards, so `cargo` is on your path.
2. Install what the sound code needs to build.
   - Fedora: `sudo dnf install gcc alsa-lib-devel`
   - Debian, Ubuntu, Raspberry Pi OS: `sudo apt install build-essential libasound2-dev`
   - macOS: Xcode's command line tools (`xcode-select --install`).
3. Install the command. While the project is in pre-release, the version must be named
   (`cargo install` skips pre-releases otherwise) (the current one is at
   the top of the [README](../README.md)):

       cargo install anyway-cli@0.1.0-beta.17

   The first install takes minutes: it downloads the crates and the
   crates.io index. The program is `~/.cargo/bin/anyway`.
4. Check it runs: `anyway --help` lists `interfaces`, `discover`,
   `receive`, `send` and `ptp`.

### Linux only: permission, and the firewall

PTP uses UDP ports 319 and 320, which Linux keeps for root, and `send`
wants real-time scheduling. Give the installed program both:

    sudo setcap cap_net_bind_service,cap_sys_nice+ep ~/.cargo/bin/anyway

**Repeat this after every reinstall**: a new install removes it, and a
second `setcap` replaces the first, so always give both in one line.
Without it you will see `error: PTP needs UDP ports 319 and 320 ...`
([TROUBLESHOOTING.md](TROUBLESHOOTING.md), "Linux: permission for PTP's
ports").

If the machine has a firewall (Fedora does), allow PTP and IGMP:

    sudo firewall-cmd --add-port=319-320/udp
    sudo firewall-cmd --add-protocol=igmp

Without IGMP the network's question "who still wants this stream?" goes
unanswered, and the stream stops after about a minute. Fedora
Workstation's default zone already opens UDP 1025 and up. A stricter zone
also needs 9875/udp (SAP), 5004/udp (audio) and 5353/udp; the full list
is in [TROUBLESHOOTING.md](TROUBLESHOOTING.md), "Nothing is found". These
last until the firewall reloads or the machine restarts.

### macOS

The command needs no `setcap`. No firewall step has been needed on the
test Mac. The Mac sound card (`anyway card`) is a separate matter and is not used
on this page.

## Find your interface

    anyway interfaces

Each line is `{name}  {address}  {link}`. Pick the line whose link is
`wired`, and note its address. The rest of this page writes it as
`ADDR`; replace it with your interface's address (the documentation
examples use `192.0.2.10`). If you leave `--interface` out, Anyway Stream
takes the first interface with an IPv4 address, which on a laptop with
Wi-Fi and a wired adapter may be the wrong one: say which one every time.

## See streams

    anyway discover --interface ADDR

It listens for up to 35 s and prints one line per stream:
`+ {stream}  from {address}`. Wait for the whole time: devices repeat
their announcements about every 30 s. You should see your device's stream.

If the list is empty:

- A Dante device announces a stream only once a multicast flow exists for
  it. In Dante Controller, make a multicast flow from the device (or
  subscribe another device to it), then run `discover` again.
- AES67 mode must be on for the device, and the device restarted.
- Then the interface, the firewall and the switch:
  [TROUBLESHOOTING.md](TROUBLESHOOTING.md), "Nothing is found".

## Listen

    anyway receive "NAME" --interface ADDR --no-serve --play

`NAME` is part of the name `discover` printed. If it fits more than one
stream, Anyway Stream lists them and stops: use more of the name. The audio
plays on the default sound output.

Once a second it prints a status line. This one was measured on
2026-12-15 on a wired Linux laptop receiving a Dante device's stream:

    PTP locked, jitter 1 µs | 1000 pkt/s  lost 0  late 0  reordered 0 | arrival jitter 0.002 ms  TS-DF 0.004 ms | transit 1.02 to 1.06 ms | gaps 0.0 ms | peak silent | packets lost 0 late 0 duplicate 0 | sender restarts 0

How to read it:

- `PTP locked` is what you want. `PTP unlocked` means no clock lock yet;
  it takes a few seconds ([TROUBLESHOOTING.md](TROUBLESHOOTING.md), "PTP
  does not lock").
- `pkt/s` is 1000 for 1 ms packets. 0 means the stream has stopped.
- `lost` is packets that never came. It should stay at 0 on a wired link.
- `late` is packets that came after their time to be played. It should
  stay at 0. If it climbs, the network is delaying audio.
- `transit` is the range of times packets took from the sender's
  timestamp to arrival: here 1.02 to 1.06 ms. A Dante receiver's default
  allows 2 ms and drops packets later than that, so a transit that keeps
  growing is a warning.
- `peak` is the loudest sample in the last second. `silent` here because
  nothing was being played into that device's stream; with audio it shows
  a level.

Stop with Ctrl-C.

## Send a tone

    anyway send --interface ADDR --name "My Tone" --no-serve --tone 440 --level -20 --channels 2

It announces the stream "My Tone" and sends a 440 Hz sine at -20 dBFS on
two channels, as L24 at 48 kHz with 1 ms packets. In Dante Controller,
"My Tone" appears as an AES67 transmitter (if it does not, and you run Dante Controller on a Mac with Wi-Fi and a
wired adapter both up, put Dante Controller on the wired interface:
[TROUBLESHOOTING.md](TROUBLESHOOTING.md), "Dante specifics"). Subscribe a receiving channel of your device to it.
When the subscription goes green, the device plays the tone. Lower the
volume first: -20 dBFS is not quiet on a loud monitor.

Stop with Ctrl-C.

With two network interfaces, `--secondary-interface ADDR_B` sends every
packet on the second network too (SMPTE ST 2022-7), announced as one
stream of two legs; PTP stays on `--interface`. This has been tested on
loopback only, against Anyway Stream only, and never on hardware: see
[st2022-7.md](st2022-7.md).

## What `--no-serve` means

PTP is the network's clock; AES67 needs everyone on the same one. Normally
a device on the network is the clock and Anyway Stream only follows it. With
`--no-serve`, Anyway Stream only ever follows: it never offers time, which makes
it a follow-only ordinary clock in IEEE 1588's terms (2019, 9.2.2.1). It
sends no Announce, and PTP management reads its clockClass as 255, the
follow-only class. The same holds without `--no-serve` on a link that is
Wi-Fi, of a kind not known, or absent, where it never serves.

Without `--no-serve`, Anyway Stream serves time on a wired link whenever its
clock is the best on the network, as PTP's best timeTransmitter clock algorithm
decides: it announces priority1 250 and its true quality (clockClass
248: no outside time reference; accuracy unknown). That ranks it behind
any clock announcing priority1 249 or less, such as the Dante device in
AES67 mode measured on our bench (249) or a GPS-locked grandmaster left
at 128, which then stay the clock (simulated; only that Dante device has
been measured). A device announcing 251 or more would follow the
computer, and one at 250 would unless its quality is better. It never
serves on Wi-Fi. On this page only following is needed, so `--no-serve`
keeps it simple. If the commands above say `PTP no
leader` for more than a few seconds, drop `--no-serve` and try again.

## Five likely problems

`anyway doctor --interface ADDRESS` (0.1.0-beta.4 and later) checks for
most of these at once, and says what to do for each one it finds
([COMMAND.md](COMMAND.md#anyway-doctor)).

1. **`error: PTP needs UDP ports 319 and 320 ...`** (Linux): the `setcap`
   line, repeated after the install.
   [Linux: permission for PTP's ports](TROUBLESHOOTING.md#linux-permission-for-ptps-ports)
2. **`discover` finds nothing, or `receive` says no stream was found.**
   [Nothing is found](TROUBLESHOOTING.md#nothing-is-found)
3. **The status line says `PTP unlocked` or `PTP no leader`.**
   [PTP does not lock](TROUBLESHOOTING.md#ptp-does-not-lock)
4. **The stream plays, then stops after about a minute.** The firewall is
   dropping IGMP.
   [A stream starts, then stops after about a minute](TROUBLESHOOTING.md#a-stream-starts-then-stops-after-about-a-minute)
5. **The Dante device plays your tone crackling.** Turn on the switch's
   AES67 or pro-AV profile.
   [Crunchy or stuttering audio](TROUBLESHOOTING.md#crunchy-or-stuttering-audio-at-a-dante-device-playing-our-stream)

## Reporting a problem

Say which section of this page or of TROUBLESHOOTING.md you tried, and
paste the output of `anyway doctor --interface ADDRESS` if your version
has it, then open an issue with the bug report form at
<https://github.com/Anyway-Audio/anyway-stream/issues/new/choose>. It asks for
the version, the system, the network, the command and its closing lines.
Replace addresses, host names and clock identities you want to keep
private before you paste. If you tried this page, say whether it worked:
it has not yet been tried by anyone but its author.

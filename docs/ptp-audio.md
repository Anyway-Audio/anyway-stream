<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# The network card's clock on the audio leader: `anyway ptp audio`

On a Linux computer or a Raspberry Pi 5 this lets the clock *in the network
card* follow the PTP leader of the audio network, from every start of the
computer. NTP goes on keeping the time of day.

**Who needs it:** programs that read the card's clock. PipeWire's own AES67
does, and Inferno. Anyway Route, `anyway send` and `anyway receive` do **not**:
they follow the leader themselves. aes67-linux-daemon does not either.

```
anyway ptp audio                                  # look; changes nothing
sudo anyway ptp audio on --interface eth0         # say what it does, ask, do it
anyway ptp audio status                           # how it stands
sudo anyway ptp audio off                         # take all of it back
```

`--domain` is the PTP domain (default 0; ST 2110 networks mostly use 127).
With several wired cards you say which one; it never guesses. `--yes` leaves
the question out.

## What you need

- Linux with systemd.
- A wired network card with a clock of its own (`ethtool -T eth0` shows a "PTP
  Hardware Clock"): a Raspberry Pi 5 and a Compute Module 4 have one, and Intel
  i210, i225 and i226 cards. Most USB adapters, and Wi-Fi, have none. Then
  nothing is set up, and it says so.
- A leader in the network. On a Dante device, switch AES67 mode on.

## What `on` sets up

It shows the card, the leader, the leader's date, what keeps the time of day and
what is in the way, and then asks. After a yes it writes these files, and keeps
a list of them with checksums in `/etc/anyway-ptp-audio/installed`:

| File | For |
|---|---|
| `/etc/systemd/system/anyway-ptp-audio.service` | The service. It only follows, it never gives time to others. |
| `/opt/anyway/bin/anyway` | A copy of the program that only root can change. A service with rights must not run a file out of somebody's home folder. |
| `/etc/udev/rules.d/90-anyway-ptp-audio.rules` | Every program may read this one card's clock (`/dev/ptpN`), and the service may set it. |
| `/etc/sysusers.d/anyway-ptp-audio.conf` | The user `anyway-ptp`, which the service runs as. |

**The service cannot set the computer's time of day.** It has two rights: to use
PTP's ports (`CAP_NET_BIND_SERVICE`) and to switch the card's stamps on
(`CAP_NET_ADMIN`). The right to set the system clock (`CAP_SYS_TIME`) is not
among them, so the kernel refuses it, whatever the program does.

Then it waits up to a minute for the card's clock to follow, and says what it
waits for. If there is no leader yet, the service stays and goes on by itself.

After an update of `anyway`, `status` says that the service still runs the older
copy. `sudo anyway ptp audio on` puts the new one in its place. If that does not
work (a full disk, Ctrl-C, a service that does not start), the old one is there
again and runs. After a kill in the middle of it, the next `on` first goes back to
the old one, and `off` takes back both.

**Only root may be able to change the program**, and every folder on the way to it.
If `/opt/anyway` or a folder above it belongs to somebody else, or others may write
in it, `on` refuses, and the service does not start; `status` says so.

## PipeWire and Inferno

`on` ends with what to copy; it does not touch PipeWire's files. In PipeWire's
AES67 settings (`pipewire-aes67.conf`):

```
clock.interface = "eth0"
ptp.management-socket = "/run/anyway-ptp-audio/management"
```

and take out the line `sess.ts-refclk = "ptp=traceable"`: PipeWire sends it while
it knows no leader, and a Dante device's time is not traceable. For Inferno set
`CLOCK_PATH=/dev/ptp0`, with the number that `on` shows.

**The socket** answers one question: whom does this clock follow? PipeWire asks
it to name the leader in its streams' descriptions. The leader is named only
while the card's clock is held to it; at other times the clock names itself,
which PipeWire reads as "not following". It is read-only, answers in every PTP
domain (PipeWire 1.6 always asks in 0), and answers at once also while the
service waits, because PipeWire waits for an answer without a limit. With
linuxptp's tool: `pmc -u -s /run/anyway-ptp-audio/management 'GET
PARENT_DATA_SET'` (its own socket must be one that the service may write to).
A program that asks and asks and does not take its answers gets no more than 16 until
it does, all programs of one user together have an eighth of the room, and the
others are answered as before; the journal names the user. A question that waits for
more than 3 s through no fault of the asker's is noticed: the socket is opened anew,
and if that does not help systemd starts the service again.

PipeWire 1.6 writes domain 0 into its descriptions whatever the domain is.

## What is in the way

It stops, names what it found and changes nothing when:

- **chrony** is set to use this card: `refclock PHC` (it would take the time of
  day from the audio leader) or `hwtimestamp` (it needs the card's clock to run
  free). It says which file and line. chrony's settings are never changed.
- **Another PTP program** runs or starts with the computer: ptp4l, phc2sys,
  ts2phc, timemaster, Statime, `anyway phc`, or an `anyway` with
  `--ptp-steer-card-clock`. It goes by their names, also when they use another
  card: both need PTP's ports. Only programs count that run as root or as the user
  they are known to change to (`chrony`): anybody can call a program `ptp4l`.
- **Virtual clocks** run on the card's clock: the kernel then lets nobody set it.
- The card has no clock, or is Wi-Fi. A leader followed by address
  (`--ptp-unicast-leader`) is refused too: that way messages are stamped by the
  system so far.

The service looks for the same every ten seconds. When something comes, it leaves
the card's clock alone, says so in `status`, and goes on once it is gone.

With `/proc` hidden from this user, or a file that may not be read, it says that
not everything could be seen. Of chrony's settings only plain files are read that
belong to root or to chrony and that nobody else may write, up to 1 MiB each.

## What happens when

| | |
|---|---|
| The leader is lost | The card's clock runs on at the rate it had, and drifts. `status` says so; the socket stops naming the leader within 5 s of its last message. |
| Another leader takes over | It is followed. If its time is within 1 ms the card's clock is moved there gently; if not, it is set in one step, which breaks the sound of programs that run on it. The journal names the leader, and of each step the size and the date it went to. |
| One time message is far off: late on its way, or forged | It does nothing, and nor do many in a row for some seconds. The clock follows the time that many messages made, never a single one. While that is in doubt it runs on at its last good rate, for up to 40 s; it is stepped only when that time has moved by over 1 ms. PTP has no signature here: who sends as many messages in the leader's name as the leader itself can still move the clock. `status` says when somebody else sends in its name. |
| The leader's date is wrong (Dante devices often say 1970) | It is used for audio only, where every device has the same. The journal and `status` say so when the date is before this version was made, more than 30 years after, or over a minute from this computer's own time where NTP keeps it. |
| Cable out, new address, card plugged in later | The service waits and goes on by itself. |
| The computer slept | It starts afresh and sets the card's clock again. Some cards come back with another time; until it is set, no leader is named. |
| Two ports share one clock | It can follow one network only. The look says so. |
| Anyway Route runs here too | Both hear the leader. While Route itself leads, the card's clock does not follow: no card stamps what stays in the computer. `status` says so. |

`status` begins with how the card's clock stands. Then it uses the words, the
reasons and the exit status of [`anyway ptp status`](COMMAND.md#anyway-ptp-status),
which shows this clock too (as `ptp audio`). The journal: `journalctl -u anyway-ptp-audio`.

## The way back

`sudo anyway ptp audio off` stops the service, puts the card's stamp setting, the
rate its clock was set to run at and the rights of `/dev/ptpN` back, and removes the
files, the folders and the user that `on` made. It goes by the list, so it also takes
back an `on` that was broken off by a fault, a kill or a power cut, and one that an
older version did. The card is found by where it sits, also when it has another name
now. An `on` that hangs is ended, not waited for.

- A file that you changed is kept and named; so is what somebody else has set on
  the card since.
- If the card has gone, the rest is taken back all the same.
- If virtual clocks were started on the card meanwhile, its clock keeps the rate it
  has: the kernel lets nobody set it then. `off` says so, and is done.
- **Not taken back:** the time in the card's clock. It runs on until something
  sets it. And the lines you wrote into PipeWire's settings.

## What is known, and what is not

Agreement with the leader is not accuracy: whether the leader is right does not
show here.

Tried in virtual machines (Fedora 45 with systemd 262 and SELinux enforcing, Debian
13 with systemd 257 and Linux 6.12, Debian 12 with systemd 252 and Linux 6.1), with a simulated network card, QEMU's igb changed to stamp PTP
over UDP as the real one does, against linuxptp 4.4 as leader: `on`, `status`,
`off`; `on` killed at random moments; a restart of the computer; the suspend and
resume of all devices (the kernel's test of it, not a real sleep); ptp4l beside
it; chrony's settings; a lost and a changed leader; a new address; a hung service.
On Fedora also what another user of the computer can do to it: programs under the
names of ptp4l and chronyd, thousands of sockets that ask and do not read, a folder on
the way to the program; forged time messages; an update on a full disk, or broken off
or killed at random moments.
PipeWire 1.6.12's own AES67 ran on it there: it read the card's clock, asked the
socket, named the leader in its SAP announcements, went on while the service was
stopped, and asked again once it was back.
A simulated card says nothing about precision: no figures are given. **Not tried:**
a real card, a Raspberry Pi, a Dante device, Inferno, a real sleep, and a card with
two ports on one clock.

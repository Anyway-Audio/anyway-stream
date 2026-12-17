# The Mac as a Cielo endpoint: engine as a login service that owns the Anyway Card

Written 2026-12-13 from a conversation with the maintainer that day, and approved then. It is
the design the work is built from, kept as written; where the code has since gone another
way, the code and the other documents are right. Parents, read first: in the Cielo
repository, `docs/design/open-patch-engine-design.md` and
`docs/design/engine-receive-design.md`. Measurements of the card and of the
`anyway card` command: `macos-driver/docs/sound-card.md`. The plan for piece 1 is being
built on branch `card-bridge`.

## Intent and why

The maintainer wants a 1.0 a person who is not a developer can use: install one package on a Mac and
from then on "Anyway Stream" is a sound card in every program and a device on the network. Nothing
runs in a Terminal window. It is patched from the Cielo controller (Limoncielo) over AES70 like
any other Cielo device ("it will broadcast as a normal device and then be patched using
Cielo"), and the patch survives restart, sleep and a crash. Today the card is solid (bit-exact
for an hour on a hardware clock) but is driven by a command with a fixed mapping given at its
start, and the Cielo engine is a receive-only program in a terminal that plays to a sound
device the machine already has.

## Goals

- One background program per logged-in user, started at login, restarted by the system if it
  dies: the Cielo engine, with the Anyway Card as its sound device.
- From the first start, with nothing configured, the Mac announces one stereo stream of the
  card's outputs 1-2, named after the Mac (the maintainer, 2026-12-13). Other sends are made in the
  controller.
- Streams are patched onto the card's inputs, and sends made from its outputs, over AES70,
  while audio runs: no restart to change the patch.
- The patch is stored and restored as the Cielo designs say.
- The driver and the engine can be updated at different times, and a mismatch is a named
  state a person can read, never silence without a reason.
- `anyway card` stays, for use without Cielo.

## Non-goals (in this design)

- The signed installer and the updater: their own design, after this one (the maintainer has an Apple
  Developer account, so a Developer ID signed and notarized package is open to us). What this
  design asks of the installer is listed below.
- Shared memory only the owner can open: its own design (see "Owner-only memory").
- A menu bar item or any other screen. This design only fixes what such a screen would read.
- Intel Macs (the maintainer, 2026-12-13: not supported). Windows. Sample rates other than 48 kHz.
- More than one network clock at once; redundant paths; audio without multicast: Cielo's
  later pieces, unchanged by this design.
- A Mac that is an endpoint with nobody logged in (a service started at boot).

## Anti-goals

- A second control surface. Everything a controller does goes over AES70; nothing here adds
  a local socket, a watched file or a private protocol for patching.
- Two programs that both think they own the card, or two engines on one Mac.
- A card that is silent with no state saying why.
- Changing what was measured: the real-time path of `anyway card` (one real-time thread
  per millisecond, the bridge line, the late PTP rules) is moved, not rewritten.

## Approaches considered

A. **The Cielo engine is the service, with the card as its sound device (chosen by the maintainer,
   2026-12-13).** The bridge between the card and the network clock moves from the `anyway-stream`
   command into a library crate; `anyway card` and Cielo both use it. Cielo gains its send
   side, built against the card first. One patch store, one control surface, one program to
   keep alive. Cost: the Mac service waits for Cielo's send build.
B. Ship `anyway card` as the service now and swap Cielo in later. An installable thing in
   days, but patching is a file, there is no AES70, and users change configuration formats
   later. Its reusable parts (login service, installer) are built under A anyway.
C. Two programs: a small daemon owns the card and hands audio to a Cielo engine beside it.
   Keeps the repositories apart, at the price of two programs to keep alive, an extra hop for
   every sample and a control channel for the daemon, which is a second control surface.

Dropped before these: an engine inside the Core Audio plug-in (the plug-in is sandboxed,
must never block and was kept thin on purpose), and the controller app as the only host
(the patch would die with the window).

## The pieces, in build order (each its own plan)

1. **Bridge library** (Anyway Stream repository). Detailed below.
2. **Cielo send side, and the card as Cielo's device** (Cielo repository). Cielo's own design
   (its piece 2b); this document gives what the Mac needs from it.
3. **Login service and the driver handshake** (both repositories). Detailed below.
4. **Resampled receives onto the card** (Anyway Stream, then Cielo). Outlined below; its own plan.
5. **Owner-only memory** (Anyway Stream). Own design. Before 6, because it changes the layout.
6. **Installer and updates.** Own design.

Pieces 1 and 3's driver half can be built now. Piece 2 is the long one.

## Piece 1: the bridge library

A new crate, `anyway-card-bridge`, at `crates/anyway-card-bridge` in the root workspace
(changed when the plan was written: it depends on `anyway-stream` and is released with it, and a
crate in the `macos-driver` workspace would reach up out of that workspace for it). Its
rules and the bridge arithmetic build everywhere; what touches the card or real-time
scheduling is macOS only, with `anyway-card` a macOS-only dependency as in the command. It takes, moved
and not rewritten, from `tools/anyway-cli/src`:

- `bridge.rs` (the line between card time and network time, input assembly, output history),
- from `mac_card.rs`: the real-time engine thread, the real-time card-time read, the command
  queue to and from that thread, send slots and counters,
- from `mac_card/main_thread.rs` and `card_report.rs`: the rules that are not about words on
  a terminal: the late PTP takeover (only on a steady lock), reopening sends after a
  takeover, what a receive may be heard on, what follows a stale card.

What stays in the command: flag and TOML parsing, the status line's wording, exit codes.

What a host (the command, or Cielo) gets:

- **Start**: given the network interface, the PTP domain and the clock policy, it claims the
  card and starts the real-time thread. It fails with "the card is owned by process N" when
  another owner holds it.
- **Feeds onto inputs, added and removed while running**: the host gives a stream's
  description and a map from its channels to card inputs; the bridge opens the receive
  session itself, because it owns the clock that session is timed by. One feed per input
  channel: a second replaces the first. Each feed's health (packets, lost, late, thread
  died, socket failing) is in the state the host reads, so the host decides when to ask
  for it again.
- **The bridge owns the one PTP service and every session on the card** (my call, after the
  builder check). A host opens nothing on the network for the card's audio; it reads the
  PTP status from the bridge.
- **Sends from outputs, added and removed while running**: a set of output channels, a
  stream name and format; the bridge opens, announces, withdraws and, after a clock takeover,
  reopens it. Each send's address and session identity are given by the host, so they can be
  the same after every restart.
- **State, read without blocking the audio**: the clock (free-running, settling, locked to
  which master, jitter; the reason while settling), each feed and send (packets, lost, late,
  peak, silent-and-why), the card (counts, input frames missing, the owner's lead, resyncs),
  and events as they happen (lock gained, lost, taken over; card gone stale; reattached).
- **Card size and names**: set the channel counts and channel names through it, so the host
  needs no second handle on the card.
- **Stop**: sends withdrawn, streams left, card released, as the command does now.

Clock policy (my call): a host says one of "follow PTP on this domain, and until a master is
heard run on this Mac's clock" (the service's default, today's `--free-run`), the same plus
"serve as grandmaster at priority N when no better clock is there" (the service's default
adds this at 254, the lowest, so two Macs alone work and any real device takes over), or
"stream clock, PTP off" (receive only, Wi-Fi).

**The PTP domain** is given at start (the service stores it with the device's settings,
default 0). A stream whose description names another domain or another clock is not
played: its feed reads "other clock" with the domain or master it names (my call).

**Changing interface or clock policy** is a stop and a start of the bridge (the card is
released and claimed again, sends withdrawn and announced again); it is not done while
running (my call).

Today the command fixes its receives and sends at start; the thread already takes commands
through a queue (sends are reopened that way after a takeover). Adding and removing while
running is the one real addition in this piece, and it must keep the rule that nothing is
allocated or freed on the real-time thread.

Done when: `anyway card` is a thin front over the crate with its behaviour and its 120
tests unchanged; the network loops in `sound-card.md` are exact again (2 and 8 channels, the
crossed pair, ten minutes on the hardware clock); and a new loop passes in which a receive
and a send are added, removed and added again while the bench runs, with no wrong frame on
the channels that were not touched.

## Piece 2: what the Mac needs from Cielo (requirements for Cielo's own design)

- **The card as the engine's device.** Cielo's runner plays feeds through its `Sink` trait
  (channels, rate, add a feed by channel map, remove, collect, failed). A card sink gives the
  card's *input* count as its channels and hands each feed to the bridge. The difference
  from every other sink: the device does not have a clock of its own that feeds are
  resampled onto; the engine drives the card's clock to the network's. So with the card,
  Cielo does not start its own PTP service or choose a stream's timing: the bridge does.
- **Naming, said once so nobody builds it backwards:** a subscription (a network stream
  *received*) lands on the card's **inputs**, which programs record from. A send takes the
  card's **outputs**, which programs play to. In AES70 the card's inputs are the ports that
  subscriptions feed, and its outputs are the ports that sends take.
- **Send side** (Cielo piece 2b): a send is stored in the patch (name, output channels,
  format, an address and identity that are the same after every restart), made and removed
  over AES70, announced so it is found again.
- **The default send:** a patch store that does not exist yet is created with one send:
  outputs 1-2, L24, 48 kHz, 1 ms packets, named `<the Mac's name>` (the computer name, as in
  Sharing settings; the stream is then listed as other AES67 devices list theirs). A person
  who deletes it has deleted it: it is not made again at the next start.
- **Card size:** the engine grows the card to fit the patch (as the command does) and never
  shrinks it by itself. Changing the counts over AES70 is wanted but can come after.
- **Channel names:** the card's channel names are the port names; a port renamed over AES70
  is written to the card, so the name shows in the DAW.
- **The card path in Cielo's runner:** today the runner opens each receive session and a
  shared PTP service itself and hands the sink a mixer feed. With the card it does neither:
  the resolver's "join this description" goes to the bridge with the channel map, and the
  reports come back from the bridge's state. Whether that is a second `Sink`-like trait or
  a branch in the runner is Cielo's design; the bridge's interface is not bent to fit the
  present `Sink`.
- **States the Mac adds** to Cielo's list: "driver missing", "driver too old", "driver too
  new", "card owned by another program (process N)". Each is a device-level state and a line
  in the event history, and in each the engine keeps running and keeps trying.

## Piece 3: login service and the driver handshake

### The service

- A per-user launch agent (my call; a boot-time daemon is the later answer for a Mac nobody
  logs in to). The installer puts one property list in `/Library/LaunchAgents`, so every
  user who logs in gets an engine; it runs at load and is kept alive.
- One engine owns the card. A second user's engine (fast user switching) finds the card
  owned, writes that to its log, does not listen for AES70 (so the Mac is never two devices
  and the port is never fought over), and tries again every few seconds; it takes over when
  the first user logs out. This uses the claim the card already has (a dead owner's claim
  goes stale within two seconds). The patch is each user's own, so the Mac's patch is that
  of whoever's engine owns the card (my call; a patch for the whole machine comes with the
  boot-time daemon, later).
- The patch store and the event history file live in the user's Application Support folder,
  as Cielo's design says. The engine's own log goes to the system log.
- The engine listens for AES70 on the chosen interface, as Cielo does now.
- **Interface choice** (my call): stored in the patch store. Unset, the engine picks the
  wired interface with a PTP master heard on it, else any wired interface, else Wi-Fi; it
  moves when the stored or picked interface goes away and says so in the history.
- **On Wi-Fi only: receive only** (the maintainer, 2026-12-13). The bridge runs on the stream clock
  with PTP off; subscriptions play; every send, the default one included, is not opened
  and reads "needs a wired network". When a wired interface appears the engine moves to it
  and to full operation by itself (a stop and start of the bridge, so a short gap), and
  back again when it goes. Sending over Wi-Fi comes with piece 4, as something a person
  turns on, never the default.
- **Sleep:** on wake the card is behind the network by the time slept. The bridge already
  resyncs when the line is more than 48 frames out; the requirement is that after a wake the
  engine is exact again with no person, and that the history has one line for it.
- **`anyway card` while the service runs:** it is refused by the card's claim, and its
  message names the service and how to stop it.

### The handshake

Three things can disagree: the shared memory's layout version (already checked: an owner
built for another layout is refused), the plug-in's build, and the engine's build.

- The plug-in publishes its version and the range of layouts it serves through a property
  (it already answers "plug-in says: ready"). The engine reads it before claiming.
- The engine carries the oldest plug-in version it works with. Older: "driver too old".
  A layout newer than the engine knows: "driver too new". No device: "driver missing".
- In all three the engine does not claim the card, keeps its AES70 face up so a controller
  shows the state, and checks again every few seconds, so installing the right driver heals
  it with no restart of the engine.
- Replacing the driver restarts Core Audio, which stops all sound on the Mac for a moment.
  So an update replaces the driver only when its binary differs, and an engine-only update
  costs no more than the engine's own restart (a gap in the streams of about the lock time,
  5 s measured).
- The first plug-in with the version property is the oldest one the service supports; the
  two builds installed so far (2026-12-12 and 2026-12-13) do not have it and read as
  "driver too old".

### What this asks of the installer (for its own design)

Order at install and update: stop the agent, replace the driver only if it differs, restart
Core Audio only then, start the agent. Keep the previous driver for going back, as
`install.sh` does. Uninstall removes the agent first.

### Unverified, to settle by a short trial before the plan for this piece

- **Local Network privacy.** macOS asks the user before a program may use the local
  network. Whether a launch agent that is a bare signed binary gets a usable prompt, or
  needs to live inside an app bundle to get one, is not known to me and decides how the
  engine is packaged.
- **Real-time scheduling from a launch agent:** expected to work as from a terminal; to be
  measured (the loop bench under the agent).

## Piece 4: resampled receives onto the card (the maintainer, 2026-12-13: "good to have")

Today every stream on the card must share the card's clock, so a stream on another clock
is silent ("other clock"), and on Wi-Fi the card follows the one received stream's timing
and cannot send. Anyway Stream already has what removes this: the resampler and the mixer in
`anyway-stream-audio` that the Cielo engine uses to play a stream on a sound device with a
clock of its own. This piece connects that to the card's inputs.

- A feed is one of two kinds, chosen by the bridge from the stream's description and the
  card's clock: **exact** (the stream names the clock the card is on: today's path, bit for
  bit) or **resampled** (anything else: timed from its own packets and rate-adjusted onto
  the card's clock). A feed's state says which it is, so "bit-exact" is never claimed for a
  resampled one.
- With it, "other clock" stops being a silent state on a wired Mac: the stream plays,
  resampled, and says so.
- **Wi-Fi after this piece:** the card runs on this Mac's clock; every receive is resampled
  and plays; a send over Wi-Fi is off unless a person turns it on for that send, and is
  then marked "high latency, Anyway Stream devices only" (a receiver must time it from its
  packets, about 250 ms by default; hardware that needs a shared network clock will not
  play it). The default send stays "needs a wired network" on Wi-Fi.
- The exact path must not change: the loops in `sound-card.md` stay bit-exact with
  resampled feeds running beside them on other inputs.
- To settle in its plan: where the resampling runs (the mixer's callback is driven by a
  sound device today; here the bridge's real-time thread drives it), and its cost per
  channel on that thread at 64 and 256 channels.

Until this piece is built, Wi-Fi is receive only as piece 3 says, and that receive is
today's stream-clock path.

## Owner-only memory (its own design; why it is not simple)

The shared memory is created by the plug-in, which runs as a system account inside Core
Audio's sandboxed helper, with mode 0666 so that the user's program can open it. It cannot
simply be made 0600: the creator is not the user. The likely answers (the plug-in handing
the memory to one checked client over a Mach service it is allowed to name, or an access
list written by the installer) need a trial of what the sandbox permits. Either changes the
layout or how it is opened, so it goes before the installer.

## What a screen would read (nothing is built for it here)

From AES70 alone: device name; clock state and master; the card's counts and names; each
send and each subscription with its state; the device-level states above; the event
history. A menu bar item later is a small AES70 controller for the local engine.

## Left to the builder

- The bridge crate's exact types and names; how feeds and sends are handed across to the
  real-time thread without allocating there.
- The property the plug-in publishes its version through, and the version's form.
- The launch agent's property list details; retry intervals (a few seconds).
- How "the Mac's name" is read, and what is done when it changes (my lean: the stored
  name wins until a person renames the device in the controller).

## What the first plan covers

Piece 1 and the driver half of piece 3 (the plug-in's version property and the reading of
it in `anyway-card`), in the Anyway Stream repository only. Nothing in Cielo. The plan stops
for the maintainer at the hardware checks (the bench on the hardware clock) and at anything that
installs a driver.

## Calls I made, for the maintainer to check

- Clock with no master: the service serves as grandmaster at the lowest priority.
- A per-user launch agent, not a boot-time daemon.
- `anyway card` stays and is refused while the service owns the card.
- The default send is made once, when the patch store is first created, and is not made
  again if deleted. It is L24, 48 kHz, 1 ms, and carries the Mac's computer name.
- The engine grows the card to fit the patch and never shrinks it.
- The interface is picked automatically (wired with a clock first) unless one is stored.
- The two drivers installed so far are "too old" for the service: the service needs one
  more driver install.
- The bridge crate lives in the Anyway Stream repository's root workspace (`crates/`) and is
  published to crates.io with the library crates.
- Owner-only memory, the installer and the menu bar item are separate designs.
- A feed says whether it is exact or resampled; a send over Wi-Fi (after piece 4) is per
  send, off by default, and the default send is never sent over Wi-Fi.

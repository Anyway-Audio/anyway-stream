# anyway-card-bridge

The bridge between a sound card and AES67 streams: a host program puts
streams from the network on the card's inputs and sends the card's
outputs as streams, with the card following the network's clock (PTP, a
received stream's own clock, or this machine's). Part of
[Anyway Stream](https://github.com/Anyway-Audio/anyway-stream); the command
`anyway card` is its first host.

- `Bridge` and `Owned` drive any card that implements `CardHost` (its
  owner side) and `line::CardIo` (its real-time side), on every system.
  On macOS the crate has the Anyway Card, `MacCard` (`MacBridge`). On
  Windows it has the Anyway Card for Windows (the kernel driver of
  `windows-driver/`, test-signed, alpha), `WinCard` (`WinBridge`): owned
  through its control device, which opens for Administrators (an elevated
  process), SYSTEM, and the engine service's service SID only (the driver's
  `anyway.h`), so a host that runs as a service runs as one of those; the
  card is sized by its driver, not by the host. On Linux, with the
  feature `pipewire` (PipeWire 0.3.50 or later and libclang to build), it
  has a card in PipeWire, `pipewire::PwCard`, not yet run on a bench.
- The real-time thread never allocates, frees, locks or prints.
- The crate documentation (on docs.rs, for macOS) walks a host through it,
  from owning the card to stopping it.

## Pin it, and `anyway-stream`, with `=`

This crate is in alpha. Depend on it, and on `anyway-stream` if you use it
too, at an exact version: for `anyway-stream`, the same exact version this
crate's own Cargo.toml pins (its `anyway-stream = { ..., version = "=..." }`
line):

```toml
[dependencies]
anyway-card-bridge = "=VERSION"  # the release you build on
anyway-stream = "=VERSION"              # the one that release pins
```

Cargo reads a plain `"0.1.0-alpha.N"` as `^0.1.0-alpha.N`, which matches
later alphas as well, and an alpha may change anything. Each release of
this crate is built on one release of `anyway-stream`, pinned exactly, and
the two should move together.

Only the types of `anyway-stream` that this crate's own types carry are
re-exported at its root (`StreamInfo`, `ClockStatus`, `Why`), with the
browser that finds a stream by name (`Browser`, `Lookup`). Anything else
of `anyway-stream` you name yourself: then you depend on `anyway-stream` directly,
at the version this crate pins. A card implementer needs `anyway-stream` only
for the local clock its times are in (`anyway_stream::net::local_now_ns`): no
`anyway-stream` type is in the signatures of `CardHost`, `line::CardIo` or
`line::Reattach`.

## When the network goes away and comes back

- **The interface goes away** (an adapter unplugged, Wi-Fi dropped): a
  feed whose stream comes in on it is kept, silent, for as long as
  `anyway-stream`'s receive session says the interface is away
  (`FeedState::Receiving` with `interface_away`). The session joins the
  stream's group again by itself when the interface is back, and retries
  each second a join that fails (macOS refuses it with "Can't assign
  requested address" until the adapter's address is back). Its packets
  are then waited for 5 s from the last moment it was seen away; only a
  stream whose packets stop while its interface is there (its sender
  stopped) is dropped and joined again. A send carries on trying each
  packet and is back at the first that leaves (`SendState::interface_away`
  and `away_packets` meanwhile).
- **A feed that cannot be joined** (its start fails, for any reason) is
  never refused for good: it is tried again after 1 s, then 2, 4, 8, 16
  and 30 s, and every 30 s after that, until it starts or is removed.
- **PTP loses its lock while the card follows PTP** (after a sleep of the
  machine, or a grandmaster lost): a feed judged meanwhile is refused as
  off the card's clock (it would be timed by its own packets), and judged
  again as soon as PTP locks again.
- `anyway card` says "interface away" on its status line for a feed and
  a send while it is.

Tested on the bridge's fakes (`main_thread.rs`, `rt.rs`), not yet on a
real Mac: the re-run of the sleep on PTP and of the adapter pull is **not
yet done** for this behaviour.

## Limits

- A feed does not follow its stream's media clock anchor (`anyway-stream`'s
  `MediaAnchor`): it keeps the offset the stream had when the feed was
  made. After the sender restarts on another offset, or after this
  machine sleeps, the feed gives silence (the ring's bounds keep stale
  audio from playing), not wrong audio, until it is removed and added
  again.

## Licence

AGPL-3.0-or-later (see LICENSE) from the release after 0.1.0-beta.2;
versions already published stay MPL-2.0. Commercial licences: see
COMMERCIAL.md in the repository.

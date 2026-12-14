# paradiso-card-bridge

The bridge between a sound card and AES67 streams: a host program puts
streams from the network on the card's inputs and sends the card's
outputs as streams, with the card following the network's clock (PTP, a
received stream's own clock, or this machine's). Part of
[Paradiso](https://github.com/TheChaseFiore/paradiso); the command
`paradiso card` is its first host.

- `Bridge` and `Owned` drive any card that implements `CardHost` (its
  owner side) and `line::CardIo` (its real-time side), on every system.
  On macOS the crate has the Paradiso sound card, `MacCard`
  (`MacBridge`).
- The real-time thread never allocates, frees, locks or prints.
- The crate documentation (on docs.rs, for macOS) walks a host through it,
  from owning the card to stopping it.

## Pin it, and `paradiso`, with `=`

This crate is in alpha. Depend on it, and on `paradiso` if you use it
too, at an exact version: for `paradiso`, the same exact version this
crate's own Cargo.toml pins (its `paradiso = { ..., version = "=..." }`
line):

```toml
[dependencies]
paradiso-card-bridge = "=VERSION"  # the release you build on
paradiso = "=VERSION"              # the one that release pins
```

Cargo reads a plain `"0.1.0-alpha.N"` as `^0.1.0-alpha.N`, which matches
later alphas as well, and an alpha may change anything. Each release of
this crate is built on one release of `paradiso`, pinned exactly, and
the two should move together.

Only the types of `paradiso` that this crate's own types carry are
re-exported at its root (`StreamInfo`, `ClockStatus`, `Why`), with the
browser that finds a stream by name (`Browser`, `Lookup`). Anything else
of `paradiso` you name yourself: then you depend on `paradiso` directly,
at the version this crate pins. A card implementer needs `paradiso` only
for the local clock its times are in (`paradiso::net::local_now_ns`): no
`paradiso` type is in the signatures of `CardHost`, `line::CardIo` or
`line::Reattach`.

## Limits

- A feed does not follow its stream's media clock anchor (`paradiso`'s
  `MediaAnchor`): it keeps the offset the stream had when the feed was
  made. After the sender restarts on another offset, or after this
  machine sleeps, the feed gives silence (the ring's bounds keep stale
  audio from playing), not wrong audio, until it is removed and added
  again.

## Licence

MPL-2.0 (see LICENSE).

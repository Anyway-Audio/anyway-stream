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
too, at an exact version:

```toml
[dependencies]
paradiso-card-bridge = "=0.1.0-alpha.4"
paradiso = "=0.1.0-alpha.4"
```

Cargo reads a plain `"0.1.0-alpha.4"` as `^0.1.0-alpha.4`, which matches
later alphas (`0.1.0-alpha.5` and on) as well, and an alpha may change
anything. Each release of this crate is built on one release of
`paradiso`, pinned exactly, and the two should move together.

Only the types of `paradiso` that this crate's own types carry are
re-exported at its root (`StreamInfo`, `ClockStatus`, `Why`), with the
browser that finds a stream by name (`Browser`, `Lookup`). Anything else
of `paradiso` you name yourself: then you depend on `paradiso` directly,
at the version this crate pins. A card implementer always does, for the
ring the audio goes through (`paradiso::ring`) and the local clock
(`paradiso::net::local_now_ns`).

## Licence

MPL-2.0 (see LICENSE).

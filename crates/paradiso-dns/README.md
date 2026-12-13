# paradiso-dns

DNS messages for finding services on a network: the wire format of
RFC 1035 as multicast DNS (RFC 6762) and DNS-SD (RFC 6763) use it.
Part of [Paradiso](https://github.com/TheChaseFiore/paradiso), shared by
its RAVENNA discovery and by AES70 device discovery.

- No I/O, no dependencies, no `unsafe`; `no_std` with `alloc`.
- Its own version line, released only when it changes. Paradiso's crates
  require it at an exact version (`=0.1.0-alpha.1`).

What it holds now:

- `wire`: questions and the pointer, service, text and address records,
  as `paradiso-proto` has offered them since its first release
  (`paradiso_proto::dns` is this module, re-exported).

Planned in the same crate: a browser and a responder with no I/O of
their own, then a thread that drives them over sockets behind a `std`
feature.

Alpha: expect the interface to change.

Licensed under the [Mozilla Public License 2.0](LICENSE).

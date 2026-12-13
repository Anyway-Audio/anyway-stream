# paradiso-dns

DNS messages for finding services on a network: the wire format of
RFC 1035 as multicast DNS (RFC 6762) and DNS-SD (RFC 6763) use it.
Part of [Paradiso](https://github.com/TheChaseFiore/paradiso), shared by
its RAVENNA discovery and by AES70 device discovery.

- No I/O, no dependencies, no `unsafe`; `no_std` with `alloc`.
- Its own version line, released only when it changes. Paradiso's crates
  require it at an exact version (`=0.1.0-alpha.1`).

What it holds now:

- `Message`, read and written with its four sections apart; records of
  type A, AAAA, PTR, SRV, TXT (strings kept as bytes, `Txt::get` by
  RFC 6763's key rules) and NSEC, any other kept as its bytes; questions
  of any type (ANY) and class; names compressed on writing (RFC 6762
  §18.14); `Record::canonical_cmp` and `tiebreak`, the order RFC 6762
  §8.2 settles simultaneous probes by.
- Reading is for bytes off the network: every length, count and pointer
  is checked, a compression pointer may only lead back to an earlier
  name, nothing recurses, a record that cannot be read costs only
  itself, and what is set aside is bounded (at most 65535 bytes read
  and 1024 questions and records; one buffer per name, however many
  pointers lead to it), at most 604 160 bytes plus 16 per input byte.
  Records that cannot be written again (data of the wrong length for
  their type, or of a type that may hold compressed names but is not
  read here) are skipped and counted, so what is read can be relayed.
  The tests change every byte of a sample response to
  every other value without a panic, and count what hostile messages
  make it set aside.
- `wire`, legacy: questions and the pointer, service, text and address records,
  as `paradiso-proto` has offered them since its first release
  (`paradiso_proto::dns` is this module, re-exported), now read and
  written through `Message`.

- `browser`: a DNS-SD browser as a state machine with no I/O and no
  clock (time in milliseconds is passed in): it asks for a service
  type's PTR records with the timing and known-answer suppression of
  RFC 6762 §5.2 and §7.1, resolves each instance's SRV, TXT and A
  records, refreshes them at 80-95 % of their TTL, follows goodbyes and
  cache flushes (§10.1, §10.2), and reports each instance found, changed
  or lost per interface. Everything it holds is bounded (`BrowseLimits`,
  which states the worst case in bytes: 3.46 MB at the defaults, 54 KB
  with `BrowseLimits::small()`), and a packet it refuses costs no more
  than reading it.
- `sd`: what the browser and the responder share: `ServiceType`,
  `IfIndex`, `Transmit`, `MDNS_PORT` and `MDNS_GROUP_V4`.

Planned in the same crate: a responder with no I/O of its own, then a
thread that drives both over sockets behind a `std` feature.

Alpha: expect the interface to change.

Licensed under the [Mozilla Public License 2.0](LICENSE).

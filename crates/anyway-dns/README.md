# anyway-dns

DNS messages for finding services on a network: the wire format of
RFC 1035 as multicast DNS (RFC 6762) and DNS-SD (RFC 6763) use it.
Part of [Anyway Stream](https://github.com/Anyway-Audio/anyway-stream), shared by
its RAVENNA discovery and by AES70 device discovery.

- By default no I/O, no dependencies, no `unsafe`; `no_std` with
  `alloc`. The `std` feature adds the socket driver (below), with
  `socket2`, `if-addrs` and `libc`, and `unsafe` only in its socket code.
- Its own version line, released only when it changes. Anyway Stream's crates
  require it at an exact version (`=0.1.0-alpha.2`).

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
  as `anyway-stream-proto` has offered them since its first release
  (`anyway_stream_proto::dns` is this module, re-exported), now read and
  written through `Message`.
- `sd`: what the browser and the responder share: `ServiceType`,
  `IfIndex`, `Transmit`, `MDNS_PORT` and `MDNS_GROUP_V4`.

- `driver` (feature `std`): the browser and the responder on real
  IPv4 UDP sockets, run by one thread (below).

## Browser

`browser`: a DNS-SD browser as a state machine with no I/O and no clock
(time in milliseconds is passed in). It asks for a service type's PTR
records with the timing and known-answer suppression of RFC 6762 §5.2
and §7.1, resolves each instance's SRV, TXT and A records, refreshes
them at 80-95 % of their TTL, follows goodbyes and cache flushes
(§10.1, §10.2), and reports each instance found, changed or lost per
interface. Everything it holds is bounded (`BrowseLimits`, which states
the worst case in bytes: 3.46 MB at the defaults, 54 KB with
`BrowseLimits::small()`), and a packet it refuses costs no more than
reading it. It reports one SRV record per instance, the one received
last, without weighing priority and weight (RFC 6763 §5): where several
persist (sent without the cache-flush bit, by a proxy or during a name
conflict), the one reported may alternate as they are refreshed.

## Responder

`responder`: a multicast DNS responder for DNS-SD services as a state
machine with no I/O and no clock (time and packets are passed in).

- It probes the host name and each instance name, settles simultaneous
  probes, renames on a conflict ("Name (2)", `host-2.local`), announces,
  and says goodbye (twice, and for everything at `shutdown`).
- It answers with the additional records, delays, multicast rate limit,
  known-answer suppression, unicast replies, legacy unicast and NSEC
  that RFC 6762 and RFC 6763 ask for.
- Nothing naming the host goes out before the host name is won.
- IPv4 only.
- Unicast replies are rate limited against reflection off forged
  sources.
- Conflicts are paced by §8.1's rule and a long-window rule per name.
- Every queue is bounded (`ResponderLimits`, which states the worst
  case in bytes: 428 432 at the defaults, 30 768 with
  `ResponderLimits::small()`).
- No packet, limit or time can make it panic (fuzzed).

One stated departure from RFC 6762 §9: a name it holds stays answered
while a conflicting record is checked with fresh probes. It is given
up only if the probes are contested, so that one forged packet a
second cannot silence a host. The module documentation gives the rule
and its bound.

Not met a real network yet. Nothing in Anyway Stream registers a service
yet; RAVENNA browsing uses the browser through the driver.

## Driver

`driver::Mdns` (feature `std`): one thread and one socket that run the
responder and any number of browses, with a small handle API:
`Mdns::start(MdnsConfig)`, `browse(types) -> BrowseHandle` (events with
`next_event`, `recv_timeout`; dropped, it stops), `register(spec) ->
Registration` (`update`, `unregister`, `instance`, `is_live`, events;
dropped, its goodbye goes out), `stats`, `shutdown`. Cloning an `Mdns`
shares it; it stops with the last handle.

- The socket: port 5353 with `SO_REUSEADDR` and `SO_REUSEPORT`, to share
  it with the system's responder; bound to 224.0.0.251 on Linux, so that
  no unicast to port 5353 meant for the system's responder is taken
  (RFC 6762 §15), to 0.0.0.0 on macOS; `IP_MULTICAST_ALL` off (Linux);
  the group joined on each interface used; `IP_PKTINFO` for the
  interface each packet came in on; `IP_MULTICAST_IF` for the one each
  goes out on; time to live 255 (§11); multicast loopback on.
- Received packets are taken only from an interface in use and from the
  local link (§11: sent to the group, or from a subnet of the
  interface).
- Interfaces: every IPv4 interface that is up and can multicast, without
  loopback, by default; or a list (names, addresses or indexes). Listed
  again every 5 s (`RESCAN_INTERVAL`): new ones are joined, lost ones
  reported down to the state machines.
- The responder claims the host name only once a service is registered.
- No consumer can stall the thread: event channels are bounded; a full
  browse channel leaves its events waiting, coalesced, in the bounded
  browser; a full registration channel drops events, counted, while
  `instance` and `is_live` stay current.
- Shutdown sends the responder's goodbyes (250 ms), leaves the groups
  and joins the thread: about 300 ms measured.
- IPv4 only; no registration through the system's daemon yet.
- A query sent by direct unicast to one of an interface's own addresses
  (RFC 6762 §5.5) goes to `Responder::handle_direct` and is answered as
  a QU query. Only on macOS: on Linux the socket is bound to the group,
  so no unicast packet ever reaches it.
- An interface whose addresses change is rejoined by its new address if
  the one it was joined by is gone (macOS joins and sets
  `IP_MULTICAST_IF` by address; libc 0.2 has no `IP_MULTICAST_IFINDEX`
  for Apple targets).
- Loopback is the system's `IFF_LOOPBACK` flag (Linux, macOS), else an
  address in 127/8.
- The default host name: on Linux, the kernel's host name's first label
  with `-mdns` added (`<label>-mdns.local`), so it never collides with
  the system responder's; on other platforms, `mdns-host.local`. Set
  `MdnsConfig::host` to choose.
- Idle cost: the thread wakes at least every 50 ms to look for commands,
  so about 20 wakeups a second per driver, with nothing to do.

### macOS: unverified

On macOS the socket binds 0.0.0.0:5353, beside the system's
`mDNSResponder`. With `SO_REUSEPORT` on both, a unicast packet to port
5353 may be delivered to this socket and not the system's (which one
gets it is not known), so this driver may take unicast meant for the
system responder. None of this has been run on a Mac. What a Mac must
check:

- Who receives a unicast packet to port 5353 when both sockets share
  the port: this driver, the system, or both.
- That `IP_PKTINFO`'s `ipi_addr` is the packet's destination (the
  group, or our own address for direct unicast) and `ipi_ifindex` its
  interface.
- That joining the group and setting `IP_MULTICAST_IF` by address work
  on each interface, and sends leave on the interface named.
- That after an interface's address changes, or it detaches and comes
  back, the driver rejoins and its sends work again.

A service whose host publishes no TXT record is never resolved, so
`anyway-stream`'s `RavennaBrowser`, which browses through this driver, never
reports such a device (RFC 6763 §6 requires a TXT record; not checked
against real devices).

In the `anyway-stream` workspace, the plain test
`a_sent_stream_is_found_and_lost` (with `ANYWAY_STREAM_TEST_INTERFACE` set to
127.0.0.1) starts a production driver on port 5353 on loopback, as the
browser it replaced did; it is now bound to the group.

Run so far on Linux loopback only, with a test hook (`test-hooks`
feature: a group and port of a test's own, time to live 0); never beside
a real system responder, never on a real network. The macOS socket code
is compiled, not run.

Alpha: expect the interface to change.

## Releases

- 0.1.0-alpha.2: a browser could report a service's old port for up to
  about 96 s after an update (two SRV records held in the same
  millisecond); fixed. Description corrected.
- 0.1.0-alpha.1: the first release.

Licensed under the [GNU Affero General Public License, version 3 or
later](LICENSE) (AGPL-3.0-or-later) from the release after 0.1.0-beta.1;
versions already published keep the licence they were published under (the
Mozilla Public License 2.0 for 0.1.0-beta.1). Commercial licences: see
[COMMERCIAL.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/COMMERCIAL.md).

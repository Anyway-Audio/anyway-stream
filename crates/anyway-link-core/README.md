# anyway-link-core

The logic of a link that carries audio between two sites, with no sockets,
no clock reads and no threads: the caller hands in datagrams and the time,
and takes out datagrams to send.

- `address`: which addresses a link may use (private and VPN ones only)
- `session`: calling, answering, keeping and ending a link
- `wire`: the link's own messages; `rtcp`: the RTCP ones (RFC 3550, RFC 4585)
- `history`: the sent packets kept for repair, and the cap on copies
- `repair`: which packets are missing, when to ask, and what was a dropout
- `delay`: the delay chosen at the start, then held
- `breaker`: stopping a stream the line cannot carry
- `status`: the link's state in words

`no_std` with `alloc`. Every buffer is allocated when a link starts and its
size follows from this end's own settings, never from what the network sends.

Used by [Anyway Stream](https://github.com/Anyway-Audio/anyway-stream); the
design is in its `docs/design/wan-links.md`. AGPL-3.0-or-later.

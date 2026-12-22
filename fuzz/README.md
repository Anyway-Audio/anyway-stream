# Fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer) targets
for every parser of network input. A workspace of its own, not published;
it uses only the public API of `anyway-stream-proto` and `anyway-dns`, which
hold every parser but a link's (nothing in `anyway-stream` parses bytes from a socket
except by calling them), of `anyway-link-core`, which holds those, and of `anyway-stream` for what interprets them
statefully (the AM824 reader and the receiver).

## Run

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
cd fuzz
cargo +nightly fuzz build                       # every target
cargo +nightly fuzz run sdp -- -max_total_time=60
```

`cargo fuzz run` adds what it finds to `corpus/<target>/`; to keep the
checked-in seeds as they are, name a scratch directory first:
`cargo +nightly fuzz run sdp /some/scratch/sdp corpus/sdp`. Nothing here
touches the network: inputs are bytes in memory. CI runs each target for
60 s (job "Fuzz targets"), and the workflow "Fuzz nightly" (`.github/workflows/fuzz-nightly.yml`) runs each for 5 minutes every night. Its results are in that workflow's run log, one job per target; the corpus is carried between nights in the Actions cache (`fuzz-corpus-<target>-*`); a crash fails the job, is printed as a hex dump in the log, and is kept as the artifact `fuzz-crash-<target>` for 14 days.

## Targets

Each must never panic, overflow or allocate without bound. Where the crate
has a writer, a successful parse is also written and parsed again, and
the two values must be equal.

| Target | Entry point | Round trip |
| --- | --- | --- |
| `rtp` | `rtp::RtpPacket::parse` | header `write` |
| `sdp` | `sdp::Sdp::parse`, then `streams`, `left_out`, `groups`, `duplicates`, `include_sources` | each `StreamInfo::to_sdp` |
| `sap` | `sap::SapPacket::parse` | `sap::write` (IPv4 origins) |
| `ptp` | `ptp::parse` | `ptp::write` (not `Message::Other`) |
| `ptp_management` | `ptp::management::parse` and the data-field readers, then `OrdinaryClock::handle_message`, whose answers must be RESPONSE or ACKNOWLEDGE management messages to the request's sequenceId and source | `management::write`, written twice the same |
| `ptp_peer_delay` | `OrdinaryClock` on a P2P port: `handle_message` of any messages at any times (Pdelay_Req, Pdelay_Resp and Pdelay_Resp_Follow_Up from any ports, in any order), `poll`, and `sent` for each departure it reports | none; what it sends parses, never a Delay_Req, at most one Pdelay_Resp a message; the link delay is 0 to 10 ms and the neighbor rate ratio within 0.1 % of 1 |
| `rtsp` | `rtsp::Response::parse` | none (no writer) |
| `describe_request` | `anyway_stream::describe_server::protocol::parse_head`, then `answer` or `refusal`, up to 16 requests in a row | none; a head never takes more than `MAX_HEAD` bytes or `MAX_HEADERS` lines, answers stay small |
| `link` | what a link between sites takes from its port: `anyway_link_core::wire::Message::read` and `rtcp::read_nacks`; two ends of `session::Link`, brought up first, given lost, repeated, changed and made-up datagrams from several ports at any times; `timeline::Timeline`, `repair::Repair` and `history::History` under any headers, gaps and requests | `Message::write`; no answer is longer than a hello, the path moves only to an address that answered, only sent packets are sent again and never more than twice as many |
| `dns_wire` | `dns::Message::parse_counting_skipped` (anyway-dns `wire`) | `Message::write` |
| `dns_message` | `anyway_dns::Message::parse` | `Message::write` |
| `am824_reader` | `anyway_stream::am824::Am824Reader::read`, with resets, at any timestamps | none; counters never go down, samples are finite PCM, nothing allocates |
| `receiver` | `anyway_stream::receiver::Receiver::push` of AM824 and F32 packets, any sequence numbers, timestamps and SSRCs, with a `StatusReader` read between them | none; the ring holds finite samples (F32 never subnormal, AM824 in -1.0..1.0), the packet count never goes down |

## Seeds

`corpus/<target>/` holds the repository's own unit-test examples
(documentation addresses and made-up clock identities, as in the tests):
the Dante, RAVENNA and DUP descriptions of `anyway-stream-proto`'s SDP tests
and `tests/hostile.rs`, the RTSP responses of `rtsp.rs`'s tests, and the
DNS-SD answer and EDNS query of `wire.rs`'s tests. Binary seeds are
written by the crates' own writers. No capture of a real network is
used. To make them again: `cargo +nightly run --example make_seeds -- corpus`.

### Grown corpora

Besides those hand-written seeds, `corpus/<target>/` holds the corpora the
2026-12-17 campaign grew (8 targets, about 8.5 CPU-hours each, no crashes),
reduced with libFuzzer's `-merge=1` (what `cargo fuzz cmin` runs) so that
each file adds coverage; files are named by the SHA-1 of their content.
They are mutations of the seeds above, so they hold only the seeds' made-up
addresses, and each was checked with `scripts/privacy-scan.sh` (a mutation
that made a private-looking address was dropped). To stay small the `sdp`
corpus keeps only files of at most 1 KiB (2,426 files, 0.7 MB; coverage 2,000
edges, the full minimised corpus had 1,999). Do not commit what a run adds
as it is: run with a scratch directory first (see Run), merge it with
`cargo +nightly fuzz cmin <target>`, drop files over 1 KiB for `sdp`, and run
the scan before adding any.

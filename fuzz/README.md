# Fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer) targets
for what interprets network input statefully: the AM824 reader, the
receiver, the ordinary clock's management and peer delay handling, and
the description server. A workspace of its own, not published; it uses
only the public API of `anyway-stream` (and the message types of
`anyway-stream-proto`), but for `ptp_path`.

The targets for the parsers themselves (`rtp`, `sdp`, `sap`, `ptp`,
`rtsp`, `pcm_decode`, `dns_wire`, `dns_message`), their seeds and their
grown corpora moved to [Anyway Base](https://github.com/Anyway-Audio/anyway-base/tree/main/fuzz)
on 2026-12-22, with `anyway-stream-proto` and `anyway-dns`.

## Run

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
cd fuzz
cargo +nightly fuzz build                       # every target
cargo +nightly fuzz run receiver -- -max_total_time=60
```

`cargo fuzz run` adds what it finds to `corpus/<target>/`; to keep the
checked-in seeds as they are, name a scratch directory first:
`cargo +nightly fuzz run receiver /some/scratch/receiver corpus/receiver`. Nothing here
touches the network: inputs are bytes in memory. CI runs each target for
60 s (job "Fuzz targets"), and the workflow "Fuzz nightly" (`.github/workflows/fuzz-nightly.yml`) runs each for 5 minutes every night. Its results are in that workflow's run log, one job per target; the corpus is carried between nights in the Actions cache (`fuzz-corpus-<target>-*`); a crash fails the job and names its target in the log, and no more: the log of a public repository is public, so the crashing input is neither printed nor kept. To get it, run that target for 5 minutes on a machine of ours.

## Targets

Each must never panic, overflow or allocate without bound. Where the crate
has a writer, a successful parse is also written and parsed again, and
the two values must be equal.

| Target | Entry point | Round trip |
| --- | --- | --- |
| `ptp_management` | `ptp::management::parse` and the data-field readers, then `OrdinaryClock::handle_message`, whose answers must be RESPONSE or ACKNOWLEDGE management messages to the request's sequenceId and source | `management::write`, written twice the same |
| `ptp_peer_delay` | `OrdinaryClock` on a P2P port: `handle_message` of any messages at any times (Pdelay_Req, Pdelay_Resp and Pdelay_Resp_Follow_Up from any ports, in any order), `poll`, and `sent` for each departure it reports | none; what it sends parses, never a Delay_Req, at most one Pdelay_Resp a message; the link delay is 0 to 10 ms and the neighbor rate ratio within 0.1 % of 1 |
| `ptp_unicast` | `OrdinaryClock` following two clocks by address, and one serving two: any messages from any addresses at any times, `poll`, `sent` and `leave` | none; what they send parses and goes only to the addresses given; at most one answer to a Signaling message |
| `ptp_path` | The list of clocks an Announce has come through (IEEE 1588-2019 16.2), read by the port of `--lead-on`: private code, shown by `anyway-stream`'s feature `test-hooks`. Compared with a second reader written from the layout | a list written into an Announce is read back the same |
| `describe_request` | `anyway_stream::describe_server::protocol::parse_head`, then `answer` or `refusal`, up to 16 requests in a row | none; a head never takes more than `MAX_HEAD` bytes or `MAX_HEADERS` lines, answers stay small |
| `am824_reader` | `anyway_stream::am824::Am824Reader::read`, with resets, at any timestamps | none; counters never go down, samples are finite PCM, nothing allocates |
| `receiver` | `anyway_stream::receiver::Receiver::push` of AM824 and F32 packets, any sequence numbers, timestamps and SSRCs, with a `StatusReader` read between them | none; the ring holds finite samples (F32 never subnormal, AM824 in -1.0..1.0), the packet count never goes down |

## Seeds

`corpus/<target>/` holds each target's seeds and what its campaigns grew,
reduced with libFuzzer's `-merge=1` (what `cargo fuzz cmin` runs) so that
each file adds coverage; files are named by the SHA-1 of their content.
They are made of the tests' own examples (documentation addresses and
made-up clock identities), and each was checked with
`scripts/privacy-scan.sh` (a mutation that made a private-looking address
was dropped). No capture of a real network is used. Do not commit what a
run adds as it is: run with a scratch directory first (see Run), merge it
with `cargo +nightly fuzz cmin <target>`, and run the scan before adding
any.

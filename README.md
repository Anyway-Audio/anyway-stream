# Paradiso

AES67 audio over IP in Rust: an open, full-stack implementation of the
standard, built to be a library first. Early days; see State below.

The name: Dante wrote the *Inferno* first. This is the other end of the poem.

Dual-licensed under MIT or Apache-2.0.

| Crate | What it is |
|---|---|
| `crates/paradiso-proto` | Wire formats with no I/O and no dependencies: RTP, L16/L24 PCM, SDP (with the RFC 7273 clock attributes), SAP, PTPv2 messages |
| `crates/paradiso` | The engine: PTP follower, clock model, receiver, packetizer, SAP directory, plus sockets and real-time threads |
| `tools/paradiso-cli` | The `paradiso` command: `interfaces`, `discover`, `ptp`, `receive`, `send` |

## Trying it against hardware

Use a wired interface on the same switch as the devices (`paradiso interfaces`
lists addresses; pass one with `--interface`). Dante devices need AES67 mode
switched on in Dante Controller.

```
cargo build --release
target/release/paradiso discover                      # streams announced over SAP
target/release/paradiso ptp                           # follow the grandmaster
target/release/paradiso receive "name" --wav out.wav  # record a stream, report its health
target/release/paradiso send                          # announce and send a 1 kHz tone
```

## State

Working and tested without hardware: every wire format, the PTP follower
against a simulated master, the receiver under loss and reordering, and a
send → discover → receive loop on one machine.

Not yet proven: anything against a real PTP grandmaster or a real device.

Not built yet: playing to and capturing from a sound card, RAVENNA discovery
(mDNS and RTSP), acting as PTP grandmaster, kernel packet timestamps,
redundant streams (ST 2022-7), a virtual sound card, control (AES70, NMOS).

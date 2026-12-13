# Status across Paradiso, Primo Mobile and Cielo

Kept by the project manager session (the Linux laptop). Every session
working on any of the three repositories reads this first and says here,
through a pull request, what it has in flight. Last updated 2026-12-13.

## Who owns what

| Area | Owner |
|---|---|
| `macos-driver/` in Paradiso (the Core Audio plug-in, its layout, card library and bench tool) | the Mac driver session |
| `crates/paradiso-card-bridge` and `tools/paradiso-cli/src/mac_card.rs` in Paradiso, until #45 merges (proposed by the Mac driver session; then shared, API changes written here first) | the Mac driver session |
| Everything else in Paradiso | the project manager session |
| Primo Mobile | the project manager session (handed over 2026-12-13) |
| Cielo | the project manager session |
| The bench (one Dante AVIO, one switch, one wired adapter until a second arrives) | one test at a time; say here before a long run |

## Rules every session follows

- Each commit is signed off (`git commit -s`), and each new source file
  starts with the MPL-2.0 notice. CI now fails a pull request with an
  unsigned commit.
- A pull request runs fmt, clippy and the tests on Linux and on macOS.
  A change to the library is checked on both, whichever machine wrote it.
- The project's own crates require each other at exact versions
  (`=0.1.0-alpha.N`). A breaking change to a library's API is written
  here before it is merged, with the crates that must follow.
- No private network details (addresses, host names, clock identities) in
  anything tracked.
- Plans and task lists that another session needs are tracked files, not
  notes on one machine.

## In flight

| Repository | Branch or pull request | What | State |
|---|---|---|---|
| Paradiso | #42 `docs-and-pins` | exact pins; README and hardware notes brought up to date | CI running |
| Paradiso | #44 `card-overnight` | Mac card: its clock runs with no program open (installed and measured on the bench Mac), command hardening, safer `install.sh` | open, ready for review |
| Paradiso | #45 `card-bridge` (draft, on top of #44) | new crate `paradiso-card-bridge`: the card command's bridge as a library a host drives, feeds and sends added and removed while running; the plug-in's version property | 6 of 8 tasks done; the command moves onto it next |
| Paradiso | `receive-silence` (local) | exact receive reporting for Cielo: what each feed played, runs of silence with start and cause, loss told from restarts, read without the receiver's lock; additive, for the release after 0.1.0-alpha.4 | written, reviewed, fixed and tested; not pushed |
| Paradiso | `linux-card` (local) | `paradiso card` on Linux, tasks 1 and 4 of the plan below | being written |
| Cielo | #8 `ci-and-pins` | CI, sign-off check, exact pins; first build on Linux passed | CI running |
| Primo Mobile | #9 `ci` | CI running `scripts/check.sh`, sign-off check | CI running |
| Paradiso | `dns-crate` (local, on top of `send-identity`) | new crate `paradiso-dns` (plan 5b, tasks 1-2): the DNS code moved out of `paradiso-proto`, which re-exports it unchanged; then the codec's gaps | being written |
| Primo Mobile | `plan-5a-net` | new crate `aes70-net` (device server and controller client over any byte stream); 8 commits, none signed off | handed over; its plan has not reached this session |

## `paradiso card` on Linux

Decided 2026-12-13: Linux gets the whole command, with the same flags,
TOML file, channel names, status wording and silence reasons as macOS.

Shape: two PipeWire nodes in one process (a sink for the card's outputs,
a source for its inputs), driven by one real-time thread; at most 64
channels each way; `send --card` and `receive --card` stay until the new
command has passed the bench runs they passed, then go.

**From the Mac driver session, 2026-12-13: the second task below is
already done another way.** #45 moved the platform-neutral half of
`mac_card.rs` into the crate `paradiso-card-bridge` (the engine generic
over a `CardIo` trait, the queues, the main-thread rules, the wording left
in `card_report.rs`). Please read #45's description before writing
`card_main.rs`: the proposal there is that the Linux card implements
`CardIo` for its PipeWire nodes and shares the rest, and it asks two
questions back.

**Two tasks touch files the macOS command uses, and wait for the Mac
driver session to say its work in them is merged:**

- `tools/paradiso-cli/src/card_report.rs`: the status line gains a part
  that differs by system; the macOS text stays byte for byte.
- `tools/paradiso-cli/src/mac_card.rs`: its platform-neutral half (the
  main loop, the queues, the mapping and send set-up) moves to a new
  `card_main.rs` so both systems run the same code. It needs one loop run
  on a Mac before release.

## The Mac as a Cielo endpoint

Design approved 2026-12-13: `docs/design/mac-endpoint-service-design.md`.
The Cielo engine becomes a login service on the Mac that owns the Paradiso
card; six pieces. For the project manager session: **its "Piece 2" section
is what the Mac needs from Cielo's send side** (the card as the engine's
device, the default send of outputs 1-2, the states the Mac adds), and its
"Piece 4" (resampled receives onto the card) touches `paradiso-audio`'s
mixer. Piece 1 is #45.

## Breaking: a send's identity and its clock (`send-identity`, P1)

For Cielo's send side. Release 0.1.0-alpha.4 of `paradiso`,
`paradiso-audio` and `paradiso-cli` carries these (`paradiso-proto` is
unchanged and stays at 0.1.0-alpha.3):

- `SendConfig` gains `session_id: Option<u64>` and is now
  `#[non_exhaustive]`, so it can no longer be built by a struct literal
  outside `paradiso`. Build it with `SendConfig::new(name, channels)`
  (destination `None`, port 5004, domain 0, session id `None`: what
  callers got before), then set fields. It has no `Default`: a name and a
  channel count have no honest default. Callers that must follow:
  - `tools/paradiso-cli/src/mac_card.rs` (`open_sends`, macOS only):
    done on this branch (b9f64d7, `SendConfig::new`).
  - `crates/paradiso-card-bridge` on #45: its `open_send` must use
    `SendConfig::new` and pass `spec.session_id`.
  - Cielo: `crates/cielo/src/runner.rs` and
    `crates/cielo/tests/whole_engine.rs` build `SendConfig` by literal.
- `SendError` is `#[non_exhaustive]` and gains `NoLock`,
  `Domain { asked, service }`, `SessionId(u64)` and `Capture(String)`; a
  `match` over it needs a catch-all arm.
- `SendSession::open` now refuses a PTP service that is not locked
  (`NoLock`) or follows another domain than `SendConfig::domain`
  (`Domain`); see `send_session::check_clock`. Callers that wait for a
  lock first, as the command and the Mac card do, are unaffected.
- A kept session id keeps a stream's session only from the same origin
  address (the sender's interface): from another address it is a
  different session to receivers. Whether the caller should also give
  the origin address is a question for the owner.

Added, not breaking: `PtpService::domain`, `Clone for CaptureReader`,
`capture::CaptureSource` (with `take_margin_ms` and `mismatched_packets`,
which the command's status line uses, beside the brief's `take_peak` and
`correction_ppm`) and `DEFAULT_CAPTURE_DELAY_MS`, `net::LinkKind`
(`#[non_exhaustive]`) and `net::link_kind`, `paradiso_audio::Input` (with
`open_reporting`, whose callback gets a `DeviceError` saying fatal or
passing).

**`link_kind` on macOS was run on the bench Mac on 2026-12-13** (macOS
27.2.1, Apple silicon, at commit 8e5d5c0). With Wi-Fi and a USB Ethernet
adapter both up, the Wi-Fi interface read `Wireless`, the adapter `Wired`,
loopback `Unknown` (on Linux loopback reads `Wired`). With only Wi-Fi up it
read `Wireless` (the adapter's interface was gone from the system); with
only the adapter up it read `Wired`; with Wi-Fi switched off its interface
stays present but holds no address, so `link_kind` of the address it had is
`Absent` (reasoned from the code, not called directly). Still untried: a
built-in or Thunderbolt Ethernet port, a phone tether or personal hotspot,
a VPN tunnel interface, a bridge. A tether or tunnel that reads `Wired`
would let a send that should be refused go out, so callers should not rely
on `link_kind` for those. To run it again:

    cargo test -p paradiso --lib link_kind_of_every_interface -- --ignored --nocapture

## Added, not breaking: what was played (`receive-silence`)

For Cielo's dropout history, which estimates today. On the branch, for
the release after 0.1.0-alpha.4; nothing published or pinned changes:

- `PlayerStats::delivery()` counts every device frame a feed handed to
  the card once, as audio or silence, at the point it was made; the
  numbers do not depend on the block size. `PlayerStats::silence_runs()`
  gives each run of silence once it ends: `start_frame` and `frames` in
  device frames, `start_local_ns`, `media_start` (RTP timestamp),
  `late_frames` and `missing_frames` as known when it ended, a `cause`
  and an `index` with none skipped (a reader that falls more than 64
  behind is told how many it missed). `delivery().open` is the run still
  under way.
- `ReceiveSession::counts()`: `lost` without restarts or duplicates in it
  (an outage of any length is loss), `late` (kept, but after its audio
  played), `duplicates`, `old_stream` (stragglers from before a restart),
  and `ssrc_changes`, `sequence_restarts`, `timestamp_jumps`, `resets`.
  No lock.
- The recipe: count dropouts from the totals (`delivery().long_runs`,
  runs of 20 ms or more at the card's rate, start-up left out); read the
  log for when and why, polling at least every 250 ms to see every run
  under heavy loss (50% loss is about 254 runs a second); a run's
  `missing_frames` may still come, and `delivery().arrived_late_frames`
  counts those that did, so silence = never came + arrived late;
  `SenderRestart` runs are restarts, told apart on the receive side by
  `ReceiveSession::counts()`.
- Unchanged and still read by the engine: `ReceiverStats::lost` (wrong
  across a restart, as documented), `underrun_frames` (frames read early,
  not played as silence), `gaps` (runs, not time).

## `paradiso-dns` (plan 5b: discovery)

The DNS code shared by RAVENNA discovery and AES70 discovery lives in a
new crate, `crates/paradiso-dns`, with its own version line
(0.1.0-alpha.1), MSRV 1.85, `no_std` with `alloc`, no dependencies.

- `paradiso_proto::dns` is now `paradiso_dns::wire`, re-exported: the
  same items under the same path, so nothing that uses it changes.
  `paradiso-proto` pins `paradiso-dns` at `=0.1.0-alpha.1`.
- New at the crate's root (not breaking: nothing used it before):
  `Message`, `Question`, `Record` and `Edns`, non-exhaustive with public
  fields (made by `new`, `query`, `response` or `default`, then set field
  by field), the four sections apart, `opcode`, `rcode`, `edns` and
  `skipped`; `RecordData` with `Aaaa`, `Nsec`, binary `Txt` and
  `Other { record_type, data }`; `canonical_cmp` and `tiebreak`
  (RFC 6762 §8.2); `Error`; a `Name` of its own, one buffer, private,
  always valid, displayed with escapes. Reading is bounded:
  `MAX_MESSAGE_LEN` (65535 bytes) and `MAX_ENTRIES` (1024), so at most
  604 160 bytes plus 16 per input byte are set aside (1.65 MB for 64 KiB;
  1.26 MB the most measured); a record that cannot be read, where its
  end can be found, is skipped and counted, as is one that could not be
  written again (data of the wrong length for its type, or of a type
  that may hold compressed names and is not read here).
- `wire` (`paradiso_proto::dns`) is unchanged in its interface and reads
  through the root's reader. It now refuses what it used to read only
  in these ways: a compression pointer that does not lead back to an
  earlier name, or leads into the header; a name of 256 bytes; an OPT
  record outside the additional section, a second one, or one not owned
  by the root; a message past the two limits; and one whose names and
  text strings would take more than 1 MiB as `String`s (the most a
  legitimate message the tests build takes is 0.65 MB). It leaves out
  records it used to keep: a PTR or SRV whose name runs past its data
  (kept garbled before), an NSEC that cannot be read (kept as
  `Other(47)`), an A of other than 4 bytes, an SRV of fewer than 7, and
  the types it does not read that may hold compressed names. And it
  reads what it used to refuse: a record whose name or data cannot be
  read is left out instead of failing the message;
  `wire::Message::parse_counting_skipped` (new, additive) says how many,
  and RAVENNA discovery does not take a DNS server's list with any left
  out as the whole list, so nothing is lost for it. `wire` is not safe
  to read and write back (AAAA, NSEC and other types are kept only as
  their type), as it never was. No known sender is affected.
- `paradiso-proto`'s sources now differ from its published 0.1.0-alpha.3
  (one module became a re-export and it gained a dependency). Its next
  publication needs a new version, and `paradiso`'s pin on it must
  follow; `paradiso-dns` must be published first.

## Next, in order

1. Merge the pull requests above as their CI passes.
2. `paradiso card` on Linux: the pure parts, then the PipeWire nodes, then
   the laptop checks, then the bench.
3. Bench, when the network is free: the one-hour run of the Linux card
   into the AVIO; Cielo's engine on Linux against the AVIO.
4. Cielo: the engine's send side; the three parked decisions in
   `docs/engine-receive-open-items.md` of that repository.
5. Primo Mobile: finish `aes70-net`; network announcement (mDNS/DNS-SD),
   which Cielo's controller app needs.
6. The controller app's design.

## Known and open

- The one-hour run of the Linux card into the AVIO was attempted on
  2026-12-13 and did not start: the AVIO was no longer playing the stream
  it had been subscribed to the night before, and re-making a Dante
  subscription needs Dante Controller on the wired adapter.
- `paradiso-cli` needs `SendSession::leave_announced`, which is not in the
  published `paradiso` 0.1.0-alpha.3: it is in 0.1.0-alpha.4. It also
  uses `Card::time_rt` and `Card::input_missing`, which are not in the
  published `paradiso-card` 0.1.0-alpha.2: before `paradiso-cli`
  0.1.0-alpha.4 is published, `paradiso-card-layout` and `paradiso-card`
  must be published at 0.1.0-alpha.3 and the command's pin on the card
  moved to `=0.1.0-alpha.3`, or the command does not build on macOS from
  crates.io.
- The bench Mac has the 2026-12-13 plug-in installed; #45 builds a newer
  one (with the version property) that is not installed.
- The files under `macos-driver/` are not rustfmt-clean in a fresh
  checkout, so CI's format check leaves that workspace out.
- GitHub's macOS runners do not deliver a multicast packet back to the
  interface that sent it; tests that send and listen are left out of the
  macOS job and run on Linux.

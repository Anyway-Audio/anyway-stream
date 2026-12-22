<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# anyway-analyzer

Measures AES67 and SMPTE ST 2110-30/-31 audio streams, and the PTP beside
them, from packets: a pcap or pcapng capture file's, or ones a program
hands over as they come. No I/O: no sockets, no files, no clock but the
times given with the packets. The report is plain types that serialise
with serde, and prints as text. Every check names the clause it is held
against.

It is the library behind `anyway analyze <capture>` in the
[`anyway` command](https://github.com/Anyway-Audio/anyway-stream). The
user's guide is
[docs/analyzer.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/analyzer.md);
what is measured, how, and each verdict's clause are in
[docs/design/analyzer.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/design/analyzer.md).

```rust
use anyway_analyzer::{analyze_capture, Options};

fn report(capture_file: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let report = analyze_capture(capture_file, &[], Options::default())?;
    print!("{report}");
    for (about, verdict) in report.verdicts() {
        println!("{about}: {} {}", verdict.check, verdict.level.word());
    }
    Ok(())
}
```

Without the `pcap` feature (on by default) the crate takes packets one at
a time (`Analyzer::frame`, `Analyzer::datagram`), depends only on
`anyway-stream-proto` and `serde`, and is `no_std` with `alloc`.

Alpha: the report's types may change in any release until the desktop
application's screens are built on them. `Report::schema` is raised when
a field changes its meaning or goes away.

Licensed under the GNU Affero General Public License, version 3 or
later. Commercial licences: see
[COMMERCIAL.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/COMMERCIAL.md).

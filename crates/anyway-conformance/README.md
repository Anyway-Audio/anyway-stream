<!-- SPDX-License-Identifier: AGPL-3.0-or-later -->
<!-- Copyright (C) 2026 Chase Fiore -->

# anyway-conformance

Anyway's conformance switch, written once for every Anyway product: one
setting, "a global with individual overrides". Part of
[Anyway Audio](https://anyway.audio). The design is
[docs/design/conformance.md](https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/design/conformance.md).

- `DEPARTURES`: every place where Anyway's default or a flag departs from
  a standard, with its clauses (numbers only), our default, the
  standard's, and the reason.
- `Spec`: the setting's text, `strict,ptp.serve-hold=on`, parsed and
  printed.
- `Setting` and `resolve`: the setting from each source, merged; the
  departures in force for a product; the flags strict refuses, in one
  message shape.
- `ptp`: the PTP defaults and ranges each strict standard sets, and the
  conflicts between two of them on one PTP instance.
- `identity`: clockIdentity from an IEEE 802-2024 8.4 Administrator CID,
  an ELI-48 plus two octets (IEEE 1588-2019 7.5.2.2.2.2).

```rust
use anyway_conformance::{DepartureSet, Product, Setting, Source, Spec, resolve};

let spec = Spec::parse("strict,ptp.serve-hold=on").unwrap();
let setting = Setting::from_spec(Source::CommandLine, &spec);
let resolved = resolve(&setting, Product::Stream, DepartureSet::EMPTY).unwrap();
println!("{}", resolved.status_line());
```

No I/O, no allocation, no dependencies; `no_std`, and it builds for WASM.
Phase 1 of the design: no product uses it yet.

Licence: AGPL-3.0-or-later (see LICENSE).

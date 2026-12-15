<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
-->

# What is frozen at beta 1

The path: alpha.N now, then `0.1.0-beta.1`, then release candidates, then
1.0. 1.0 requires ST 2110-30, ST 2022-7 and Windows support. None of the
three is built yet.

At beta 1:

| Crate or part | State |
|---|---|
| `paradiso-proto`, `paradiso-dns` | Frozen. A breaking change needs a new version under semver's pre-release rules (before 1.0, a new minor version); there is none between betas without one. |
| `paradiso` (the session API) and `paradiso-audio` | Not frozen at beta 1. They freeze at the 1.0 release candidate. |
| `paradiso-card*` and `paradiso-card-bridge` | Stay alpha, on the sound cards' own track. |
| The command's flags | Intended to be stable from beta 1; not yet promised. |

The low-level modules of `paradiso` are not covered, at any stage.

How the check is made: see "Semver checks" in
[CONTRIBUTING.md](../CONTRIBUTING.md). How releases are made, and when a
release is yanked: [RELEASING.md](RELEASING.md).

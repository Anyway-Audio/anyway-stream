<!--
This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
-->

# Stability

What each stage of the project promises, what is frozen now, and the
rules for the Rust version and for deprecation.

Each rule below is marked as one of:

- **In force**: true today, and checked where this page says so.
- **Proposed**: written down, not yet checked by anything. Proposals are in
  force from 1.0 unless the maintainer rules otherwise.

Where this page says CI checks something, the job is named. Where it does
not, nothing checks it.

## The stages

The path: `0.1.0-alpha.N`, then `0.1.0-beta.N` (betas 1 and 2 are out), then
release candidates, then 1.0. 1.0 requires ST 2110-30, ST 2022-7 and
Windows support. ST 2022-7 is built: `paradiso send` sends on two legs, and
the library receives on two to four legs, tested on loopback only (README,
"Sending on two networks (ST 2022-7)" and "Receiving on two networks (ST
2022-7), library only"). ST 2110-30 does not yet meet every clause, and
Windows support is still in flight.

| Stage | What it promises |
|---|---|
| Alpha | Nothing. Any release may break any API, and each break is marked **Breaking** in the README's change list. |
| Beta | Wire behaviour and the `paradiso` command are what testers can rely on. Two crates are frozen (below). The rest may still change. A change to the command's flags or exit codes is named in the CHANGELOG. |
| 1.0 | The crates named as stable follow semver: a break needs a new major version. The command's flags and exit codes freeze. Which crates are stable is decided before 1.0 and written here. |

"Frozen" before 1.0 means semver's pre-release rules: a breaking change
needs a new minor version (`0.2.0`), and there is none between betas.

## Crate by crate, today

| Crate or part | State today |
|---|---|
| `paradiso-proto` | Frozen since `0.1.0-beta.1`: additions only. **Checked**: the CI job "Semver (blocking for paradiso-proto and paradiso-dns from beta)" fails on a breaking change once the crate's version and its baseline on crates.io are both beta or later (`scripts/semver-report.sh`). |
| `paradiso-dns` | Frozen, as `paradiso-proto`. |
| `paradiso` (the session API) | Not frozen. It may change until the 1.0 release candidate. The semver job reports its breaks and does not fail on them. |
| `paradiso-audio` | Not frozen, as `paradiso`. |
| `paradiso-cli` (the `paradiso` command) | See "The command" below. |
| `paradiso-card`, `paradiso-card-layout`, `paradiso-card-bridge`, and the PipeWire card | Alpha, on the sound cards' own track. They change on their own schedule. The version number of `paradiso-card-bridge` is the workspace's, and does not make it beta. |
| `paradiso-bench` | Not published, not covered. |
| Windows | Planned, not yet supported. CI builds, lints and tests the workspace there. Its tests pass on one real Windows 11 machine, on loopback only (2026-12-16); nothing has run there on a real network. |

Not covered at any stage:

- The low-level modules of `paradiso`.
- The features `test-hooks` and `test-support`.
- The text the command prints. It may change in any release.

Both frozen crates carry `#![deny(missing_docs)]`, and the CHANGELOG
records that 20 of their public types are `#[non_exhaustive]`, so that
variants and fields can be added without a break. A new variant or field is an addition, not a break.

## The command

The owner's ruling of 2026-12-16: the flags and exit codes of the
`paradiso` command may change during beta. Each such change is named in the
CHANGELOG, in the release that makes it. They freeze at 1.0.

[COMMAND.md](COMMAND.md) lists every flag and exit code as the code has
them today. Nothing in CI compares that page with the program, so it can
fall behind: when the two differ, the program is right.

## The sound cards

The macOS Core Audio card and the Linux PipeWire card stay alpha on their
own track until the owner says otherwise. Their crates may break their API
in any release. Beta for the library and the command does not make them
beta. A Windows sound card, when it exists, joins this track.

## Minimum supported Rust version (proposed)

Proposed; in force from 1.0 unless the maintainer rules otherwise.

What is in force today, from the manifests and CI:

| Crate | `rust-version` | Where |
|---|---|---|
| Every crate of the workspace except `paradiso-dns` | 1.88 | `[workspace.package]` in `Cargo.toml` |
| `paradiso-dns` | 1.85 | its own `Cargo.toml`, so that crates held to 1.85 can use it |
| `paradiso-card-layout`, `paradiso-card` | none declared | `macos-driver/` is a workspace of its own |

Checked: the CI jobs "MSRV, Linux (1.88; paradiso-dns 1.85)" and "MSRV,
macOS (1.88, with the Mac card)" build the workspace on 1.88 and
`paradiso-dns` on 1.85, both required checks. Nothing checks that the
CHANGELOG records a raise.

The proposal:

1. A raise of any crate's MSRV is a minor release, never a patch release.
2. A raise is named in the CHANGELOG, under "Changes".
3. The MSRV is no newer than the stable Rust that was current six months
   before the release.
4. A raise moves `rust-version` and the toolchain in the CI jobs above in
   the same pull request.

Today's values against rule 3 are not checked here: the releases of
1.85 and 1.88 are dated in Rust's own release notes, not in this
repository.

## Deprecation (proposed)

Proposed; in force from 1.0 unless the maintainer rules otherwise. Before
1.0 nothing is promised: an alpha or beta item may go without notice, and
a frozen crate removes nothing at all.

1. An item to be removed is marked `#[deprecated(since = "...", note =
   "...")]`, and the note names its replacement.
2. It stays for at least one minor release.
3. It is removed only in a major release.
4. The CHANGELOG names it when it is deprecated and when it is removed.
5. Deprecating is not a break; `cargo semver-checks` does not report it.

Nothing checks rules 1 to 4 today. CI's `cargo clippy -- -D warnings`
fails on the project's own use of a deprecated item, which keeps the
crates off their own deprecated names.

## What these rules need in the code (not done)

- 1.0 names which crates are stable. The proposal is `paradiso-proto`,
  `paradiso-dns`, `paradiso` and `paradiso-audio`, and the command's flags
  and exit codes. For `paradiso` and `paradiso-audio` that needs
  `#![deny(missing_docs)]` (neither has it today) and a decision on
  `#[non_exhaustive]` for their public types.
- A job that fails on a missing MSRV note or on an MSRV newer than the
  six-month rule does not exist.
- The semver job blocks only for two crates; for the others it must be
  made blocking at 1.0.

How releases are made, and when one is yanked: [RELEASING.md](RELEASING.md).
How the semver check is run: "Semver checks" in
[CONTRIBUTING.md](../CONTRIBUTING.md).

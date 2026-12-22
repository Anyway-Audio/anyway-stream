<!--
SPDX-License-Identifier: AGPL-3.0-or-later
Copyright (C) 2026 Chase Fiore
-->

# Stability

What each stage of the project promises, what is frozen now, and the
rules for the Rust version and for deprecation.

Each rule below is marked as one of:

- **In force**: true today, and checked where this page says so.
- **Proposed**: written down, not yet ruled. It stays a proposal until the
  maintainer rules.

Where this page says CI checks something, the job is named. Where it does
not, nothing checks it.

## The stages

The path: `0.1.0-alpha.N`, then `0.1.0-beta.N` (betas 1 to 4 are out), then
release candidates, then 1.0. 1.0 requires ST 2110-30, ST 2022-7 and
Windows support. ST 2022-7 is built: `anyway send` sends on two legs, and
the library and `anyway receive` receive on two to four legs, tested on loopback only ([st2022-7.md](st2022-7.md)). ST 2110-30 is built, levels A to CX, against
hardware at Level A only; [st2110-30.md](st2110-30.md) says what is met
and what is not. Windows support is still in flight.

| Stage | What it promises |
|---|---|
| Alpha | Nothing. Any release may break any API, and each break is marked **Breaking** in the change list (now at the end of the CHANGELOG). |
| Beta | Wire behaviour and the `anyway` command are what testers can rely on. Two crates are frozen (below). The rest may still change. A change to the command's flags or exit codes is named in the CHANGELOG. |
| 1.0 | The crates named as stable follow semver: a break needs a new major version. The command's flags and exit codes freeze (at the 1.0 release candidate). The stable crates are `anyway-stream-proto`, `anyway-dns`, `anyway-stream` and `anyway-stream-audio` (ruled 2026-12-17, D18). |

"Frozen" before 1.0 means semver's pre-release rules: a breaking change
needs a new minor version (`0.2.0`), and there is none between betas.

## Crate by crate, today

| Crate or part | State today |
|---|---|
| `anyway-stream-proto` | Frozen since `0.1.0-beta.1`: additions only. **Checked**: the CI job "Semver (blocking for anyway-stream-proto and anyway-dns from beta)" fails on a breaking change once the crate's version and its baseline on crates.io are both beta or later (`scripts/semver-report.sh`). |
| `anyway-dns` | Frozen, as `anyway-stream-proto`. |
| `anyway-stream` (the session API) | Not frozen. It may change until the 1.0 release candidate. The semver job reports its breaks and does not fail on them. |
| `anyway-link-core` | Not frozen, new, and not published from here: it moves to Anyway Base first. Two ends of a link need the same message version. |
| `anyway-stream-audio` | Not frozen, as `anyway-stream`. |
| `anyway-cli` (the `anyway` command) | See "The command" below. |
| `anyway-card`, `anyway-card-layout`, `anyway-card-bridge`, and the PipeWire card | Alpha, on the sound cards' own track. They change on their own schedule. The version number of `anyway-card-bridge` is the workspace's, and does not make it beta. |
| `anyway-bench` | Not published, not covered. |
| Windows | Planned, not yet supported. CI builds, lints and tests the workspace there. Its tests pass on one real Windows 11 machine, on loopback only (2026-12-16); nothing has run there on a real network. |

Not covered at any stage:

- The low-level modules of `anyway-stream`.
- The features `test-hooks` and `test-support`.
- The text the command prints. It may change in any release.

`anyway-stream-proto` and `anyway-dns` continue `paradiso-proto` and
`paradiso-dns`: the frozen API carries over, and the rename changed only
the crate names and the values the CHANGELOG lists under "Changed". While
the new names have no release on crates.io, the semver job compares each
against the old crate renamed (`scripts/semver-report.sh`); that check
blocks for `anyway-dns` and only reports for `anyway-stream-proto`, whose
check can show false breaks from renamed siblings. The by-hand rustdoc JSON
comparison of design 3.2 step 2 is still to do before the first release.

Both frozen crates carry `#![deny(missing_docs)]`, and the CHANGELOG
records that 20 of their public types are `#[non_exhaustive]`, so that
variants and fields can be added without a break. A new variant or field is an addition, not a break.

## The command

The owner's ruling of 2026-12-16: the flags and exit codes of the
`anyway` command may change during beta. Each such change is named in the
CHANGELOG, in the release that makes it. They freeze at the 1.0 release
candidate (the ruling of 2026-12-17: they did not freeze at beta 1).

[COMMAND.md](COMMAND.md) lists every flag and exit code as the code has
them today. Nothing in CI compares that page with the program, so it can
fall behind: when the two differ, the program is right.

## The sound cards

The macOS Core Audio card and the Linux PipeWire card stay alpha on their
own track until the owner says otherwise. Their crates may break their API
in any release. Beta for the library and the command does not make them
beta. A Windows sound card, when it exists, joins this track.

## Minimum supported Rust version

In force (ruled 2026-12-17, D19).

What is declared, from the manifests and CI:

| Crate | `rust-version` | Where |
|---|---|---|
| Every crate of the workspace except `anyway-dns` | 1.95 | `[workspace.package]` in `Cargo.toml` |
| `anyway-dns` | 1.95 | its own `Cargo.toml` |
| `anyway-card-layout`, `anyway-card` | none declared | `macos-driver/` is a workspace of its own |

The rules:

1. The MSRV is no newer than the stable Rust that was current six months
   before the release that sets it.
2. A raise of any crate's MSRV is a minor release, never a patch release.
3. A raise is named in the CHANGELOG, under "Changes".
4. A raise moves `rust-version` and the toolchain in the CI jobs below in
   the same pull request.

Checked: the CI jobs "MSRV, Linux" (a required check) and "MSRV, macOS
(with the Mac card)", whose names carry no version, build the workspace and
`anyway-dns` on 1.95, with Cargo.lock first re-resolved to the newest
versions that support 1.95. The Linux job's step "The
Rust-version policy" (`scripts/check-msrv.sh`) fails if a manifest's
`rust-version` and the toolchain in either MSRV job of `ci.yml` differ
(rule 4), or if the
version's compiler was built less than 183 days ago (rule 1, with the
compiler's commit date as the date). Nothing checks rules 2 and 3.
Today: 1.95's compiler was built 2026-04-14 (`rustc -V -v`), outside
six months.

## Deprecation

In force from 1.0 (ruled 2026-12-17, D19). Before 1.0 nothing is promised:
an alpha or beta item may go without notice, and a frozen crate removes
nothing at all.

1. An item to be removed is marked `#[deprecated(since = "...", note =
   "...")]`, and the note names its replacement.
2. It stays for at least one minor release.
3. It is removed only in a major release.
4. The CHANGELOG names it when it is deprecated and when it is removed.
5. Deprecating is not a break; `cargo semver-checks` does not report it.

Checked: `scripts/check-deprecations.sh` (in the CI job "Privacy scan and
licence notices") fails on a `#[deprecated]` with no `since`, no `note`,
or a note with no backticked replacement (rule 1). Nothing checks rules 2 to 4
today. CI's `cargo clippy -- -D warnings` fails on the project's own use
of a deprecated item, which keeps the crates off their own deprecated
names. No item is deprecated today.

## What these rules need in the code (not done)

- The stable crates are ruled (D18). `anyway-stream` and `anyway-stream-audio` now
  carry `#![deny(missing_docs)]` and `#[non_exhaustive]` on the public
  types that will grow (CHANGELOG, "Unreleased"); what is left is the
  release-candidate freeze itself.
- A job that fails on a raise of the MSRV with no CHANGELOG note does not
  exist; the six-month rule is checked (`scripts/check-msrv.sh`).
- The semver job blocks only for two crates. Ruled, a planned step: when
  the release candidate is cut, `SEMVER_BLOCKING` becomes all four stable
  crates (`anyway-stream-proto anyway-dns anyway-stream anyway-stream-audio`; see
  `scripts/semver-report.sh`) and the job becomes a required check. Neither
  is done yet.

How releases are made, and when one is yanked: [RELEASING.md](RELEASING.md).
How the semver check is run: "Semver checks" in
[CONTRIBUTING.md](../CONTRIBUTING.md).

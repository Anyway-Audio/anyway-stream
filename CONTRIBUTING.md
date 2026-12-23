# Contributing

Contributions are welcome: bug reports, fixes, tests against real hardware,
and new features.

For now, though, **outside code contributions (fixes, features) are on
hold** until the CLA is final: it is a draft, pending legal review. Issues,
discussions, bug reports and test results are welcome now. The rest of this
file describes how code contributions will work.

## Licence of contributions

This project is licensed under the GNU Affero General Public License,
version 3 or later (AGPL-3.0-or-later; [LICENSE](LICENSE)), from the next
release on. Releases already published keep their licence (MPL-2.0 from
`0.1.0-alpha.3` to `0.1.0-beta.2`), and so does the source on main before
the relicensing commit; see [docs/licensing.md](docs/licensing.md).

Two things go with every contribution:

1. **The Contributor Licence Agreement ([CLA.md](CLA.md)), once.** It lets
   the maintainer offer your contribution under the AGPL and, for the
   commercial licences ([COMMERCIAL.md](COMMERCIAL.md)), under other terms
   too, and it carries a patent licence. You keep the copyright in your
   work. To sign it, add a line to [CLA-SIGNATURES](CLA-SIGNATURES) in a
   commit of your first pull request, a commit you author yourself: your
   GitHub login, the CLA version (it is at the top of CLA.md) and the date,
   e.g. `octocat 0.2 2027-01-15`. You sign the text of that version as
   published on the main branch, identified by the SHA-256 that
   CLA-SIGNATURES records for it, not any text a pull request proposes.
   Author your commits with an email address linked to your GitHub account
   (the `users.noreply.github.com` address will do).

   CI's "CLA signatures" job is a reminder and a record, not proof of
   identity. A pull request opened by the maintainer or by Dependabot is
   exempt; in any other, it fails unless whoever opened it and the author
   of every commit are in CLA-SIGNATURES. GitHub names a commit's author
   from its email address, which anyone can set, so a maintainer confirms
   that a login added to CLA-SIGNATURES is that person's own, in a commit
   they authored, before merging.
2. **A `Signed-off-by` line on every commit** (the DCO, next section).

Every source file starts with the licence header, in the file's comment
style:

    SPDX-License-Identifier: AGPL-3.0-or-later
    Copyright (C) 2026 Chase Fiore

New files need it too (`scripts/check-licence-notice.sh` checks the first
ten lines). In a file you create, you may name yourself as the copyright
holder on the `Copyright` line, or add a line of your own beside it.

## Sign your commits off

Each commit must carry a `Signed-off-by` line (`git commit -s`). With it you
certify the Developer Certificate of Origin, version 1.1
(https://developercertificate.org/): that you wrote the change or otherwise
have the right to submit it under this project's licence. The DCO and the
CLA work together: the sign-off says where each change came from; the CLA
says what the project may do with it.

## Sources

Do not copy code from other AES67, RAVENNA or Dante implementations, and do
not paste text from the standards. Describe behaviour in your own words and
say where you learned it.

## Security

Report a vulnerability privately, as [SECURITY.md](SECURITY.md) says, not
in a public issue or pull request.

## No private network detail

Nothing tracked may hold your network's addresses, host names, MAC
addresses or PTP clock identities, your home folder's path or a mail
address. In examples and tests use the documentation ranges
(192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24, 2001:db8::/32), the
protocol's own multicast groups, `example.com` names, and obviously
synthetic MACs and clock identities (`00-11-22-33-44-55`,
`02-00-00-FF-FE-00-00-01`). `scripts/privacy-scan.sh` (Python 3.11 or
later) checks the tracked files and every packaged crate, in CI too, and
fails on a file it cannot read. What it finds that is not private goes in
`scripts/privacy-allowlist.txt` with its exact count and a reason; a new
occurrence then fails until the count is raised.

## Changes to the shared crates

`anyway-stream-proto` (the wire formats), `anyway-dns` (multicast DNS)
and `anyway-ptp-servo` (the clock servos) are not in this repository:
they are in [Anyway Base](https://github.com/Anyway-Audio/anyway-base), which
Anyway Control, Anyway Route and Anyway Clock use too. A change to one
of them is a pull request there. This repository takes them from
crates.io by an ordinary requirement (never `=`), so a release there
needs no release here.

When a change here needs a change there that is not released yet, the
pull request here may point at a commit of Anyway Base's main for as
long as that takes (`[patch.crates-io]` with `git` and `rev`, and that
repository named in `deny.toml`'s `allow-git`). No release is made while
such a patch is in the manifest: release Anyway Base first, remove the
patch, then release here. `scripts/check-downstream.sh` in Anyway Base
builds a checkout of this repository against a working copy of it.

## Minimum supported Rust version

Each published crate builds on the `rust-version` its manifest declares:
1.95 for the workspace (`[workspace.package]` in `Cargo.toml`). The
`macos-driver/` crates declare none.

The policy:

1. The MSRV is no newer than the stable Rust that was current six months
   before the release that sets it.
2. A raise of any crate's MSRV is a minor release, never a patch release.
3. A raise is named in the CHANGELOG, under "Changes".
4. A raise moves `rust-version` and the toolchain in the CI jobs "MSRV,
   Linux" (ci.yml) and "MSRV, macOS" (msrv-macos.yml) in the same pull
   request.

Checked: the Linux MSRV job builds the workspace on 1.95
(a required check), the macOS MSRV job builds the
workspace on 1.95 on every push to `main` and nightly (not on pull
requests, to spare GitHub's scarce macOS runners), and the Linux job's step "The Rust-version
policy" runs `scripts/check-msrv.sh`, which fails if the manifests and
`ci.yml` (the Linux job) and `msrv-macos.yml` (for the workspace) name
different versions, or if a version's compiler was built
less than 183 days ago (the compiler's commit date, a few days before its
release). Not checked: rules 2 and 3, which are for review.
[docs/stability.md](docs/stability.md) says the same under "Minimum
supported Rust version".

## Deprecation

From 1.0, for the crates named stable (ruled 2026-12-17, D18:
`anyway-stream-proto`, `anyway-dns`, `anyway-stream` and `anyway-stream-audio`, and the
command's flags and exit codes):

1. An item to be removed is marked `#[deprecated(since = "...", note =
   "...")]`, and the note names its replacement in backticks (``use
   `new_name` ``).
2. It stays for at least one minor release.
3. It is removed only in a major release.
4. The CHANGELOG names it when it is deprecated and when it is removed.
5. Deprecating is not a break: `cargo semver-checks` does not report it.
   Removing it is, and the semver job reports that.

A command flag is deprecated the same way: it keeps working, and prints a
warning that names its replacement, for at least one minor release.

Before 1.0 nothing is promised: an alpha or beta item may go without
notice, and each break is marked "Breaking" (see
[docs/migrating-to-1.0.md](docs/migrating-to-1.0.md)). The alpha sound-card
crates keep that freedom after 1.0.

Checked: `scripts/check-deprecations.sh` (CI job "Privacy scan and licence
notices") fails on a `#[deprecated]` with no `since`, no `note`, or a note
that names no replacement (rule 1); the semver job reports a removal
(rule 3). Not checked: rules 2 and 4, and the command's flag warnings;
they are for review. Today the code has no `#[deprecated]` item, so
nothing has yet been deprecated under this policy. CI's `cargo clippy -D
warnings` fails on the project's own use of a deprecated item.
[docs/stability.md](docs/stability.md) says the same under "Deprecation".

## Semver checks

`scripts/semver-report.sh` runs `cargo semver-checks` on each published
library crate against its latest version on crates.io. The two crates
whose API froze at beta 1, `anyway-stream-proto` and `anyway-dns`, are in
Anyway Base's repository (https://github.com/Anyway-Audio/anyway-base), where
the CI job "Semver" blocks a breaking change to them. For the crates
here, any release may break the API until the release candidates: a break found is a warning in the
run's summary and must be marked "Breaking" in CHANGELOG.md. A
check that could not run fails the job.

The run's summary has one row per crate: its version in the tree, its
baseline (the latest version on crates.io, so the last beta until a
release candidate is published) and the result. The crates that block are
those in `SEMVER_BLOCKING` (default: none). For the
release candidates and after 1.0.0, set it to the crates named stable
here (ruled 2026-12-17, D18: `anyway-stream anyway-stream-audio`), so that a break in any of them fails the job; the job is
then made a required check. Until that is done a break in `anyway-stream` or
`anyway-stream-audio` is reported, not blocked, and is listed in
[docs/migrating-to-1.0.md](docs/migrating-to-1.0.md).

## Severity of defects

Every defect that is reported or found is rated S1, S2 or S3
([docs/SEVERITY.md](docs/SEVERITY.md) has the full text, the triage steps
and what each level blocks):

- **S1**: loses audio silently, harms the network (serves a clock or joins
  a group it should not), or reports wrong counts. Always blocks a
  release.
- **S2**: fails loudly, or needs a restart to recover. Blocks a release
  unless waived in writing, with the reason.
- **S3**: the rest. Never blocks.

A defect that fits two levels takes the higher. The maintainer rates a
report, says the level and the reason in one line, and changes it only in
the open. The bug-report form asks for your own view of the level; it is a
hint, not the rating. A security hole goes through [SECURITY.md](SECURITY.md)
and counts as S1. The labels `S1`, `S2` and `S3` on the tracker are the
rating's form. The S1 wording was confirmed on 2026-12-17.

How releases are made: [docs/RELEASING.md](docs/RELEASING.md).
What each stage promises, and the Rust-version and deprecation rules: [docs/stability.md](docs/stability.md).

## Before you open a pull request

    cargo fmt --check -p anyway-stream -p anyway-stream-audio -p anyway-cli -p anyway-card-bridge -p anyway-bench
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

On Linux, also with the PipeWire sound card (it needs `pipewire-devel` and
`clang-devel`, or your distribution's names for them):

    cargo clippy --workspace --all-targets --features anyway-cli/pipewire -- -D warnings
    cargo test --workspace --features anyway-cli/pipewire

On macOS, also the sound card's own workspace:

    cd macos-driver
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

The lints and tests behind the test hooks, as the Linux job runs them:

    cargo clippy -p anyway-stream --all-targets --features test-hooks -- -D warnings
    cargo clippy -p anyway-stream-audio --all-targets --features test-hooks -- -D warnings
    cargo clippy -p anyway-bench --all-targets --features test-hooks -- -D warnings
    ANYWAY_STREAM_TEST_INTERFACE=127.0.0.1 cargo test -p anyway-stream-audio --features test-hooks --test restart --test no_alloc
    ANYWAY_STREAM_TEST_INTERFACE=127.0.0.1 cargo test -p anyway-stream --features test-hooks --test interface_away

Then PTP and multicast DNS between processes, on loopback only (high
ports, groups of the tests' own, multicast time to live 0), about three
minutes: the commands of the Linux job's step "PTP between two processes,
on loopback" in `.github/workflows/ci.yml`, with `ANYWAY_STREAM_PTP_TESTS=1` and
`ANYWAY_STREAM_MDNS_TESTS=1` set so that they fail, not skip, where loopback
multicast does not work. (`anyway-dns`, `anyway-stream-proto` and
`anyway-ptp-servo`, and their builds with no standard library, are
checked in Anyway Base's repository.)

The docs, with warnings as errors:

    RUSTDOCFLAGS="-D warnings" cargo doc -p anyway-stream --no-deps

The release checks, each a job of its own in CI (the privacy scan needs
Python 3.11 or later as `python3`):

    scripts/test-privacy-scan.sh     # the scan's own tests
    scripts/privacy-scan.sh          # tracked files and packaged crates
    scripts/check-licence-notice.sh  # the licence header in every source file
    scripts/check-doc-links.py       # links between the documents lead to files
    scripts/check-packages.sh        # LICENSE and README.md in every packaged crate
    scripts/check-deprecations.sh    # every #[deprecated] has since and a note naming its replacement
    scripts/check-msrv.sh            # rust-version, the CI jobs and the six-month rule
    cargo +1.95 check --workspace --all-targets --all-features      # MSRV (on a Mac, without --all-features)
    cargo deny check                 # advisories, licences, bans, sources
    cargo deny --manifest-path macos-driver/Cargo.toml check --config deny.toml
    scripts/semver-report.sh         # breaking changes against crates.io (a report)

The MSRV is `rust-version` in the workspace's `Cargo.toml` (1.95); `rustup toolchain install 1.95` first.
CI installs `cargo-deny` and `cargo-semver-checks` at pinned versions;
the same versions locally:

    cargo install --locked cargo-deny@0.22.3 cargo-semver-checks@0.52.0

A new dependency must be under a licence in `deny.toml`'s list, each one
that may be combined with AGPL-3.0-or-later code; a new licence is added
there only after it is read, and never GPL-2.0-only, nor one that bars
combination with the GPL family.

The tests that send multicast run on the loopback interface; to run them on
a real one, set `ANYWAY_STREAM_TEST_INTERFACE` to its IPv4 address (see
[docs/hardware-testing.md](docs/hardware-testing.md)).

A pull request runs all of these on both systems (`.github/workflows/ci.yml`),
and checks that each of its commits is signed off. A third job, "Windows",
builds and lints the library and the command for Windows and runs the
workspace's tests there, the loopback `test-hooks` tests included; it is not
yet a required check (Windows support is in flight: #25). On Linux, without a Windows machine, the same
lints can be had with `rustup target add x86_64-pc-windows-msvc` and

    cargo clippy --target x86_64-pc-windows-msvc -p anyway-stream -p anyway-stream-audio -p anyway-card-bridge -p anyway-cli -p anyway-bench --all-targets -- -D warnings

which type-checks without linking.

# Releasing

How the crates are published, in what order, and what is checked first.
Each release has an issue that records the commands run and their output.

Steps marked **TO CONFIRM** are not established by anything in this
repository; they are listed together at the end, and nobody should treat
them as the rule until the maintainer has confirmed them. What the
version numbers promise: [stability.md](stability.md). Defect levels
that block a release: [SEVERITY.md](SEVERITY.md).

The crates.io token is never pasted into a terminal log or chat.

## The order of a release

1. Decide the version of each crate that changes, and the tag names below.
2. Bump versions and pins (next section), update `Cargo.lock` files, move
   the CHANGELOG's "Unreleased" entries under the new version, update the
   README's "Status" and `docs/STATUS.md`. (Until 2026-12-19 the README
   also held a long change list; it is now "The long form, release by
   release" at the end of CHANGELOG.md.) All in one pull request
   (the beta 1 release was one: "Prepare 0.1.0-beta.1", merged as #52).
3. The dry run of the release, before anything is tagged: a run of the
   workflow "Release" (`release.yml`) on the head of that pull request,
   started by hand (Actions, "Release", "Run workflow", the pull
   request's branch), or by the pull request itself when it changes one
   of the files named under "Binaries". Look at that run, not at the
   pull request's other checks: every job of it must be green, "Version
   and tag", each "Build ...", "SHA256SUMS" and each "install.sh on
   ..."; only "GitHub release" is skipped, as a dry run makes none. A
   tag cannot be moved, and the release page and the attestations are
   made by the last job, so a run that fails after the tag leaves a
   version that can never be released: 0.1.0-beta.8 is one (2026-12-22,
   its installer test failed on macOS; this step was left out).
4. Merge it with every required check green (see "Branch and tags").
   If the merge commit's tree is not the tree the dry run built, run it
   again on `main`.
5. On the merge commit: the checks of "Before publishing", and the
   hardware checks.
6. Publish in dependency order (see "Publish order").
7. Tag, signed (see "Tags"), and push the tag. The push runs
   `.github/workflows/release.yml`, which builds the `anyway` binaries and
   creates the tag's GitHub release with them (see "Binaries"). Check that
   its run is green.
8. Verify from crates.io (see "After publishing"), and make the crates'
   checksum file (see "Checksums").
9. Write the release note on the release page the workflow made: what
   changed, the hardware checks run, and the hardware checks not run.
   Paste the crates' checksum lines into the note (a release is immutable
   once published, so nothing can be attached to it afterwards).

## Branch and tags

Read from the repository's rulesets on 2026-12-16
(`env -u GH_TOKEN gh api repos/Anyway-Audio/anyway-stream/rulesets`):

- `main` has no force-push and no deletion, and has no bypass actors.
- `main` takes changes only by pull request. The ruleset requires zero
  approving reviews, so the pull request is the gate, not a reviewer.
- These status checks must pass: "Linux (with the PipeWire card)", "macOS
  (with the sound card)", "Commits are signed off", "Privacy scan and
  licence notices", "Dependency audit (cargo-deny)", "MSRV, Linux" (no
  version in the name, so a raise leaves the ruleset as it is), "Semver
  (blocking for anyway-stream-proto and anyway-dns from beta)" and
  "Windows". "MSRV, macOS
  (with the Mac card)" runs on pushes to `main` and nightly
  (`msrv-macos.yml`), not on pull requests, so it is not required.
- Tags matching `v*` and `*-v*` cannot be moved or deleted (see "Tags").

So a release commit is a commit of `main`, reached by a pull request with
those checks green. A release is never made from a branch or a local
commit that `main` does not hold.

## The crates and their version lines

None of the `anyway-*` names was on crates.io before beta 3 (all eight returned 404 on
2026-12-17). Their first publish was a new publish, not a re-publish of
the old versions, so every crate whose content differs from its old
published version took a new number. (`anyway-stream` was created on crates.io on
2026-12-18 and has been published since; `anyway-card` is there too. The
other names were not looked up when this was changed.) "Old" is the latest of the old name
on crates.io; "To publish first" is what the manifests say and what B4
uploads.

| New crate | Where | Version line | Old name, latest on crates.io | To publish first |
|---|---|---|---|---|
| `anyway-dns` | moved to Anyway Base on 2026-12-22 (was `crates/anyway-dns`) | was its own (`version` in its Cargo.toml) | `paradiso-dns` 0.1.0-beta.1 | 0.1.0-beta.2 (differs: Windows driver work) |
| `anyway-stream-proto` | moved to Anyway Base on 2026-12-22 (was `crates/anyway-stream-proto`) | was its own | `paradiso-proto` 0.1.0-beta.2 | 0.1.0-beta.3 (differs: additions, licence) |
| `anyway-stream` | `crates/anyway-stream` | the workspace's (`[workspace.package] version`) | `paradiso` 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-stream-audio` | `crates/anyway-stream-audio` | the workspace's | `paradiso-audio` 0.1.0-beta.2 | 0.1.0-beta.3 |
| `anyway-card-layout` | `macos-driver/layout` | its own (macos-driver/ is a workspace of its own) | `paradiso-card-layout` 0.1.0-alpha.4 | 0.1.0-alpha.5 (differs: rename, layout version 2, licence) |
| `anyway-card` | `macos-driver/card` | its own; it is not kept equal to the workspace's (the sound cards stay alpha on their own track) | `paradiso-card` 0.1.0-alpha.5 | 0.1.0-alpha.6 (differs: rename, licence) |
| `anyway-card-bridge` | `crates/anyway-card-bridge` | the workspace's | `paradiso-card-bridge` 0.1.0-beta.2 | 0.1.0-beta.3 (the sound cards stay alpha whatever this number says) |
| `anyway-cli` (the `anyway` command) | `tools/anyway-cli` | the workspace's | `paradiso-cli` 0.1.0-beta.2 | 0.1.0-beta.3 |

The table is the first publish, beta 3 (2026-12-18), which is on
crates.io. Since then the numbers are: `anyway-stream`, `anyway-stream-audio`,
`anyway-stream-proto`, `anyway-card-bridge` and `anyway-cli` at 0.1.0-beta.7
(beta 4: proto's `Debug` output changed; beta 5, 6 and 7: proto additions);
`anyway-ptp-servo` at 0.1.0-beta.7 (0.1.0-beta.6 published by hand before
it, with its trusted publisher set; on the workspace's line);
`anyway-dns` at 0.1.0-beta.4 (beta 6: iOS interface flags; beta 7: its
dependencies and MSRV only),
`anyway-card-layout` 0.1.0-alpha.5 and `anyway-card` 0.1.0-alpha.6.
0.1.0-beta.9 is the first release without the three shared crates:
`anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge` and
`anyway-cli` only.

**Since 2026-12-22 `anyway-dns`, `anyway-stream-proto` and
`anyway-ptp-servo` are released from Anyway Base**
(https://github.com/Anyway-Audio/anyway-base, its RELEASING.md), on one version
line of their own, starting at 0.1.0-beta.8. They are not published from
this repository any more, and their trusted publishers on crates.io name
that repository. The crates here require them by an ordinary requirement
(`"0.1.0-beta.10"`: that version or any later 0.1), never `=`, so a
release of Anyway Base needs no release and no pin change here;
`Cargo.lock` takes a newer one when `cargo update` or Dependabot moves
it. A release here needs every Anyway Base version it requires to be on
crates.io first, and no `[patch]` in any manifest.

The two Mac crates also differ from the old ones (rename, layout version 2,
licence), so they take the next alpha numbers, as the project manager ruled.

Not published (`publish = false`): `anyway-bench`, `anyway-wincapture`,
`anyway-card-plugin`, `anyway-card-tool`.

## Publish order

Each crate is published after every crate it depends on, read from the
Cargo.toml files:

1. `anyway-stream`: on Anyway Base's `anyway-stream-proto`, `anyway-dns`,
   `anyway-ptp-servo`, `anyway-conformance` and `anyway-link-core`, which
   are on crates.io already (see above).
2. `anyway-stream-audio`: on `anyway-stream`.
3. `anyway-card-layout`: on none (from macos-driver/).
4. `anyway-card`: on `anyway-card-layout` (from macos-driver/).
5. `anyway-card-bridge`: on `anyway-stream`, and on `anyway-card` on macOS.
6. `anyway-cli`: on `anyway-stream`, `anyway-stream-audio`, `anyway-card-bridge`,
   and on `anyway-card` on macOS.

A crate of Anyway Base that a crate here requires (as `anyway-stream`
does `anyway-conformance`, and `anyway-link-core` for `anyway link`) is
no step here: it is published from Anyway Base, and its version must be
on crates.io before step 1.

Steps 3 and 4 depend on nothing in 1 and 2 and may go first, but must be
on crates.io before 5. A crate whose version did not change is skipped:
its pin already names a published version. Cargo resolves every
dependency, the macOS-only ones included, when it packages a crate on
Linux, so the bridge and the command cannot be packaged until the
`anyway-card` they pin is on crates.io. The macos-driver
crates (`anyway-card-layout`, `anyway-card`) are published from a Mac, and
steps 5 and 6 are best run there too; 0.1.0-alpha.3 published the Mac crates
from Linux with `--no-verify`.

## The `=` pins

The project's crates require each other at exact versions
(`version = "=0.1.0-alpha.4"` beside `path = ...`): an alpha may break
its API in any release, and a user who builds the command should get the
exact set that was tested together. Cargo refuses a build whose path
dependency's version does not match its pin, so a pin left behind by a
version bump fails at once.

A version bump moves:

- the workspace's line: `[workspace.package] version` in `Cargo.toml`,
  and every pin on `anyway-stream`, `anyway-stream-audio` and `anyway-card-bridge`
  (in `crates/anyway-stream-audio`, `crates/anyway-card-bridge`,
  `tools/anyway-cli`, `tools/anyway-bench`);
- `anyway-card`'s version in `macos-driver/card/Cargo.toml`, kept equal
  to the workspace's, and its pins (in `crates/anyway-card-bridge`,
  `tools/anyway-cli`, `macos-driver/tool`);
- an own line (`anyway-card-layout`): its own `version`, and its pins
  (in `macos-driver/card` and `macos-driver/plugin`);
- `Cargo.lock` and `macos-driver/Cargo.lock` (`cargo update -w`, and in
  macos-driver/ `cargo update -w`).

`git grep -n 'version = "=' -- '*Cargo.toml'` lists every pin. The crates
of Anyway Base are not pinned (see "Since 2026-12-22" above).

## Before publishing

On the release commit, on `main` with CI green:

1. The CHANGELOG's "Unreleased" entries cover every pull request merged
   since the last tag that touches a published crate, each break marked
   "Breaking", and are moved under the new version; `docs/STATUS.md` is
   true on the commit.
2. The privacy scan, with the private deny-list:

       ANYWAY_STREAM_PRIVACY_DENYLIST=/path/outside/the/repository scripts/privacy-scan.sh

   It scans the tracked files and the files of every crate
   `cargo package --list` would put in a `.crate`, in both workspaces.
   The deny-list is a file of fixed strings, one per line (the bench's
   addresses, host names, clock identities, user names, serial numbers):
   never committed, never given to CI. CI runs the generic patterns only.
   The generic patterns cannot know a real machine's name (outside the
   .local, .lan, .home and .internal forms), a Wi-Fi network's SSID, a
   device's serial number or a public address: those are found by the
   deny-list only, so each must be on it.
3. The dry run, crate by crate in the order above, each after the one
   before is on crates.io:

       cargo publish --dry-run -p anyway-stream
       cargo publish --dry-run -p anyway-stream-audio
       ...
       cargo publish --dry-run --manifest-path macos-driver/card/Cargo.toml

   Where several crates of one workspace are all unpublished,
   `cargo publish --dry-run --workspace` (or `-p a -p b`) packages them
   together against each other, but not across the two workspaces.
4. The semver report (`cargo semver-checks`, the "Semver report" CI job),
   read: each break it finds is marked "Breaking" in CHANGELOG.md.
5. `cargo deny --locked check` and `cargo deny --manifest-path
   macos-driver/Cargo.toml --config deny.toml --locked check
   -A license-not-encountered` pass (the "Dependency audit" CI job runs
   exactly these).
6. The docs build with warnings as errors, as the CI steps "Docs" and
   "Docs, the card bridge" run it: `RUSTDOCFLAGS="-D warnings" cargo doc
   --no-deps` for each published crate (`anyway-dns` with and without
   `--features std`, `anyway-cli` with `--features pipewire`).
7. The MSRV jobs (the macOS one runs on `main`, not on pull requests) are green on the commit: the workspace and
   `anyway-dns` on 1.95 (see [stability.md](stability.md)).
8. The hardware checks below are run on the release commit, or the
   release note says they were not.

### Hardware checks

CI cannot run these: it has no hardware sender, no second network and no
sleeping machine. The release note lists each as **run** (on what, on
which commit, with the result) or **not run**. A check that was not run is
said so; it is never left out. The checks are those of
[hardware-testing.md](hardware-testing.md), in particular:

- receiving a hardware sender's stream, with the lost and late counts;
- playing a received stream;
- serving PTP when no master is present, and giving the clock back when
  one returns;
- following a hardware grandmaster;
- the machine going to sleep and waking;
- the link going away and coming back, and a sender restarting;
- sending to a hardware receiver;
- each of these on both Linux and macOS.

The bench's details (addresses, host names, device serial numbers) never
go in the release note: the privacy scan applies to it as to any file.

Then `cargo publish -p <crate>` in the order above, by hand, or from CI
(see "Publishing from CI"; not yet set up).

## After publishing

On a machine that has never built the project (a clean account or a
clean container, with no `target/` directory and no `~/.cargo/registry`
from earlier work):

1. `cargo install anyway-cli@<version>` from crates.io builds and
   `anyway --version` prints that version.
2. A scratch project that depends on the published library crates builds.
3. `anyway interfaces` and `anyway --help` run. (Nothing that sends
   or serves is run on a shared network.)

On Linux and on a Mac. The output goes in the release issue. The docs.rs
build of each crate is looked at once it has run: TO CONFIRM (below)
whether that is part of the routine.

## Yanking

By the owner's ruling of 2026-12-14: a published version is yanked only
when it is harmful:

- it has a security fault;
- it corrupts audio or timing for others on the network (an S1 defect of
  [SEVERITY.md](SEVERITY.md) that harms the network);
- it does not build from crates.io.

Never for an API change, and never because a newer version exists: that is
fixed by a new version, and superseded pre-releases stay. A yank is
`cargo yank --version <version> <crate>` and is never followed by
deleting the tag. Each yank gets a line in [CHANGELOG.md](../CHANGELOG.md)
with the reason, and the fixed version is published.

## Tags

One tag per release, on the commit published, pushed to the remote:

- `v<version>` for the workspace's line, e.g. `v0.1.0-alpha.4` (annotated);
- `<crate>-v<version>` for a crate released on its own line, e.g.
  `paradiso-dns-v0.1.0-alpha.2`.

Tags so far (`git tag -l`; `git for-each-ref refs/tags` says which are
annotated): `paradiso-dns-v0.1.0-alpha.1` and `v0.1.0-alpha.4`
(annotated), `paradiso-dns-v0.1.0-alpha.2` (lightweight), then
`paradiso-dns-v0.1.0-alpha.3`, `paradiso-proto-v0.1.0-alpha.4`,
`paradiso-card-v0.1.0-alpha.4` and `v0.1.0-alpha.5` (annotated), then
on 2026-12-16 `v0.1.0-beta.1`, `paradiso-dns-v0.1.0-beta.1`,
`paradiso-proto-v0.1.0-beta.1`, `paradiso-card-v0.1.0-alpha.5` and
`paradiso-card-layout-v0.1.0-alpha.4` (annotated). `v0.1.0-beta.1` points
at the merge commit of the release pull request (#52) on `main`. The releases before
0.1.0-alpha.4 were made before the repository was recreated and have no
tag here. New tags are annotated and signed ("Signing a tag" below).

A pushed tag never moves and is never deleted: crates.io keeps what was
published, and the tag is the record of where it came from. A mistake is
fixed by a new version and a new tag.

What enforces it, read from the repository's rulesets on 2026-12-16
(`gh api repos/Anyway-Audio/anyway-stream/rulesets`): the tag ruleset
"release tags: no move, no deletion" is active, has no bypass actors,
and forbids deletion, update and non-fast-forward of tags matching
`refs/tags/v*` and `refs/tags/*-v*`, so the per-crate tags
(`anyway-dns-v*` and the others; the old `paradiso-dns-v*` tags are protected the same way) are covered as well as the
workspace's.

### Signing a tag

By the owner's ruling D24, every new release tag is signed. SSH signing is
used, not GPG: it needs only an SSH key, and GitHub shows a tag signed by a
key registered on the account as "Verified" (GitHub docs, "About commit
signature verification": signed tags may be signed with GPG, SSH or S/MIME;
SSH verification needs Git 2.34 or later).

The signing key is one the owner creates and registers once; the commands
are in "Owner setup" below. Then, on the release commit of `main`:

    git tag -s v<version> -m "Anyway Stream <version>" <commit>
    git tag -v v<version>        # needs gpg.ssh.allowedSignersFile, below
    git push origin v<version>

`git tag -s` signs with `user.signingkey` in the format of `gpg.format`.
The tagger identity is the git `user.email`, which is the owner's GitHub
no-reply address (no personal address is ever used). Whether GitHub also
requires the tagger email to be one of the account's emails for a tag to
show "Verified" is not stated on the pages read: TO CONFIRM by looking at
the first signed tag on GitHub. Check that it says "Verified" before the
release note is written; a tag that does not is not fixed by moving it (see
above), but by a new version.

Existing tags stay as they are: unsigned, immutable.

## Binaries

`.github/workflows/release.yml` makes the prebuilt `anyway` commands.

- **When:** on a pushed tag `v<version>` (the workspace's line only: the
  per-crate tags `<crate>-v<version>` do not start with `v`). It fails at
  once unless the tag is `v` followed by `[workspace.package] version` of
  `Cargo.toml` on the tagged commit. By hand (Actions, "Release", "Run
  workflow", any branch) it is a **dry run**: the same builds, kept as the
  run's artifacts (`release-<version>` holds everything), and no release.
  The dry run on the release-prep branch before tagging is step 3 of
  "The order of a release". A pull request
  that changes `release.yml`, `scripts/install.sh` or
  `scripts/third-party-notices.py` runs the same dry run by itself.
- **What:** `cargo build --release --locked -p anyway-cli` for
  `x86_64-unknown-linux-gnu` (on Ubuntu 22.04, for glibc 2.35),
  `aarch64-unknown-linux-gnu` (GitHub's Ubuntu 22.04 arm64 runner),
  `aarch64-apple-darwin` (macOS, Apple silicon) and
  `x86_64-pc-windows-msvc` (the C runtime linked in), each on a native
  runner, with the default features (no PipeWire card). Each binary must
  print `anyway <version>` for `--version`. No build cache is used.
- **Archives:** `anyway-<version>-<target>.tar.gz` (`.zip` for Windows),
  each a folder `anyway-<version>-<target>/` holding `anyway`, `LICENSE`,
  `README.md`, `CHANGELOG.md`, `COMMERCIAL.md`, `TRADEMARKS.md` and
  `THIRD-PARTY-NOTICES.txt`. The last is written by
  `scripts/third-party-notices.py --target <target>`: every crate linked
  into the command for that target (normal dependencies of `anyway-cli`,
  without proc-macro crates), its licence expression, and the text of each
  licence file in its package.
- **`SHA256SUMS`:** of the four archives, in the `sha256sum -c` format.
  It is unsigned, like the crates' file; it finds a damaged download, not a
  compromised release page.
- **Build attestation:** the `release` job attests the four archives and
  `SHA256SUMS` (GitHub artifact attestations), from the very files it
  uploads; `scripts/install.sh` checks it where `gh` is signed in
  ([verifying-downloads.md](verifying-downloads.md)). Nothing else can make
  one, so never add or replace a release's file by hand: to fix a release,
  make a new version. Creating the release by hand first still works while
  the repository's *immutable releases* setting is off; with it on, create
  it as a **draft** only, or let the workflow create it.
- **Only the owner may create a `v*` tag: required.** A `v*` tag runs the release workflow
  as it is in the tagged commit, so who can push one can release anything under this
  repository's name, with an attestation that `gh attestation verify` by hand accepts (it does
  not show that a tag is on `main`; `scripts/install.sh` does check that). A tag ruleset
  (target: tags `v*`; rule: restrict creations; bypass: the owner, as repository admin) must
  be active before a release is tagged.
- **Pinned:** the Rust toolchain (`RUST_TOOLCHAIN` in `release.yml`; move
  it in a pull request, whose dry run builds with it), the macOS runner
  (`MAC_BUILD_RUNNER` in `release.yml`: `macos-26-intel` since 2026-12-22, when GitHub
  started hardly any Apple silicon Mac; `macos-26` in that one line goes back to building
  on an Apple silicon one. An Intel Mac of GitHub's
  builds for Apple silicon across, and the command is run by the job "install.sh on ..." on
  an Apple silicon Mac that only tests, `MAC_TEST_RUNNER_FOR_INTEL_BUILD`) and the Linux ones (`ubuntu-22.04`) by image version, the
  actions by commit, the crates by `Cargo.lock`. Each archive's SHA-256 and
  `SHA256SUMS`'s own pass from job to job as job outputs and are compared
  with the files. Not pinned: the tools on GitHub's runner images, and the
  packages `apt` installs for the build.
- **Install check:** `scripts/install.sh` is run (by `/bin/sh`) against
  the run's own files on Linux x86-64, Linux arm64 and macOS, and must
  install a binary that prints the version, and refuse an archive that
  does not match `SHA256SUMS`. The release is only made after it passes.
- **Release:** if the tag has no release yet, the workflow creates it,
  titled with the version, marked a pre-release when the version has a
  pre-release part (`-alpha.N`, `-beta.N`, `-rc.N`), with a short note
  pointing at the CHANGELOG; the maintainer then edits the note (step 9).
  If a release was made by hand first, the files are added to it; a file
  of the same name already there makes the step fail rather than be
  replaced. Only this job has write access (`contents: write`), and no
  secret is used.
- **macOS signing:** not done yet (track G2). The Mac binary carries only
  the linker's ad-hoc signature; the release note and docs/install.md say it
  is not notarized. The workflow has a marked place for `codesign` and
  `notarytool` before the archive is made. A bare executable cannot be
  stapled, so a notarized binary is checked by Gatekeeper online; the
  signed installer package of G2 can be stapled.
- **Windows** binaries are labelled "not supported yet" in the release
  note until Windows is supported ([platforms.md](platforms.md)).

A release that went wrong is not fixed by deleting or moving the tag
(see "Tags"). A failure of the runner, not of the code, is re-run
(Actions, the tag's run, "Re-run failed jobs"). Otherwise fix it on `main`
and make a new version; files already on the release page that are wrong
are deleted from it, and the release note says so.

## Checksums

`scripts/release-checksums.sh` makes `SHA256SUMS` for a release:

    scripts/release-checksums.sh -o release-assets \
        anyway-stream-proto@<v> anyway-stream@<v> anyway-stream-audio@<v> \
        anyway-card-bridge@<v> anyway-cli@<v>

What it checksums is the `.crate` files as crates.io serves them after the
publish (`https://static.crates.io/crates/<name>/<name>-<version>.crate`,
the "dl" of `https://index.crates.io/config.json`), not the output of a
local `cargo package`: the index's `cksum` is of the uploaded file, which
a local re-package is not promised to reproduce byte for byte (not
checked), and a user's `cargo` fetches the crates.io file. Each download's
SHA-256 is compared with the `cksum` of that version in the crate's
sparse-index entry; if any differs, or a version is not in the index, the
script writes nothing and exits 1. The index and download hosts are
`CRATES_INDEX_URL` and `CRATES_DL_URL`.

`SHA256SUMS` (the `sha256sum -c` format, one line per `.crate`) goes into
the release note, in a code block (beta.5 did). It is not uploaded as a
release asset: releases are immutable, so an asset cannot be added after
publishing, and the release's own `SHA256SUMS` is the binaries' (see
"Binaries"). The `.crate` files are not attached either:

    cat release-assets/SHA256SUMS

A reader checks the crates with `sha256sum -c` on those lines saved to a
file. The lines are themselves unsigned, and a release note is not
cryptographically bound to the signed tag. The check is of the download against the index, both served by
crates.io: it finds a corrupted or mismatched download, not a compromise of
crates.io. As of 2026-12-16 the script was run against the five crates
published for 0.1.0-beta.2 (anyway-stream-proto, anyway-stream, anyway-stream-audio,
anyway-card-bridge, anyway-cli), and all five matched the index.

## Publishing from CI

Not set up. The draft `.github/workflows/publish.yml` is manual only
(`workflow_dispatch`), runs only from `main`, does nothing unless its input
`trusted_publishing_configured` is "yes", and defaults to a dry run. It uses
crates.io trusted publishing: the job asks GitHub for an OIDC token, the
action `rust-lang/crates-io-auth-action` (pinned by SHA in the workflow)
trades it for a crates.io token that lasts 30 minutes and is revoked when
the job ends, and `cargo publish` uses it as `CARGO_REGISTRY_TOKEN`. No
long-lived token is stored in GitHub. Sources: https://crates.io/docs/trusted-publishing and
https://blog.rust-lang.org/2025/07/11/crates-io-development-update-2025-07/.

Its input `mac_runner` chooses the Mac, from two of GitHub's own: `macos-latest`, or
`macos-26-intel` when GitHub starts no Apple silicon Mac for the run. On the Intel Mac the
crates are built for Apple silicon (`--target aarch64-apple-darwin`); a dry run there builds
them that way in the check job, before anything is approved.

What fits and what does not:

- The feature is available, for GitHub Actions and GitLab CI. Whether a
  trusted publisher can be set up for a crate that has **never been
  published**: the RFC (3691) says "A Trusted Publisher Configuration can
  only be created after an initial manual publishing of a crate", and lists
  creating one in a pending state, before the first publish, only as a
  future possibility. The crates.io page itself could not be read when this
  was written, so whether crates.io has added pending publishers since is
  **UNVERIFIED**; the owner looks at "Settings, Trusted Publishing" of
  crates.io before the first publish. Until then, the first publish of a
  new crate name needs a token ("First publish of the `anyway-*` names").
- None of the eight `anyway-*` names is on crates.io yet (the plan, not a
  fact read from the registry: UNVERIFIED until the owner has published).
  The eight old names (`paradiso`, `paradiso-proto`, `paradiso-dns`, ...)
  were published on 2026-12-16 (`cargo owner --list` was not read: TO
  CONFIRM 1); a trusted publisher set up for an old name does not carry to
  a new one.
- It is configured per crate, not per workspace. For each of the eight
  crates, once the crate exists: crates.io "Settings, Trusted Publishing,
  Add, GitHub": repository owner `Anyway-Audio`, repository name
  `anyway-stream`, workflow filename `publish.yml`, environment `release`.
- Two jobs. `check` has no environment and no id-token: it runs
  `scripts/check-publish-list.sh` and `cargo package --list` for each crate.
  `publish` needs `check`, runs only for `dry_run` false and the input
  `trusted_publishing_configured` "yes", and alone has `id-token: write` and
  the environment `release`. A full `cargo publish --dry-run` of a crate
  whose dependencies are not yet on crates.io cannot succeed, so it stays a
  by-hand step ("Before publishing", 3).
- The list must be the published crates in the publish order above, each
  `crate@version` once, and each version must be the one in that crate's
  Cargo.toml (`cargo metadata`); `scripts/check-publish-list.sh` fails
  before any publish otherwise. It holds the allowlist: change it with this
  document's "Publish order".
- What stops a branch from publishing is the **environment `release`**:
  required reviewers, and deployment branches limited to `main`. The
  workflow's `github.ref == 'refs/heads/main'` test is a second line only,
  because a branch can edit the workflow file under the same name, and
  crates.io's trusted publisher checks the file name and environment, not
  the ref.
- One workflow run can publish several crates, in order: `cargo publish`
  waits for each to reach the index. Whether one token covers every crate
  with a matching publisher is not stated in the docs read: TO CONFIRM on
  the first real run.
- Two workspaces: the list's order picks each crate's manifest, so the root
  workspace and `macos-driver/` go in one run. A macOS runner is used so
  `anyway-card`, and the bridge and command that depend on it on macOS,
  are built for real.
- The 30-minute token limit bounds one run; a long list may need two.
- It does not tag, sign or make the release: signing needs the owner's key,
  which stays on the owner's machine. The tag is made by hand as above.

## Owner setup

Once, by the owner. Nothing here is done by an agent. The order matters:
GitHub creates a missing environment, with no rules, the first time a
workflow names it, so the environment comes before the crates.io publishers.

1. GitHub: Settings, Environments, New environment `release`, with
   required reviewers, and "Deployment branches and tags" limited to the
   selected branch `main`. This rule, not the workflow's own test, is what
   keeps a branch from publishing. (Also worth a ruleset on
   `.github/workflows/`, so the file's name cannot be reused by a branch.)
2. A signing key (a new one, used for nothing else; give it a passphrase):

       ssh-keygen -t ed25519 -f ~/.ssh/paradiso_signing -C "anyway release signing"

   GitHub's own page shows `ed25519-sk` (a hardware key) and ECDSA; plain
   `ed25519` is from `ssh-keygen(1)`; that GitHub accepts it as a signing
   key is from its docs saying any SSH key may be added (not read key by
   key).
3. Register it on GitHub as a signing key (Settings, SSH and GPG keys, New
   SSH key, key type "Signing key"), or:

       gh ssh-key add ~/.ssh/paradiso_signing.pub --type signing --title "anyway release signing"

4. Tell git, in the repository (or `--global`), the no-reply address being
   the owner's existing one:

       git config gpg.format ssh
       git config user.signingkey ~/.ssh/paradiso_signing.pub
       git config user.email <ID>+<username>@users.noreply.github.com

   To verify tags locally (`git tag -v`), an allowed-signers file holding
   `<that email> <contents of paradiso_signing.pub>` and
   `git config gpg.ssh.allowedSignersFile <that file>`.
5. crates.io, after the first publish of each name (next section) and after
   step 1: add the trusted publisher to each of the eight crates, as in
   "Publishing from CI" (owner `Anyway-Audio`).

## First publish of the `anyway-*` names (B4)

**Done for the names looked up (2026-12-21):** crates.io lists `anyway-stream`
(created 2026-12-18) and `anyway-card`. This section stays as the record of
how the first publish was to be made, and as the way to publish a name that
is still new.

Irreversible: a published version of a crate name can be yanked but never
removed, and the name is then taken. The crates are new names, so trusted
publishing cannot do it (see "Publishing from CI"; UNVERIFIED if crates.io
has changed that). The owner publishes them from their own machine with
their own crates.io token:

1. The crates.io account that publishes has a verified email and is the one
   the crates are to belong to. Whether a GitHub organisation team
   (`github:Anyway-Audio:<team>`) is added as co-owner afterwards, so that
   the organisation holds the names, is the owner's call (`cargo owner
   --add`): UNVERIFIED here.
2. The owner makes a token in crates.io "Account Settings, API Tokens"
   limited to "publish-new" (and "publish-update" for later versions) and,
   if the page offers it, to the crate names `anyway-*`. The token is the
   owner's alone: **the implementer, the project manager and any agent
   never touch or read it**, and it is never pasted into a terminal log,
   a chat, an issue or a file. It goes in through `cargo login` (it
   prompts) or the `CARGO_REGISTRY_TOKEN` variable of the owner's own
   shell. Afterwards the owner revokes it.
3. Everything in "Before publishing" is done first (the privacy scan, the
   dry runs that can run, the pins).
4. In dependency order, one at a time, from a clean checkout of `main` at
   the merged release-prep commit (`.cargo_vcs_info.json` records the
   commit, so it is not the commit before the fixes): `anyway-dns`,
   `anyway-stream-proto`, `anyway-stream`, `anyway-stream-audio`,
   `anyway-card-layout`, `anyway-card`, `anyway-card-bridge`, `anyway-cli`.
   **Just before publishing each crate, dry-run it** with exactly the
   arguments of the real publish, and publish only if the dry run passes:
   `cargo publish --dry-run -p NAME`, then `cargo publish -p NAME` (for
   `anyway-card-layout` and `anyway-card`, the crates of `macos-driver/`,
   add `--manifest-path macos-driver/Cargo.toml` to both). A dependent
   cannot be dry-run until its dependencies are on the index, so each
   dry run happens in this sequence, not all up front; if it fails to
   resolve a dependency just published, wait and run the dry run again.
   That `cargo publish` waits for each crate to reach the index before it
   returns is UNVERIFIED (no cargo documentation cited).
   - Machine: `anyway-card-layout` and `anyway-card` (the macos-driver
     crates) are published from a Mac, as are `anyway-card-bridge` and
     `anyway-cli` if they are to be verified with their macOS
     dependencies; the other four may go from Linux. Using `--no-verify`
     from Linux instead is the owner's decision and leaves those crates
     unverified.
   - Rate limit: crates.io limits how fast new crate names can be
     published (recollection: a burst of about five, then roughly one per
     ten minutes), so the sixth to eighth publish may be refused and told
     to wait. UNVERIFIED: not read from crates.io documentation.
5. Then each crate's trusted publisher is added (step 5 above), the token
   is revoked, and later releases go through `publish.yml`.
6. The old names (`paradiso`, ...) were retired and removed from crates.io;
   there is no release for them.

## TO CONFIRM

Not established by this repository. Each needs the maintainer's answer
before it is written above as a rule.

1. Who may publish: the crates.io owners of each crate, and that each has
   two-factor sign-in. (`cargo owner --list` per crate has not been read
   for this page.)
2. Whether crates are published from a maintainer's machine or from a CI
   job. Today no workflow is enabled and the steps above are by hand; the
   draft workflow ("Publishing from CI") needs the owner's setup first,
   and whether one token covers every crate in one run is untested.
3. Whether the tag is made before or after `cargo publish`. The tags exist
   and point at `main`; their order against the publish is not recorded.
4. Whether a GitHub release page is made for each tag. D24 puts the
   checksum file on it ("Checksums"); since the release workflow, every
   `v<version>` tag gets one with the binaries ("Binaries"); whether the
   per-crate tags get one too is open.
5. Settled by the owner's ruling D24: tags are signed and a checksum file
   is made per release (see "Tags" and "Checksums"). Open: whether GitHub
   shows the first SSH-signed tag as Verified with the no-reply tagger
   address (see "Signing a tag").
6. How a fix for an old version is released (a patch from a branch). No
   release branch exists and none has been needed.
7. Whether the docs.rs build of each crate is checked after publishing.
8. The full list of hardware checks every release must run. The list above
   is from `hardware-testing.md` and the beta 1 release; the maintainer
   may want fewer or more.
9. That this checklist has been run end to end by someone who did not
   write it. It has not.
10. Who writes the release issue, and where the private deny-list for the
    privacy scan is kept. (Only that it is outside the repository.)

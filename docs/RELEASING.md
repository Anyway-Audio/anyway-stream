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
   the CHANGELOG's "Unreleased" entries under the new version, and update
   the README's change list and `docs/STATUS.md`. All in one pull request
   (the beta 1 release was one: "Prepare 0.1.0-beta.1", merged as #52).
3. Merge it with every required check green (see "Branch and tags").
4. On the merge commit: the checks of "Before publishing", and the
   hardware checks.
5. Publish in dependency order (see "Publish order").
6. Tag (see "Tags").
7. Verify from crates.io (see "After publishing").
8. Write the release note: what changed, the hardware checks run, and the
   hardware checks not run.

## Branch and tags

Read from the repository's rulesets on 2026-12-16
(`env -u GH_TOKEN gh api repos/TheChaseFiore/paradiso/rulesets`):

- `main` has no force-push and no deletion, and has no bypass actors.
- `main` takes changes only by pull request. The ruleset requires zero
  approving reviews, so the pull request is the gate, not a reviewer.
- These status checks must pass: "Linux (with the PipeWire card)", "macOS
  (with the sound card)", "Commits are signed off", "Privacy scan and
  licence notices", "Dependency audit (cargo-deny)", "MSRV, Linux (1.88;
  paradiso-dns 1.85)", "MSRV, macOS (1.88, with the Mac card)" and
  "Semver (blocking for paradiso-proto and paradiso-dns from beta)". The
  Windows job is not required.
- Tags matching `v*` and `*-v*` cannot be moved or deleted (see "Tags").

So a release commit is a commit of `main`, reached by a pull request with
those checks green. A release is never made from a branch or a local
commit that `main` does not hold.

## The crates and their version lines

| Crate | Where | Version line | On crates.io (after 0.1.0-beta.1) |
|---|---|---|---|
| `paradiso-dns` | `crates/paradiso-dns` | its own (`version` in its Cargo.toml): released only when it changes, because Paradiso and Primo Mobile both pin it | 0.1.0-beta.1 |
| `paradiso-proto` | `crates/paradiso-proto` | its own: held at the last published version until it changes | 0.1.0-beta.1 |
| `paradiso` | `crates/paradiso` | the workspace's (`[workspace.package] version`) | 0.1.0-beta.1 |
| `paradiso-audio` | `crates/paradiso-audio` | the workspace's | 0.1.0-beta.1 |
| `paradiso-card-layout` | `macos-driver/layout` | its own (macos-driver/ is a workspace of its own) | 0.1.0-alpha.4 |
| `paradiso-card` | `macos-driver/card` | its own, kept equal to the workspace's when it is released (the sound cards stay alpha on their own track, so it went to 0.1.0-alpha.5 while the workspace went to 0.1.0-beta.1) | 0.1.0-alpha.5 |
| `paradiso-card-bridge` | `crates/paradiso-card-bridge` | the workspace's | 0.1.0-beta.1 (the sound cards stay alpha whatever this number says) |
| `paradiso-cli` (the `paradiso` command) | `tools/paradiso-cli` | the workspace's | 0.1.0-beta.1 |

Not published (`publish = false`): `paradiso-bench`, `paradiso-card-plugin`,
`paradiso-card-tool`.

## Publish order

Each crate is published after every crate it depends on, read from the
Cargo.toml files:

1. `paradiso-dns`: depends on none of the project's crates.
2. `paradiso-proto`: on `paradiso-dns`.
3. `paradiso`: on `paradiso-proto` and `paradiso-dns`.
4. `paradiso-audio`: on `paradiso`.
5. `paradiso-card-layout`: on none (from macos-driver/).
6. `paradiso-card`: on `paradiso-card-layout` (from macos-driver/).
7. `paradiso-card-bridge`: on `paradiso`, and on `paradiso-card` on macOS.
8. `paradiso-cli`: on `paradiso`, `paradiso-audio`, `paradiso-card-bridge`,
   and on `paradiso-card` on macOS.

Steps 5 and 6 depend on nothing in 1 to 4 and may go first, but must be
on crates.io before 7. A crate whose version did not change is skipped:
its pin already names a published version. Cargo resolves every
dependency, the macOS-only ones included, when it packages a crate on
Linux, so the bridge and the command cannot be packaged until the
`paradiso-card` they pin is on crates.io. Prefer a Mac for steps 5 to 8;
0.1.0-alpha.3 published the Mac crates from Linux with `--no-verify`.

## The `=` pins

The project's crates require each other at exact versions
(`version = "=0.1.0-alpha.4"` beside `path = ...`): an alpha may break
its API in any release, and a user who builds the command should get the
exact set that was tested together. Cargo refuses a build whose path
dependency's version does not match its pin, so a pin left behind by a
version bump fails at once.

A version bump moves:

- the workspace's line: `[workspace.package] version` in `Cargo.toml`,
  and every pin on `paradiso`, `paradiso-audio` and `paradiso-card-bridge`
  (in `crates/paradiso-audio`, `crates/paradiso-card-bridge`,
  `tools/paradiso-cli`, `tools/paradiso-bench`);
- `paradiso-card`'s version in `macos-driver/card/Cargo.toml`, kept equal
  to the workspace's, and its pins (in `crates/paradiso-card-bridge`,
  `tools/paradiso-cli`, `macos-driver/tool`);
- an own line (`paradiso-dns`, `paradiso-proto`, `paradiso-card-layout`):
  its own `version`, and its pins (`paradiso-dns` in `crates/paradiso-proto`
  and `crates/paradiso`; `paradiso-proto` in `crates/paradiso`;
  `paradiso-card-layout` in `macos-driver/card` and `macos-driver/plugin`);
- `Cargo.lock` and `macos-driver/Cargo.lock` (`cargo update -w`, and in
  macos-driver/ `cargo update -w`).

`git grep -n 'version = "=' -- '*Cargo.toml'` lists every pin. Primo
Mobile pins `paradiso-dns` too: a new `paradiso-dns` is a change there.

## Before publishing

On the release commit, on `main` with CI green:

1. The README's "Changes since" list covers every pull request merged
   since the last tag that touches a published crate, each break marked
   "Breaking", and is renamed "What changed in X"; `docs/STATUS.md` is
   true on the commit.
2. The privacy scan, with the private deny-list:

       PARADISO_PRIVACY_DENYLIST=/path/outside/the/repository scripts/privacy-scan.sh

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

       cargo publish --dry-run -p paradiso-dns
       cargo publish --dry-run -p paradiso-proto
       ...
       cargo publish --dry-run --manifest-path macos-driver/card/Cargo.toml

   Where several crates of one workspace are all unpublished,
   `cargo publish --dry-run --workspace` (or `-p a -p b`) packages them
   together against each other, but not across the two workspaces.
4. The semver report (`cargo semver-checks`, the "Semver report" CI job),
   read: each break it finds is marked "Breaking" in the README's list.
5. `cargo deny --locked check` and `cargo deny --manifest-path
   macos-driver/Cargo.toml --config deny.toml --locked check
   -A license-not-encountered` pass (the "Dependency audit" CI job runs
   exactly these).
6. The docs build with warnings as errors, as the CI steps "Docs" and
   "Docs, the card bridge" run it: `RUSTDOCFLAGS="-D warnings" cargo doc
   --no-deps` for each published crate (`paradiso-dns` with and without
   `--features std`, `paradiso-cli` with `--features pipewire`).
7. The MSRV jobs are green on the commit: the workspace on 1.88,
   `paradiso-dns` on 1.85 (see [stability.md](stability.md)).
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

Then `cargo publish -p <crate>` in the order above.

## After publishing

On a machine that has never built the project (a clean account or a
clean container, with no `target/` directory and no `~/.cargo/registry`
from earlier work):

1. `cargo install paradiso-cli@<version>` from crates.io builds and
   `paradiso --version` prints that version.
2. A scratch project that depends on the published library crates builds.
3. `paradiso interfaces` and `paradiso --help` run. (Nothing that sends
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
tag here. New tags are annotated.

A pushed tag never moves and is never deleted: crates.io keeps what was
published, and the tag is the record of where it came from. A mistake is
fixed by a new version and a new tag.

What enforces it, read from the repository's rulesets on 2026-12-16
(`gh api repos/TheChaseFiore/paradiso/rulesets`): the tag ruleset
"release tags: no move, no deletion" is active, has no bypass actors,
and forbids deletion, update and non-fast-forward of tags matching
`refs/tags/v*` and `refs/tags/*-v*`, so the per-crate tags
(`paradiso-dns-v*` and the others) are covered as well as the
workspace's.

## TO CONFIRM

Not established by this repository. Each needs the maintainer's answer
before it is written above as a rule.

1. Who may publish: the crates.io owners of each crate, and that each has
   two-factor sign-in. (`cargo owner --list` per crate has not been read
   for this page.)
2. Whether crates are published from a maintainer's machine or from a CI
   job. Today no workflow publishes; the steps above are by hand.
3. Whether the tag is made before or after `cargo publish`. The tags exist
   and point at `main`; their order against the publish is not recorded.
4. Whether a GitHub release page is made for each tag, and what it holds.
5. Whether tags are to be signed, and whether a checksum file is made.
   Today they are annotated and unsigned.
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

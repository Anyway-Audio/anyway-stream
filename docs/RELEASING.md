# Releasing

How the crates are published, in what order, and what is checked first.
Each release has an issue that records the commands run and their output.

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
5. `cargo deny check` and `cargo deny --manifest-path macos-driver/Cargo.toml
   check --config deny.toml` pass (the "Dependency audit" CI job).

Then `cargo publish -p <crate>` in the order above.

## After publishing

A scratch project that uses the published versions builds, and
`cargo install paradiso-cli@<version>` works, on Linux and on a Mac. The
output goes in the release issue.

## Yanking

A published version is yanked only when it is harmful: it does not build
from crates.io, it has a security fault, or it harms a network. Never for
an API change: that is fixed by a new version. Each yank gets a line in
[CHANGELOG.md](../CHANGELOG.md) with the reason.

## Tags

One tag per release, on the commit published, pushed to the remote:

- `v<version>` for the workspace's line, e.g. `v0.1.0-alpha.4` (annotated);
- `<crate>-v<version>` for a crate released on its own line, e.g.
  `paradiso-dns-v0.1.0-alpha.2`.

Tags so far (`git tag -l`): `paradiso-dns-v0.1.0-alpha.1` (lightweight),
`paradiso-dns-v0.1.0-alpha.2`, `v0.1.0-alpha.4` (both annotated), then
`paradiso-dns-v0.1.0-alpha.3`, `paradiso-proto-v0.1.0-alpha.4`,
`paradiso-card-v0.1.0-alpha.4` and `v0.1.0-alpha.5` (annotated), then
on 2026-12-16 `v0.1.0-beta.1`, `paradiso-dns-v0.1.0-beta.1`,
`paradiso-proto-v0.1.0-beta.1`, `paradiso-card-v0.1.0-alpha.5` and
`paradiso-card-layout-v0.1.0-alpha.4` (annotated). The releases before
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

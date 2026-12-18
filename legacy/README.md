# legacy: the last releases of the old `paradiso-*` crates

Each directory is one old crate name, published once more as a **shim** of the renamed crate (design: rename-design.md section 3.1). Nothing is yanked.

| Old crate | Shim version | Depends on (exact `=` pin) | Holds |
|---|---|---|---|
| `paradiso` | 0.1.0-beta.3 | `anyway-stream` | `pub use anyway_stream::*` |
| `paradiso-proto` | 0.1.0-beta.3 | `anyway-stream-proto` | `pub use` |
| `paradiso-audio` | 0.1.0-beta.3 | `anyway-stream-audio` | `pub use` |
| `paradiso-card-bridge` | 0.1.0-beta.3 | `anyway-card-bridge` | `pub use` |
| `paradiso-dns` | 0.1.0-beta.2 | `anyway-dns` | `pub use` (`#![no_std]`, as the new crate) |
| `paradiso-card-layout` | 0.1.0-alpha.5 | `anyway-card-layout` | `pub use` |
| `paradiso-card` | 0.1.0-alpha.6 | `anyway-card` (macOS only) | `pub use`, empty off macOS |
| `paradiso-cli` | 0.1.0-beta.3 | `anyway-stream`, `-audio`, `anyway-card-bridge` | a copy of `tools/anyway-cli` that prints a notice; installs `paradiso` |

- Features are forwarded one for one (`srtp`, `test-hooks`, `std`, `test-support`, `pipewire`).
- The version of a shim equals the version of the crate it points to, as the pin requires; a build that mixes old and new names gets the same types.
- Each description starts "DEPRECATED: renamed to ...", and each README is a short moved notice.
- `paradiso-cli`: `anyway-cli` is a binary crate with no library, so a shim cannot depend on it. The shim holds the code instead: `sync-paradiso-cli.sh` copies `tools/anyway-cli/src` and `build.rs`, adding one `eprintln!` as the first line of `main`. `sync-paradiso-cli.sh --check` fails if the copy is stale (CI runs it).
- The shims are a workspace of their own (`legacy/Cargo.toml`, own `Cargo.lock`), excluded from the root workspace, so the root's builds, locks and `scripts/check-publish-list.sh` do not see them. No required job builds or packages them: `scripts/check-packages.sh` and the privacy scan's package listing skip `legacy/`, and CI checks the shims in steps of the `fuzz` job (Linux, not required). `smoke/` (not published) is a consumer that uses the old names.
- Dependencies are `path` plus the exact `version`, as in the root workspace: a build here always uses the in-tree new crates, and Cargo refuses a pin that does not match them.
- `paradiso-card` is macOS only like `anyway-card`: its dependency is `cfg(target_os = "macos")` and its code is `#![cfg(target_os = "macos")]`, so the workspace still builds and packages on Linux. Its real check (`cargo build -p paradiso-card`) is on a Mac only.

Publishing: `docs/RELEASING.md`, "Legacy shims". After they are published and the new crates move past the pinned versions, the pins no longer match the tree: delete `legacy/` (and its steps in the `fuzz` job of `ci.yml`) in the same change. The tag records the commit.

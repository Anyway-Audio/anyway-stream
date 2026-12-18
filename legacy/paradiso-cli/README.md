# paradiso-cli (deprecated)

**DEPRECATED: this crate was renamed to [`anyway-cli`](https://crates.io/crates/anyway-cli), and the command `paradiso` is now `anyway`.**

This release (0.1.0-beta.3) is the same program as `anyway-cli` 0.1.0-beta.3, still installed as `paradiso` so that `cargo install paradiso-cli` keeps working. It prints one line on stderr when it starts:

    paradiso is now `anyway` (cargo install anyway-cli)

Its help and messages already say `anyway`; flags and subcommands are the same. No further releases will be made under this name. Nothing was yanked.

To migrate: `cargo install anyway-cli`, then use `anyway` where you used `paradiso`. Every renamed crate and what changed with the rename: <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

Source: <https://github.com/Anyway-Audio/anyway-stream>. Licence: AGPL-3.0-or-later; commercial licences exist (see the repository).

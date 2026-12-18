# paradiso-card-bridge (deprecated)

**DEPRECATED: this crate was renamed to [`anyway-card-bridge`](https://crates.io/crates/anyway-card-bridge).**

This release (0.1.0-beta.3) holds no code of its own: it re-exports `anyway-card-bridge` 0.1.0-beta.3 (pinned exactly), so code that still names `paradiso-card-bridge` keeps building. No further releases will be made under this name. Nothing was yanked.

To migrate, change the dependency to `anyway-card-bridge` and the paths from `paradiso_card_bridge::` to `anyway_card_bridge::`. The list of every renamed crate and the changes that came with the rename: <https://github.com/Anyway-Audio/anyway-stream/blob/main/docs/migrating-to-1.0.md>.

Source: <https://github.com/Anyway-Audio/anyway-stream>. Licence: AGPL-3.0-or-later; commercial licences exist (see the repository).

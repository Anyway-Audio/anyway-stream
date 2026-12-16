<!-- What does this change, and why? -->

- [ ] Every commit is signed off (`git commit -s`, the DCO).
- [ ] New source files start with the MPL-2.0 notice (`scripts/check-mpl-notice.sh`).
- [ ] No private network detail: addresses, host names, MAC addresses, PTP clock identities, home-folder paths or mail addresses (`scripts/privacy-scan.sh`).
- [ ] `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass; the rest of CONTRIBUTING.md's "Before you open a pull request" where it applies.
- [ ] A breaking API change is marked "Breaking" in the README's change list.
- [ ] I did not copy code from other AES67, RAVENNA or Dante implementations, or text from the standards.
- [ ] Security problems go through the private report form (SECURITY.md), not here.

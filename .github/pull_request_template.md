<!-- What does this change, and why? -->

- [ ] Every commit is signed off (`git commit -s`, the DCO).
- [ ] New source files start with the AGPL-3.0-or-later licence header (`scripts/check-licence-notice.sh`).
- [ ] My GitHub login is in `CLA-SIGNATURES` (the CLA, CLA.md; once, in my first pull request), or I am the maintainer.
- [ ] No private network detail: addresses, host names, MAC addresses, PTP clock identities, home-folder paths or mail addresses (`scripts/privacy-scan.sh`).
- [ ] `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass; the rest of CONTRIBUTING.md's "Before you open a pull request" where it applies.
- [ ] A breaking API change is marked "Breaking" in CHANGELOG.md's "Unreleased".
- [ ] I did not copy code from other AES67, RAVENNA or Dante implementations, or text from the standards.
- [ ] Security problems go through the private report form (SECURITY.md), not here.

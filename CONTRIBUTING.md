# Contributing

Contributions are welcome: bug reports, fixes, tests against real hardware,
and new features.

## Licence of contributions

This project is licensed under the Mozilla Public License, version 2.0
([LICENSE](LICENSE)). By contributing you agree that your contribution is
licensed under the same terms.

Every source file starts with the MPL notice:

    This Source Code Form is subject to the terms of the Mozilla Public
    License, v. 2.0. If a copy of the MPL was not distributed with this
    file, You can obtain one at https://mozilla.org/MPL/2.0/.

New files need it too.

## Sign your commits off

Each commit must carry a `Signed-off-by` line (`git commit -s`). With it you
certify the Developer Certificate of Origin, version 1.1
(https://developercertificate.org/): that you wrote the change or otherwise
have the right to submit it under this project's licence.

## Sources

Do not copy code from other AES67, RAVENNA or Dante implementations, and do
not paste text from the standards. Describe behaviour in your own words and
say where you learned it.

## Before you open a pull request

    cargo fmt --check -p paradiso-dns -p paradiso-proto -p paradiso -p paradiso-audio -p paradiso-cli -p paradiso-card-bridge -p paradiso-bench
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

On Linux, also with the PipeWire sound card (it needs `pipewire-devel` and
`clang-devel`, or your distribution's names for them):

    cargo clippy --workspace --all-targets --features paradiso-cli/pipewire -- -D warnings
    cargo test --workspace --features paradiso-cli/pipewire

On macOS, also the sound card's own workspace:

    cd macos-driver
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

The tests that send multicast run on the loopback interface; to run them on
a real one, set `PARADISO_TEST_INTERFACE` to its IPv4 address (see
[docs/hardware-testing.md](docs/hardware-testing.md)).

A pull request runs all of these on both systems (`.github/workflows/ci.yml`),
and checks that each of its commits is signed off. A third job, "Windows
(build and lint)", builds and lints the library and the command for Windows
and runs their unit tests there; it is not yet a required check (Windows
support is in flight: #25). On Linux, without a Windows machine, the same
lints can be had with `rustup target add x86_64-pc-windows-msvc` and

    cargo clippy --target x86_64-pc-windows-msvc -p paradiso-proto -p paradiso-dns -p paradiso -p paradiso-audio -p paradiso-card-bridge -p paradiso-cli -p paradiso-bench --all-targets -- -D warnings

which type-checks without linking.

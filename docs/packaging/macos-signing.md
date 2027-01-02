# macOS signing and notarization: the secrets to add

The release workflow (`.github/workflows/release.yml`, its job `mac-sign`) signs the `anyway` command
with a Developer ID and the hardened runtime and has Apple notarize it, before
`anyway-<version>-aarch64-apple-darwin.tar.gz` is packed, **when the environment
`signing` has the five secrets below**. It is the scheme of Anyway Route, with the same names.

With any of them missing the job fails, naming them, and nothing is released: a release does
not go out unsigned because a secret was lost. A fork with no Developer ID sets the repository
variable `MACOS_UNSIGNED_RELEASE` to `true` (Settings, Secrets and variables, Actions,
Variables): then nothing is signed, and the release's text says so. It signs only on a `v*`
tag push or a run by hand on `main`; on anything else the job `mac-unsigned` runs instead, with
no environment, and no secret is read.

## 1. The environment

The repository's Settings, Environments, **New environment**, name `signing`:

- **Deployment branches and tags**: *Selected branches and tags*; add the branch `main` and the
  tag `v*`.
- **Required reviewers**: on, with the owner as reviewer. Each signing then waits for a person
  to approve it in the run's page.
- **Allow administrators to bypass configured protection rules**: off.

## 2. The five secrets

The certificates and the key made for Anyway Route serve here too; how they are made is in
[its page](https://github.com/Anyway-Audio/anyway-route/blob/main/docs/packaging/macos-signing.md).
GitHub does not show a secret again, so the files are needed once more. Of the `.p12` only
"Developer ID Application" is used: no installer package is made here.

With the GitHub CLI, signed in as an owner of Anyway-Audio, in the folder with the files
(`--env signing` keeps them from every workflow that does not name the environment):

    base64 -i anyway-signing.p12 | gh secret set MACOS_CERTIFICATES_P12 --env signing -R Anyway-Audio/anyway-stream
    gh secret set MACOS_CERTIFICATES_PASSWORD --env signing -R Anyway-Audio/anyway-stream      # prompts: the .p12's password
    gh secret set APPLE_API_KEY_P8 --env signing -R Anyway-Audio/anyway-stream < AuthKey_<KEY ID>.p8
    gh secret set APPLE_API_KEY_ID --env signing -R Anyway-Audio/anyway-stream                 # prompts: the Key ID
    gh secret set APPLE_API_ISSUER_ID --env signing -R Anyway-Audio/anyway-stream              # prompts: the Issuer ID

Nothing secret goes into a file in a repository, a chat or an issue, and no repository secret of
these names is made.

## 3. Try it before a release

Actions, **Release**, **Run workflow** on `main`, and approve the job "macOS signing". The steps
"macOS signing of the command" and "macOS notarization" must be green. On a Mac, with the artifact
`anyway-aarch64-apple-darwin` unpacked:

    codesign -dvv anyway                                                  # Authority=Developer ID Application: ...
    codesign --verify --strict -R=notarized --check-notarization -v anyway

The next tag then does the same and releases it.

## What the job does

It checks out nothing, builds nothing and runs nothing that it was handed; the build job, which
runs every dependency's build script, never sees a secret. It takes the build job's archive only
if it has the SHA-256 that job gave, and signs with `codesign --options runtime --timestamp` as
`audio.anyway.stream`, with the one entitlement `com.apple.security.device.audio-input`
(Core Audio input is refused without it). `xcrun notarytool submit --wait` sends a zip made for that alone. A bare executable
cannot be stapled, so macOS asks Apple for its ticket the first time it runs; the job checks that
it is found. Then the archive is packed, and `SHA256SUMS` is of the signed file.

GitHub's Intel Mac does it, `macos-26-intel`; a run by hand can pick `macos-26` with the input
`mac_sign_runner`. That the signed command runs on Apple silicon is shown by the job "install.sh on ...",
which a release waits for. A Developer ID certificate lasts five years; what was signed with a
timestamp stays valid after it.

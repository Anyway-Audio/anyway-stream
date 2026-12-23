#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore

# Tests scripts/install.sh's check of the build attestation (docs/verifying-downloads.md)
# with a stand-in `gh` first on PATH, which answers as told and writes down what it was asked:
# no network, no GitHub account, nothing built. Against a release folder made here (a stand-in
# command in each archive, with SHA256SUMS), installed into a temporary prefix with a
# temporary HOME: nothing of the machine's own is touched.
#
# Usage: sh scripts/test-install-attestation.sh
# Runs where install.sh does (Linux x86-64 or arm64, or macOS on Apple silicon).
# release.yml's job "install.sh on ..." runs it on each.

set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d 2>/dev/null || mktemp -d -t install-attestation)
trap 'rm -rf "$work"' EXIT
fail() { echo "test-install-attestation: FAILED: $*" >&2; exit 1; }

# A release folder: every archive install.sh may pick, each with a stand-in program.
make_release() {
  _version=$1
  _dir="$work/releases/v$_version"
  mkdir -p "$_dir"
  for _t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu aarch64-apple-darwin; do
    _name="anyway-$_version-$_t"
    mkdir -p "$work/pack/$_name"
    printf '#!/bin/sh\necho "anyway %s"\n' "$_version" >"$work/pack/$_name/anyway"
    chmod 755 "$work/pack/$_name/anyway"
    echo licence >"$work/pack/$_name/LICENSE"
    (cd "$work/pack" && tar -czf "$_dir/$_name.tar.gz" "$_name")
  done
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$_dir" && sha256sum anyway-* >SHA256SUMS)
  else
    (cd "$_dir" && shasum -a 256 anyway-* >SHA256SUMS)
  fi
}

# The stand-in gh. `gh attestation verify --help` names --source-digest unless GH_FAKE_OLD
# is set. Every other call is written to $GH_FAKE_LOG, one argument a line. `gh api` ends with
# status $GH_FAKE_API_STATUS; else the tag is said to name $GH_FAKE_REF ("commit SHA", or
# "tag SHA" for an annotated tag, whose object then names "commit $GH_FAKE_SHA"), and that
# commit to be $GH_FAKE_ON main ("behind": on it). A verify ends with status $GH_FAKE_STATUS.
mkdir -p "$work/bin" "$work/home"
cat >"$work/bin/gh" <<'GH'
#!/bin/sh
case " $* " in
  *" --help "*) [ -n "${GH_FAKE_OLD:-}" ] || echo "      --source-digest string"; exit 0 ;;
esac
printf '%s\n' "$@" >>"$GH_FAKE_LOG"
case "$1 $2" in
  "api repos/"*)
    [ "${GH_FAKE_API_STATUS:-0}" = 0 ] || { echo "stand-in gh api, status $GH_FAKE_API_STATUS" >&2; exit "$GH_FAKE_API_STATUS"; }
    case "$2" in
      */git/ref/tags/*) echo "$GH_FAKE_REF" ;;
      */git/tags/*) echo "commit $GH_FAKE_SHA" ;;
      */compare/main...*) echo "${GH_FAKE_ON:-behind}" ;;
      *) echo "stand-in gh: unexpected api call $2" >&2; exit 1 ;;
    esac
    exit 0 ;;
esac
[ "${GH_FAKE_STATUS:-0}" = 0 ] || echo "Error: stand-in gh, status $GH_FAKE_STATUS" >&2
exit "${GH_FAKE_STATUS:-0}"
GH
chmod 755 "$work/bin/gh"
log="$work/gh.log"
sha=0123456789abcdef0123456789abcdef01234567
tagobj=fedcba9876543210fedcba9876543210fedcba98

# run NAME VERSION [install.sh options]: installs into $work/prefix-NAME; its output is in
# $work/out-NAME and its status in $status.
run() {
  _n=$1 _v=$2
  shift 2
  rm -f "$log"
  status=0
  HOME="$work/home" PATH="$work/bin:$PATH" GH_FAKE_LOG="$log" GH_FAKE_SHA="$sha" GH_FAKE_REF="${ref:-commit $sha}" \
    ANYWAY_RELEASES_URL="file://$work/releases" \
    sh "$here/install.sh" --version "$_v" --prefix "$work/prefix-$_n" "$@" \
    >"$work/out-$_n" 2>&1 || status=$?
}
# Before each run that sets a variable for itself: none of an earlier run's is left. A shell
# may keep what is written before a function's name after the function returns, and hand it
# to what runs next (macOS's /bin/sh does), so `X=1 run a` then `run b` would give b X too.
clean() { unset GH_FAKE_STATUS GH_FAKE_API_STATUS GH_FAKE_OLD GH_FAKE_ON ANYWAY_ATTESTATION ref; }
installed() { [ -x "$work/prefix-$1/bin/anyway" ]; }
said() { grep -q -- "$2" "$work/out-$1" || { cat "$work/out-$1"; fail "$1: did not say '$2'"; }; }

make_release 9.9.9
make_release 0.1.0-beta.7

# 1. An attestation that passes: installed, and gh was asked for this repository, its release
#    workflow, this version's tag and GitHub's runners.
clean; GH_FAKE_STATUS=0 run ok 9.9.9
[ "$status" = 0 ] || { cat "$work/out-ok"; fail "ok: install.sh failed"; }
installed ok || fail "ok: not installed"
said ok "build attestation ok"
for want in attestation verify --repo Anyway-Audio/anyway-stream --signer-workflow \
            Anyway-Audio/anyway-stream/.github/workflows/release.yml --source-ref refs/tags/v9.9.9 \
            --source-digest "$sha" --deny-self-hosted-runners; do
  grep -q -x -- "$want" "$log" || { cat "$log"; fail "ok: gh was not given '$want'"; }
done
grep -q -- 'anyway-9\.9\.9-.*\.tar\.gz$' "$log" || fail "ok: gh was not given the archive"

grep -q -x -- "repos/Anyway-Audio/anyway-stream/git/ref/tags/v9.9.9" "$log" || fail "ok: the tag was not read as refs/tags/v9.9.9"
grep -q -x -- "repos/Anyway-Audio/anyway-stream/compare/main...$sha" "$log" || fail "ok: gh was not asked whether the tag's commit is on main"
said ok "commit $sha, which is on main"

# 2. No attestation that passes: refused, nothing installed.
clean; GH_FAKE_STATUS=1 run refused 9.9.9
[ "$status" != 0 ] || fail "refused: install.sh went on without an attestation"
installed refused && fail "refused: installed all the same"
said refused "REFUSED"
said refused "Nothing was installed"

# 3. gh not signed in (its status 4): said, and installed on the checksum; required: not.
clean; GH_FAKE_API_STATUS=4 run signedout 9.9.9
[ "$status" = 0 ] || { cat "$work/out-signedout"; fail "signedout: install.sh failed"; }
installed signedout || fail "signedout: not installed"
said signedout "NOT checked: gh is not signed in"
clean; GH_FAKE_API_STATUS=4 run signedout-required 9.9.9 --require-attestation
[ "$status" != 0 ] || fail "signedout-required: install.sh went on"
installed signedout-required && fail "signedout-required: installed all the same"
said signedout-required "could not be checked"

# 4. A gh too old to check: said, installed; required: not.
clean; GH_FAKE_OLD=1 GH_FAKE_STATUS=1 run old 9.9.9
[ "$status" = 0 ] || { cat "$work/out-old"; fail "old: install.sh failed"; }
said old "NOT checked: this gh is too old"
[ ! -e "$log" ] || fail "old: gh was asked to verify"
clean; GH_FAKE_OLD=1 ANYWAY_ATTESTATION=require run old-required 9.9.9
[ "$status" != 0 ] || fail "old-required: install.sh went on"
installed old-required && fail "old-required: installed all the same"

# 5. Turned off: gh is not asked, installed, and said.
clean; GH_FAKE_STATUS=1 run off 9.9.9 --no-attestation
[ "$status" = 0 ] || { cat "$work/out-off"; fail "off: install.sh failed"; }
installed off || fail "off: not installed"
[ ! -e "$log" ] || fail "off: gh was asked"
said off "not checked (turned off)"

# 6. A release from before attestations has none, and its archives are kept by SHA-256 in
#    install.sh: a file that is not one of them (as these, made here, are not) is refused,
#    whatever the release's SHA256SUMS says, and gh is not asked. Turned off: installed.
clean; GH_FAKE_STATUS=0 run before 0.1.0-beta.7
[ "$status" != 0 ] || fail "before: a changed file of an old release was installed"
installed before && fail "before: installed all the same"
[ ! -e "$log" ] || fail "before: gh was asked"
said before "REFUSED: 0.1.0-beta.7 was released before attestations"
said before "is not the file that was in that release"
clean; GH_FAKE_STATUS=0 run before-required 0.1.0-beta.7 --require-attestation
[ "$status" != 0 ] || fail "before-required: install.sh went on"
installed before-required && fail "before-required: installed all the same"
clean; GH_FAKE_STATUS=0 run before-off 0.1.0-beta.7 --no-attestation
[ "$status" = 0 ] || { cat "$work/out-before-off"; fail "before-off: install.sh failed"; }
installed before-off || fail "before-off: not installed"
# Every kept line is a SHA-256 and an archive's name, of those versions only.
kept=$(sed -n "/^unattested_archives() {/,/^PINS$/p" "$here/install.sh" | sed '1,2d;$d')
[ -n "$kept" ] || fail "kept: no archive is kept in install.sh"
bad=$(printf '%s\n' "$kept" | grep -Ev '^[0-9a-f]{64}  anyway-0\.1\.0-(alpha|beta)\.[0-9]+-[a-z0-9_-]+\.tar\.gz$' || true)
[ -z "$bad" ] || fail "kept: not a SHA-256 and an old release's archive: $bad"

# 7. An unknown setting is refused before anything is downloaded.
clean; ANYWAY_ATTESTATION=maybe run setting 9.9.9
[ "$status" != 0 ] || fail "setting: ANYWAY_ATTESTATION=maybe was taken"
said setting "auto, require or off"

# 8. The tag's commit is not on main: refused before the attestation is asked for.
clean; GH_FAKE_ON=diverged run offmain 9.9.9
[ "$status" != 0 ] || fail "offmain: installed from a tag that is not on main"
installed offmain && fail "offmain: installed all the same"
said offmain "is not on main"
if grep -q -x -- verify "$log"; then fail "offmain: the attestation was asked for"; fi

# 9. The tag cannot be read (there is none): refused.
clean; GH_FAKE_API_STATUS=1 run notag 9.9.9
[ "$status" != 0 ] || fail "notag: installed without a tag"
installed notag && fail "notag: installed all the same"
said notag "REFUSED: could not read"

# 10. A signed or annotated tag: the commit its object names is the one checked. A tag that
#     names no commit is refused.
clean; ref="tag $tagobj" run annotated 9.9.9
[ "$status" = 0 ] || { cat "$work/out-annotated"; fail "annotated: install.sh failed"; }
grep -q -x -- "repos/Anyway-Audio/anyway-stream/git/tags/$tagobj" "$log" || fail "annotated: the tag object was not read"
grep -q -x -- "$sha" "$log" || fail "annotated: the attestation was not asked for the commit"
clean; ref="tree $sha" run notcommit 9.9.9
[ "$status" != 0 ] || fail "notcommit: installed from a tag that names no commit"
installed notcommit && fail "notcommit: installed all the same"

echo "test-install-attestation: ok (10 cases)"

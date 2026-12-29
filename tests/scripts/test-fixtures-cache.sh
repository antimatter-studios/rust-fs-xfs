#!/usr/bin/env bash
# The kept fixtures: one key, a build kept by key, and the VM booted only on a
# miss.
#
# ci.yml's `fixtures` job restores the build scripts/kept-fixtures.sh selects
# for this tree's key (scripts/fixtures-key.sh) and boots the harness VM only
# when none is kept, and fixtures-keep.yml keeps the build the merge queue
# tested, so a key that misses an input cannot keep a stale image passing for
# ever. This checks that both halves still agree, and that no step of the job
# that has to run on a kept build is conditional.
#
#   bash tests/scripts/test-fixtures-cache.sh
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

python3 - <<'PYTEST'
from pathlib import Path

import yaml


def read(path):
    return yaml.safe_load(Path(path).read_text())


steps = read(".github/workflows/ci.yml")["jobs"]["fixtures"]["steps"]
run = lambda needle: next(step for step in steps if needle in str(step.get("run")))
build = next(s for s in steps if str(s.get("run", "")).strip().endswith("chore fixtures"))
assert "if" not in build, "chore fixtures must gate a pull request (#208)"
assert "steps.source.outputs.kept" in build["env"]["KEPT"], build
assert "exit 0" in build["run"], build
assert "kept-fixtures.sh select" in run("kept-fixtures.sh select")["run"]
# Every step that boots the VM or builds a set runs only on a miss.
for needle in ("ci-setup-linux.sh", "tar --sparse -czf"):
    assert run(needle)["if"] == "steps.source.outputs.kept != 'true'", needle
for step in steps:
    if "install-virtiofsd" in str(step.get("uses", "")):
        assert step["if"] == "steps.source.outputs.kept != 'true'", step
# The kept path: fetch and unpack, and the artifact every later job reads.
for needle in ("kept-fixtures.sh fetch", "build-fixtures.sh --check"):
    assert run(needle)["if"] == "steps.source.outputs.kept == 'true'", needle
CORE_UPLOAD = "antimatter-studios/rust-fs-core/.github/actions/upload-artifact@"
uploads = [s for s in steps if "upload-artifact" in str(s.get("uses", ""))]
direct = [s for s in uploads if str(s.get("uses", "")).startswith("actions/upload-artifact@")]
assert not direct, f"fixtures job uploads directly with actions/upload-artifact: {direct}"
upload = next(s for s in uploads if str(s.get("uses", "")).startswith(CORE_UPLOAD))
assert "if" not in upload and upload["with"]["path"].endswith("fixtures.tar.gz")

fresh = read(".github/workflows/fixtures-fresh.yml")
gate = next(job for job in fresh["jobs"].values() if "uses" in job)
assert gate["uses"] == "./.github/workflows/ci.yml" and gate["with"] == {"fresh_fixtures": True}
keep = read(".github/workflows/fixtures-keep.yml")
assert any("kept-fixtures.sh promote" in str(s.get("run")) for s in keep["jobs"]["keep"]["steps"])
print("ok one key, a build kept by it, and the VM only on a miss")
PYTEST

bash -n scripts/fixtures-key.sh scripts/kept-fixtures.sh
for script in scripts/fixtures-key.sh scripts/kept-fixtures.sh scripts/fixtures-compare.py; do
    [ -x "$script" ] || { echo "FAIL  $script is not executable" >&2; exit 1; }
done

sha() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi | cut -d' ' -f1; }
fail() { echo "FAIL  $*" >&2; exit 1; }

# A COLD KEY BUILDS, A MATCHING KEY RESTORES, AND A CHANGED HARNESS TAG CHANGES
# THE KEY. A local harness repository stands in for the remote, so the lookup
# the script makes is the real one (git ls-remote) and the test needs no
# network. GH overrides the gh binary, so a kept build is a directory here.
tmp="$(mktemp -d "${TMPDIR:-/tmp}/fixtures-store.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
export FAKE_RELEASES="$tmp/releases" FAKE_FIXTURES="$tmp/fixtures.tar.gz"
mkdir -p "$tmp/bin" "$FAKE_RELEASES" "$tmp/set"
head -c 4096 /dev/zero >"$tmp/set/xfs-default.img"
printf 'uuid = 0\nblocksize = 4096\n' >"$tmp/set/xfs-default.sbdump"
tar -czf "$FAKE_FIXTURES" -C "$tmp/set" .
digest="$(sha "$FAKE_FIXTURES")"

cat >"$tmp/bin/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
    api)
        tag="${2##*/tags/}"
        [ -f "$FAKE_RELEASES/$tag.digest" ] || { echo "HTTP 404: Not Found" >&2; exit 1; }
        cat "$FAKE_RELEASES/$tag.digest" ;;
    release)
        [ "$2" = download ] || exit 2
        while [ $# -gt 0 ]; do
            [ "$1" = --dir ] && { cp "$FAKE_FIXTURES" "$2/fixtures.tar.gz"; exit 0; }
            shift
        done
        exit 2 ;;
    *) exit 2 ;;
esac
SH
chmod +x "$tmp/bin/gh"

harness="$tmp/harness"
git init -q "$harness"
printf 'one\n' >"$harness/one"
commit_harness() {
    git -C "$harness" add -A
    git -C "$harness" -c user.email=fixtures@test -c user.name=fixtures commit -qm "$1"
}
commit_harness one
git -C "$harness" tag latest
# The checkout: the scripts, this ci.yml, and a chores.yml with the harness's
# URL and ref replaced, committed so the key can read the tree by blob.
checkout() {
    rm -rf "$tmp/co"
    mkdir -p "$tmp/co/scripts" "$tmp/co/.github/workflows"
    cp scripts/fixtures-key.sh scripts/kept-fixtures.sh "$tmp/co/scripts/"
    cp .github/workflows/ci.yml "$tmp/co/.github/workflows/"
    cp fs-linux-test-harness.toml "$tmp/co/"
    sed -e "s#^\( *LINUX_HARNESS_URL:\).*#\1 $1#" \
        -e "s#^\( *LINUX_HARNESS_REF:\).*#\1 $2#" chores.yml >"$tmp/co/chores.yml"
    git -C "$tmp/co" init -q
    git -C "$tmp/co" add -A
    git -C "$tmp/co" -c user.email=fixtures@test -c user.name=fixtures commit -qm co
}
key() { ( cd "$tmp/co" && bash scripts/fixtures-key.sh ); }
pick() { ( cd "$tmp/co" && GH="$tmp/bin/gh" GITHUB_REPOSITORY=fixtures/test bash scripts/kept-fixtures.sh select 2>/dev/null ); }

checkout "$harness" latest
first="$(key)"
case "$first" in *[!0-9a-f]*) fail "the key is not hexadecimal: $first" ;; esac
[ "${#first}" -eq 64 ] || fail "the key is ${#first} characters, not 64"
[ "$(key)" = "$first" ] || fail "the key moves while its tag stands still"
# A pinned ref is its own answer: it needs no remote at all.
checkout "$tmp/no-such-harness" v9.9.9
key >/dev/null || fail "a pinned harness ref needed its remote"
# A tag that cannot be read is an error, never a key over the word.
checkout "$tmp/no-such-harness" latest
key >/dev/null 2>&1 && fail "an unreadable harness tag gave a key"
# LINUX_HARNESS_SHA names the commit to build, without a lookup.
checkout "$harness" latest
[ "$(cd "$tmp/co" && LINUX_HARNESS_SHA="$(git -C "$harness" rev-parse latest)" bash scripts/fixtures-key.sh)" = "$first" ] ||
    fail "LINUX_HARNESS_SHA did not name the commit its tag names"
# The tag moves: the key must change with it.
printf 'two\n' >"$harness/two"
commit_harness two
git -C "$harness" tag -f latest >/dev/null 2>&1
[ "$(key)" != "$first" ] || fail "the key did not change when the harness's latest tag moved"
echo "ok the key follows the harness's latest tag to the commit it names"

tag="fixtures-$(key | cut -c1-16)"
[ "$(pick)" = "kept=false" ] || fail "a cold key did not build: $(pick)"
[ "$(FRESH=true pick)" = "kept=false" ] || fail "FRESH=true did not ask for a build"
printf 'sha256:%s\n' "$digest" >"$FAKE_RELEASES/$tag.digest"
warm="$(pick)"
[ "$(sed -n '1p' <<<"$warm")" = "kept=true" ] || fail "a matching key did not restore: $warm"
[ "$(sed -n '2p' <<<"$warm")" = "tag=$tag" ] || fail "the kept tag is not $tag: $warm"
[ "$(sed -n '3p' <<<"$warm")" = "sha256=$digest" ] || fail "the kept digest is not $digest: $warm"
[ "$(sed -n '4p' <<<"$warm")" = "key=$(key)" ] || fail "the kept key is not this tree's: $warm"
( cd "$tmp/co" && GH="$tmp/bin/gh" GITHUB_REPOSITORY=fixtures/test \
    bash scripts/kept-fixtures.sh fetch "$tag" "$digest" "$tmp/fetched" ) 2>/dev/null
[ "$(sha "$tmp/fetched/fixtures.tar.gz")" = "$digest" ] || fail "fetch did not verify the kept build"
echo "ok a matching key restores, and a cold one builds"

# THE COMPARISON: a build's own uuid is not a difference, a field it stops
# printing is.
mkdir -p "$tmp/a" "$tmp/b" "$tmp/c"
for dir in a b c; do head -c 4096 /dev/zero >"$tmp/$dir/xfs-one.img"; done
printf 'uuid = 1\nblocksize = 4096\n' >"$tmp/a/xfs-one.sbdump"
printf 'uuid = 2\nblocksize = 4096\n' >"$tmp/b/xfs-one.sbdump"
printf 'uuid = 2\nblocksize = 4096\ncrc = 3\n' >"$tmp/c/xfs-one.sbdump"
for dir in a b c; do tar -czf "$tmp/$dir.tgz" -C "$tmp/$dir" .; done
python3 -I scripts/fixtures-compare.py "$tmp/a.tgz" "$tmp/b.tgz" >/dev/null ||
    fail "two builds of one tree differed"
python3 -I scripts/fixtures-compare.py "$tmp/a.tgz" "$tmp/c.tgz" >/dev/null 2>&1 &&
    fail "a field only one build printed compared equal"
echo "ok the comparison judges a reference's record, not a build's uuid"

#!/usr/bin/env bash
#
# oracle-download-outage.sh -- a DNS failure for www.kernel.org does not fail
# the oracle build, and nothing but the pinned archive passes it (#788).
#
# scripts/oracle/Dockerfile.xfsprogs downloaded xfsprogs from www.kernel.org
# alone. In run 51516884841 that name did not resolve for about 74 seconds,
# curl used up its retries, and the job failed.
#
# The Dockerfile's own download step runs here, taken out of the file, with
# the network stubbed and time simulated: a failed lookup, a retry's wait and
# a sleep move a clock in a file, and no second of it is spent.
#
#   clear       every host answers: the step passes
#   outage      kernel.org does not resolve for two minutes: the step passes,
#               and tar is given the archive the SHA-256 names
#   never       no host ever resolves: the step fails, tar is given nothing
#   wrong       every host serves other bytes: the step fails the same way
#   elsewhere   kernel.org is out and every other host serves other bytes: the
#               step fails the same way
#
#   bash tests/scripts/oracle-download-outage.sh
set -uo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CONTAINER="$REPO/scripts/oracle/Dockerfile.xfsprogs"
fails=0
fail() { echo "FAIL  oracle-download-outage: $*" >&2; fails=$((fails + 1)); }
die()  { echo "FAIL  oracle-download-outage: $*" >&2; exit 1; }

tmp="$(mktemp -d "${TMPDIR:-/tmp}/oracle-download.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

# The step: the one RUN that calls curl, its continued lines joined and the
# comment lines docker drops left out.
awk '
    /^[ \t]*#/ { next }
    { more = sub(/\\[ \t]*$/, ""); step = step $0 " " }
    !more { if (step ~ /^RUN / && step ~ /curl +-/) print substr(step, 5); step = "" }
' "$CONTAINER" > "$tmp/step.sh"
[[ "$(grep -c . "$tmp/step.sh")" == 1 ]] ||
    die "expected one RUN calling curl in ${CONTAINER#"$REPO"/}, found $(grep -c . "$tmp/step.sh"); update this guard"

# macOS may only have shasum, which takes the same arguments.
if ! command -v sha256sum >/dev/null 2>&1; then
    printf '#!/usr/bin/env bash\nexec shasum -a 256 "$@"\n' > "$tmp/bin/sha256sum"
    chmod +x "$tmp/bin/sha256sum"
fi
PATH="$tmp/bin:$PATH"

echo "the pinned archive" > "$tmp/good"
echo "some other bytes" > "$tmp/bad"
pinned="$(sha256sum < "$tmp/good" | cut -d' ' -f1)"

# curl, as measured in that run: a failed lookup takes about 7 seconds, the
# waits between retries are 1, 2, 4, ... seconds, and a name that does not
# resolve is retried only under --retry-all-errors. Six lookups are 73 s.
#   KERNEL_DOWN, OTHER_DOWN   the second at which the hosts resolve again
#   KERNEL_SERVES, OTHER_SERVES   the file they answer with
cat > "$tmp/bin/curl" <<'STUB'
#!/usr/bin/env bash
out="" url="" retries=0 all=0
while (( $# )); do
    case "$1" in
        -o|--output) out="$2"; shift ;;
        --retry) retries="$2"; shift ;;
        --retry-all-errors) all=1 ;;
        --connect-timeout|--max-time|--retry-delay|--retry-max-time) shift ;;
        http*://*) url="$1" ;;
        -*) ;;
        *) echo "stub curl: unexpected argument '$1'" >&2; exit 2 ;;
    esac
    shift
done
[[ -n "$out" && -n "$url" ]] || { echo "stub curl: no output file or no URL" >&2; exit 2; }
echo "$url" >> "$STATE/urls"
if (( $(wc -l < "$STATE/urls") > 200 )); then
    echo "stub curl: called 200 times, the step does not end" >&2
    kill "$PPID"
    exit 2
fi
host="${url#*://}"; host="${host%%/*}"
case "$host" in
    kernel.org|*.kernel.org) down="$KERNEL_DOWN" serves="$KERNEL_SERVES" ;;
    *) down="$OTHER_DOWN" serves="$OTHER_SERVES" ;;
esac
(( all )) || retries=0
now="$(cat "$STATE/clock")"
wait=1
while (( now < down )); do
    now=$(( now + 7 ))
    if (( retries == 0 )); then
        echo "$now" > "$STATE/clock"
        echo "curl: (6) Could not resolve host: $host" >&2
        exit 6
    fi
    retries=$(( retries - 1 )) now=$(( now + wait )) wait=$(( wait * 2 ))
done
echo "$now" > "$STATE/clock"
cat "$serves" > "$out"
STUB
cat > "$tmp/bin/sleep" <<'STUB'
#!/usr/bin/env bash
echo $(( $(cat "$STATE/clock") + ${1%s} )) > "$STATE/clock"
STUB
# tar keeps what it was given, which is what the build would compile.
cat > "$tmp/bin/tar" <<'STUB'
#!/usr/bin/env bash
for arg in "$@"; do [[ -f "$arg" ]] && cat "$arg" >> "$STATE/extracted"; done
exit 0
STUB
chmod +x "$tmp/bin/"*

# run NAME KERNEL_DOWN KERNEL_SERVES OTHER_DOWN OTHER_SERVES
run() {
    local state="$tmp/$1"
    mkdir -p "$state/build"
    echo 0 > "$state/clock"
    : > "$state/urls"
    (
        cd "$state/build" || exit 1
        STATE="$state" KERNEL_DOWN="$2" KERNEL_SERVES="$tmp/$3" \
            OTHER_DOWN="$4" OTHER_SERVES="$tmp/$5" \
            version=0.0.0 sha256="$pinned" JOBS=1 sh "$tmp/step.sh"
    ) > "$state/log" 2>&1
    echo $? > "$state/status"
}
passes() {
    if [[ "$(cat "$tmp/$1/status")" != 0 ]] || ! cmp -s "$tmp/good" "$tmp/$1/extracted"; then
        fail "$1: $2"
        sed 's/^/    /' "$tmp/$1/log" >&2
    fi
}
refuses() {
    [[ -s "$tmp/$1/urls" ]] || fail "$1: the step never called curl"
    if [[ "$(cat "$tmp/$1/status")" == 0 || -e "$tmp/$1/extracted" ]]; then
        fail "$1: $2"
        sed 's/^/    /' "$tmp/$1/log" >&2
    fi
}
forever=1000000000

run clear 0 good 0 good
passes clear "with every host up, the pinned archive did not reach tar"

run outage 120 good 0 good
passes outage "kernel.org did not resolve for two minutes and the build failed"

run never "$forever" good "$forever" good
refuses never "no host ever resolved and the step passed or extracted something"

run wrong 0 bad 0 bad
refuses wrong "an archive with the wrong SHA-256 passed or reached tar"

run elsewhere "$forever" good 0 bad
refuses elsewhere "another host's archive with the wrong SHA-256 passed or reached tar"

if (( fails > 0 )); then
    echo "oracle-download-outage.sh: $fails check(s) failed" >&2
    exit 1
fi
echo "PASS  the oracle download outlives a kernel.org outage, and only the pinned archive passes"

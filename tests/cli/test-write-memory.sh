# The CLI must consume all 100 MB before it can refuse the write, without
# keeping that payload in memory. An absent image makes both cases independent
# of the fixture and excludes filesystem allocation from the measurement.
source "$(dirname "$0")/lib.sh"

# Windows has no resource module; the kernel keeps a process's peak working set
# until its last handle closes, so it is asked for that instead.
if ! python3 -I -c 'import sys
if sys.platform == "win32":
    import ctypes
else:
    import resource'; then
    fail "peak RSS measurement requires python3 with the resource module, or ctypes on Windows"
    finish
fi

# The host's own words for a file that is not there.
no_such_file='no such file'
if command -v cygpath >/dev/null 2>&1; then no_such_file='cannot find the file'; fi
for mode in write write-at; do
    args=(write /file)
    if [ "$mode" = write-at ]; then args=(write --at 0 /file); fi
    : >"$SANDBOX/rss"
    # Run one child per measurement. Its stdin and output streams stay
    # connected to the surrounding pipeline and redirects.
    head -c 100000000 /dev/zero |
        python3 -I -c '
import shutil
import subprocess
import sys

if sys.platform not in ("linux", "darwin", "win32"):
    sys.exit(f"no peak RSS measurement for {sys.platform}")

if sys.platform == "win32":
    import ctypes
    from ctypes import wintypes

    class Counters(ctypes.Structure):  # PROCESS_MEMORY_COUNTERS
        _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
            (name, ctypes.c_size_t)
            for name in ("peak", "now", "a", "b", "c", "d", "e", "f")
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    query = kernel32.K32GetProcessMemoryInfo
    query.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
    query.restype = wintypes.BOOL
    # CreateProcess adds .exe only to a name without a dot; fs.xfs has one.
    program = shutil.which(sys.argv[2] + ".exe") or sys.argv[2]
    result = subprocess.Popen([program] + sys.argv[3:])
    result.wait()
    counters = Counters(cb=ctypes.sizeof(Counters))
    if not query(int(result._handle), ctypes.byref(counters), counters.cb):
        raise ctypes.WinError(ctypes.get_last_error())
    peak_kib = counters.peak // 1024
else:
    import resource

    result = subprocess.run(sys.argv[2:])
    peak_kib = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    if sys.platform == "darwin":
        peak_kib //= 1024  # macOS reports bytes, Linux reports KiB.
with open(sys.argv[1], "w") as rss:
    print(peak_kib, file=rss)
status = result.returncode
sys.exit(status if status >= 0 else 128 - status)
' "$SANDBOX/rss" fs.xfs "$SANDBOX/absent" "${args[@]}" >"$SANDBOX/out" 2>"$SANDBOX/err"
    pipeline=("${PIPESTATUS[@]}")
    peak_kib="$(<"$SANDBOX/rss")"
    check "$mode consumes the full input" test "${pipeline[0]}" -eq 0
    check "$mode refuses the absent image" test "${pipeline[1]}" -eq 1
    check "$mode names the absent image" grep -qi "$no_such_file" "$SANDBOX/err"
    check "$mode peak RSS is under 32 MiB (measured ${peak_kib} KiB)" test "${peak_kib:-0}" -lt 32768
    check "$mode measured nonzero peak RSS" test "${peak_kib:-0}" -gt 0
done

# Exercise the streamed write path without a prebuilt fixture.
img="$SANDBOX/image"
mkfs.xfs --size 335544320 -d agcount=4 "$img" >"$SANDBOX/out" 2>"$SANDBOX/err"
status=$?
check "prepare a v5 image ($(cat "$SANDBOX/err"))" test "$status" -eq 0
head -c 262147 /dev/urandom >"$SANDBOX/input"
head -c 262147 "$SANDBOX/input" | fs.xfs "$img" write /file >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "create writes across buffer boundaries" '.result == "created" and .bytes == 262147' "$SANDBOX/out"
check "all created bytes read back" cmp -s "$SANDBOX/input" <(fs.xfs "$img" read /file)
check "the created file occupies one extent" test "$(fs.xfs "$img" stat /file | jq -r '.xfs.nextents')" = 1

fs.xfs "$img" write /empty </dev/null >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "empty stdin creates an empty file" '.result == "created" and .bytes == 0' "$SANDBOX/out"
fs.xfs "$img" write /empty <"$SANDBOX/input" >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "filling the empty file writes the entire input" '.result == "filled" and .bytes == 262147' "$SANDBOX/out"
check "all bytes of the fill read back" cmp -s "$SANDBOX/input" <(fs.xfs "$img" read /empty)

head -c 262147 /dev/urandom >"$SANDBOX/replacement"
fs.xfs "$img" write /file <"$SANDBOX/replacement" >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "same-length input overwrites in place" '.result == "overwritten" and .bytes == 262147' "$SANDBOX/out"
check "all bytes of the overwrite read back" cmp -s "$SANDBOX/replacement" <(fs.xfs "$img" read /file)

head -c 262144 "$SANDBOX/input" | fs.xfs "$img" write --at 3 /file >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "unaligned write --at spans multiple chunks" '.at == 3 and .bytes == 262144' "$SANDBOX/out"
{ head -c 3 "$SANDBOX/replacement"; head -c 262144 "$SANDBOX/input"; } >"$SANDBOX/expected"
check "write --at preserves the prefix and writes the full range" \
    cmp -s "$SANDBOX/expected" <(fs.xfs "$img" read /file)
check "copy before testing the out-of-range refusal" copy_image "$img" "$SANDBOX/before.img"
printf xx | fs.xfs "$img" write --at 262146 /file >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "write --at refuses past EOF" '.code == 3 and (.error | contains("past the end"))' "$SANDBOX/err"
check "the range refusal leaves the image byte-identical" cmp -s "$img" "$SANDBOX/before.img"
printf x | fs.xfs "$img" write /file >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "write refuses a shorter replacement" '.code == 3 and (.error | contains("shorter"))' "$SANDBOX/err"
{ cat "$SANDBOX/input"; printf x; } | fs.xfs "$img" write /file >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "write refuses a longer replacement" '.code == 3 and (.error | contains("grow the file"))' "$SANDBOX/err"
check "the size refusals leave the image byte-identical" cmp -s "$img" "$SANDBOX/before.img"
fs.xfs "$img" write --at 262147 /file </dev/null >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "empty write --at at EOF succeeds" '.at == 262147 and .bytes == 0' "$SANDBOX/out"
check "empty write --at leaves the image byte-identical" cmp -s "$img" "$SANDBOX/before.img"

head -c 335544320 /dev/zero | fs.xfs "$img" write /no-room >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "a full-volume write is refused" '.code == 1 and (.error | contains("no space left"))' "$SANDBOX/err"
fs.xfs "$img" ls / >"$SANDBOX/ls" 2>"$SANDBOX/err"
jq_check "a refused write leaves the directory entries as they were" \
    'map(.name) | sort == ["empty", "file"]' "$SANDBOX/ls"
check "the log is clean after the refusal" test "$(fs.xfs "$img" get dirty --text)" = false

# Eight 31-byte names leave room for a one-byte entry in the short-form
# directory without allocating a directory block.
short="$SANDBOX/short-form"
mkfs.xfs --size 335544320 "$short" >"$SANDBOX/out" 2>"$SANDBOX/err"
check "prepare short-form directory image" test $? -eq 0
for n in 1 2 3 4 5 6 7 8; do
    fs.xfs "$short" write "/123456789012345678901234567890$n" </dev/null >/dev/null 2>"$SANDBOX/err"
    check "create short-form entry $n" test $? -eq 0
done
fs.xfs "$short" stat / >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "the first eight names occupy the inline directory" \
    '.xfs.format == "local" and .size == 318' "$SANDBOX/out"
printf x | fs.xfs "$short" write /x >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "create the one-byte file" '.result == "created" and .bytes == 1' "$SANDBOX/out"
check "the one-byte file reads back" test "$(fs.xfs "$short" read /x)" = x
fs.xfs "$short" stat / >"$SANDBOX/out" 2>"$SANDBOX/err"
jq_check "creating /x keeps the directory inline" \
    '.xfs.format == "local" and .size == 327' "$SANDBOX/out"

printf -v too_long '%0256d' 0
printf x | fs.xfs "$short" write "/$too_long" >"$SANDBOX/out" 2>"$SANDBOX/err"
check "a 256-byte name is refused with the quoted component" \
    jq -e --arg quoted "\"$too_long\"" \
    '.code == 3 and (.error | contains($quoted + " is not a name"))' "$SANDBOX/err" >/dev/null

finish

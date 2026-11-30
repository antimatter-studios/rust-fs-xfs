#!/usr/bin/env python3
"""The SHA-256 of every fixture, written where they are built, checked where
they are unpacked.

    fixture-digests.py write DIR OUT        digest every file under DIR
    fixture-digests.py check DIR MANIFEST   refuse a file that differs

The fixtures job builds .vm-share in the guest, packs it with `tar --sparse`
and uploads it; every job that reads it unpacks it again. A sparse round
trip is what keeps two dozen 400-500 MiB images, almost all holes, from
filling a runner's disk with zeros, and it is also a place where an image
could change without anyone seeing it. The manifest is the proof that what a
job tests is byte for byte what the guest made.

The manifest is `sha256sum`'s format, `<hex>  ./<path>`, one line per
regular file, sorted. Both commands print one line: how many files, their
size, and how much of it is on disk, so a log shows that the holes survived.

`check` fails naming every file whose digest differs and every file the
manifest lists that is not there. A file the manifest does not list is
counted and named, and does not fail the check: it was not unpacked, so it
is not this proof's to judge.
"""
import errno
import hashlib
import os
import sys

PIECE = 1 << 20
ZEROS = memoryview(bytes(PIECE))


def files(root):
    found = []
    for top, dirs, names in os.walk(root):
        dirs.sort()
        for name in names:
            path = os.path.join(top, name)
            if os.path.isfile(path) and not os.path.islink(path):
                found.append("./" + os.path.relpath(path, root).replace(os.sep, "/"))
    return sorted(found)


def extents(fd, size):
    """(start, end) of each run of data in an open file; the rest is holes.

    One run, the whole file, where the filesystem cannot say."""
    if not hasattr(os, "SEEK_DATA"):
        yield 0, size
        return
    at = 0
    while at < size:
        try:
            start = os.lseek(fd, at, os.SEEK_DATA)
            end = os.lseek(fd, start, os.SEEK_HOLE)
        except OSError as e:
            if e.errno == errno.ENXIO:  # nothing but a hole from `at` on
                return
            if at == 0 and e.errno in (errno.EINVAL, errno.ENOTSUP):
                yield 0, size
                return
            raise
        yield start, min(end, size)
        at = end


def zeros(h, length):
    while length > 0:
        n = min(length, PIECE)
        h.update(ZEROS[:n])
        length -= n


def digest(path):
    """The SHA-256 of the file's bytes, reading only what is on disk.

    A hole is hashed from a buffer of zeros. Reading it instead would pull
    tens of gibibytes of zeros through the page cache, which counts against
    the job's memory."""
    h = hashlib.sha256()
    with open(path, "rb") as f:
        fd = f.fileno()
        size = os.fstat(fd).st_size
        done = 0
        for start, end in extents(fd, size):
            zeros(h, start - done)
            done = start
            while done < end:
                piece = os.pread(fd, min(PIECE, end - done), done)
                if not piece:
                    raise SystemExit(f"fixture-digests: {path} shrank while it was read")
                h.update(piece)
                done += len(piece)
        zeros(h, size - done)
    return h.hexdigest()


def sizes(root, names):
    apparent = allocated = 0
    for name in names:
        st = os.stat(os.path.join(root, name))
        apparent += st.st_size
        allocated += st.st_blocks * 512
    return apparent, allocated


def summary(verb, root, names):
    apparent, allocated = sizes(root, names)
    return (f"fixture-digests: {verb} {len(names)} files in {root}: "
            f"{apparent / 2**30:.2f} GiB, {allocated / 2**20:.0f} MiB on disk")


def write(root, out):
    names = files(root)
    if not names:
        raise SystemExit(f"fixture-digests: {root} holds no files")
    lines = [f"{digest(os.path.join(root, n))}  {n}\n" for n in names]
    with open(out, "w", encoding="utf-8") as f:
        f.writelines(lines)
    print(summary("digested", root, names))


def read_manifest(path):
    want = {}
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            hexd, sep, name = line.rstrip("\n").partition("  ")
            if not sep or len(hexd) != 64 or not name.startswith("./"):
                raise SystemExit(f"fixture-digests: {path}:{n}: not `<sha256>  ./<path>`")
            want[name] = hexd
    if not want:
        raise SystemExit(f"fixture-digests: {path} lists no files")
    return want


def check(root, manifest):
    want = read_manifest(manifest)
    have = set(files(root))
    missing = sorted(set(want) - have)
    differ = sorted(n for n in sorted(set(want) & have)
                    if digest(os.path.join(root, n)) != want[n])
    extra = sorted(have - set(want))
    for name in missing:
        print(f"fixture-digests: missing {name}", file=sys.stderr)
    for name in differ:
        print(f"fixture-digests: differs {name}", file=sys.stderr)
    for name in extra:
        print(f"fixture-digests: not in the manifest, not judged: {name}")
    if missing or differ:
        raise SystemExit(
            f"fixture-digests: {len(missing)} missing and {len(differ)} different "
            f"of the {len(want)} files {manifest} lists")
    print(summary("every digest matches for", root, sorted(want)))


def main(argv):
    if len(argv) == 3 and argv[0] == "write":
        write(argv[1], argv[2])
        return 0
    if len(argv) == 3 and argv[0] == "check":
        check(argv[1], argv[2])
        return 0
    print(__doc__.split("\n\n")[1], file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

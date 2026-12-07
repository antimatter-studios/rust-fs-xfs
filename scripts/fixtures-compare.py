#!/usr/bin/env python3
"""fixtures-compare.py KEPT FRESH: is a fresh fixtures build the kept one's equal?

Two builds never match byte for byte: every image is formatted with its own
UUID, and each dump beside it carries that UUID, its CRCs and the times it was
made. The whole gate over the fresh build is what judges what those values say
(.github/workflows/fixtures-fresh.yml runs it). This says whether the
reference's record changed where no test looks, so that a change in the
reference cannot hide behind a kept build:

- the same files, and each image the same size, which is the layout the
  builder cut;
- for every text dump, the same field names and the same number of lines, so
  a reference that stops printing a field, or prints a new one, is named here.

What is NOT compared is a value. A uuid, a crc, a time or a free-space count
is the build's own, and folding all of them away would also fold away a mkfs
default that changed -- which is one of the things the fresh build exists to
catch, and the tests over it are what catch it. So a value that changed is
named by a failing test over the fresh build, or not at all: this never
mistakes it for an agreement, and never reports a night for one.

Exit 0: the builds agree. Exit 1: names each difference, with its first line.
"""

import re
import sys
import tarfile

# A dump line is `field = value`; the field name is what is compared.
FIELD = re.compile(r"^\s*([A-Za-z0-9_.\-]+)\s*=")


def is_text(name):
    return name.endswith((".sbdump", ".inodedump", ".txt", ".json"))


def is_image(name):
    return name.endswith(".img")


def read(tarball):
    """Each member's size, and the field names of each text dump, per file."""
    sizes, fields = {}, {}
    with tarfile.open(tarball, "r:gz") as tar:
        for member in tar:
            if not member.isfile():
                continue
            # The job packs `.vm-share`, so every member is `./<file>`.
            name = member.name[2:] if member.name.startswith("./") else member.name
            sizes[name] = member.size
            if not is_text(name):
                continue
            text = tar.extractfile(member).read().decode("latin1")
            lines = [line for line in text.splitlines() if line.strip()]
            names = [match.group(1) for line in lines if (match := FIELD.match(line))]
            fields[name] = (len(lines), sorted(set(names)), sorted(names))
    return sizes, fields


def first_difference(kept, fresh):
    """The first name, in sorted order, that only one build holds."""
    gone = set(kept) - set(fresh)
    new = set(fresh) - set(kept)
    if gone:
        return f"- {sorted(gone)[0]}"
    if new:
        return f"+ {sorted(new)[0]}"
    return "- a field only one build prints"


def compare(kept, fresh):
    """Every difference, one line each, and how many records were judged."""
    kept_sizes, kept_fields = kept
    fresh_sizes, fresh_fields = fresh
    differences = []
    for name in sorted(kept_sizes.keys() - fresh_sizes.keys()):
        differences.append(f"{name}: in the kept build only")
    for name in sorted(fresh_sizes.keys() - kept_sizes.keys()):
        differences.append(f"{name}: in the fresh build only")
    judged = 0
    for name in sorted(kept_sizes.keys() & fresh_sizes.keys()):
        if is_image(name):
            judged += 1
            if kept_sizes[name] != fresh_sizes[name]:
                differences.append(
                    f"{name}: {kept_sizes[name]} bytes kept, {fresh_sizes[name]} fresh"
                )
            continue
        if name not in kept_fields:
            continue
        judged += 1
        before, after = kept_fields[name], fresh_fields[name]
        # The line count first: a reference that prints a record twice, once,
        # or not at all moves it, and a field set alone would not say so.
        if before[0] != after[0] or before[1] != after[1]:
            differences.append(f"{name}: {first_difference(before[1], after[1])}")
    return differences, judged


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    differences, judged = compare(read(sys.argv[1]), read(sys.argv[2]))
    for line in differences:
        print(f"fixtures-compare: {line}")
    print(
        f"fixtures-compare: {judged} records judged, {len(differences)} differences"
    )
    return 1 if differences else 0


if __name__ == "__main__":
    sys.exit(main())

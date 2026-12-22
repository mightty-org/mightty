#!/usr/bin/env python3
"""Rewrite the tables in crates/mightty-term/src/width.rs from Unicode data.

Download UnicodeData.txt, EastAsianWidth.txt and
emoji/emoji-variation-sequences.txt from
https://www.unicode.org/Public/<version>/ucd/ into one directory, then:

    python3 scripts/width-tables.py DIRECTORY

Prints what changed. Update the version named in width.rs's comments
by hand.
"""
import re
import sys
from pathlib import Path

WIDTH_RS = Path(__file__).resolve().parent.parent / "crates/mightty-term/src/width.rs"

# Zero-width code points that aren't Mn or Me: Hangul medial and final
# jamo, invisible format characters, tags, and the unassigned rest of
# two blocks of combining marks.
EXTRA_ZERO = [(0x1160, 0x11FF), (0x1AB0, 0x1AFF), (0x200B, 0x200F),
              (0x202A, 0x202E), (0x2060, 0x2064), (0x20D0, 0x20FF),
              (0xD7B0, 0xD7FF), (0xFEFF, 0xFEFF), (0xE0020, 0xE007F)]

# Unassigned code points EastAsianWidth.txt says default to W.
DEFAULT_WIDE = [(0x3400, 0x4DBF), (0x4E00, 0x9FFF), (0xF900, 0xFAFF),
                (0x20000, 0x2FFFD), (0x30000, 0x3FFFD)]


def ranges(points):
    out = []
    for cp in sorted(points):
        if out and out[-1][1] + 1 == cp:
            out[-1][1] = cp
        else:
            out.append([cp, cp])
    return [tuple(r) for r in out]


def expand(rs):
    points = set()
    for lo, hi in rs:
        points.update(range(lo, hi + 1))
    return points


def data_lines(path):
    for line in open(path, encoding="utf-8"):
        line = line.split("#")[0].strip()
        if line:
            yield line


def zero_width(ucd):
    points = set()
    first = None
    for line in data_lines(ucd / "UnicodeData.txt"):
        f = line.split(";")
        cp, name, category = int(f[0], 16), f[1], f[2]
        if name.endswith("First>"):
            first = cp
            continue
        lo = first if name.endswith("Last>") else cp
        first = None
        if category in ("Mn", "Me"):
            points.update(range(lo, cp + 1))
    return points | expand(EXTRA_ZERO)


def wide(ucd):
    points, listed = set(), set()
    for line in data_lines(ucd / "EastAsianWidth.txt"):
        field, value = line.split(";")
        lo, _, hi = field.strip().partition("..")
        span = range(int(lo, 16), int(hi or lo, 16) + 1)
        listed.update(span)
        if value.strip() in ("W", "F"):
            points.update(span)
    return points | (expand(DEFAULT_WIDE) - listed)


def emoji_style(ucd, wide_points):
    points = set()
    for line in data_lines(ucd / "emoji-variation-sequences.txt"):
        seq = line.split(";")[0].split()
        if seq[1:] == ["FE0F"]:
            points.add(int(seq[0], 16))
    return points - wide_points


def body(rs):
    cells = [f"(0x{lo:04X}, 0x{hi:04X})," for lo, hi in rs]
    return "\n".join("    " + " ".join(cells[i:i + 4]) for i in range(0, len(cells), 4))


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    ucd = Path(sys.argv[1])
    wide_points = wide(ucd)
    tables = {
        "ZERO_WIDTH": zero_width(ucd),
        "WIDE": wide_points,
        "EMOJI_STYLE": emoji_style(ucd, wide_points),
    }
    src = WIDTH_RS.read_text()
    for name, points in tables.items():
        pattern = re.compile(rf"(const {name}: &\[\(u32, u32\)\] = &\[\n)(.*?)(\n\];)", re.S)
        match = pattern.search(src)
        old = expand((int(a, 16), int(b, 16))
                     for a, b in re.findall(r"0x([0-9A-F]+), 0x([0-9A-F]+)", match.group(2)))
        added, removed = ranges(points - old), ranges(old - points)
        print(f"{name}: {len(added)} ranges added, {len(removed)} removed")
        for lo, hi in added:
            print(f"  + U+{lo:04X}..U+{hi:04X}")
        for lo, hi in removed:
            print(f"  - U+{lo:04X}..U+{hi:04X}")
        src = src[:match.start(2)] + body(ranges(points)) + src[match.end(2):]
    WIDTH_RS.write_text(src)


if __name__ == "__main__":
    main()

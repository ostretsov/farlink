#!/usr/bin/env python3
"""Fails when a 64-bit Windows program has 32-bit base relocations.

CI (Windows, v0.1.96): both programs crashed at start (0xC0000005). Rust 1.101
uses native thread-local storage on windows-gnu, and GNU ld before 2.44 turns
its offsets into HIGHLOW (32-bit) relocations: Windows then "corrects" them
when it loads the program at a random address, which breaks the code
(https://github.com/rust-lang/rust/issues/168322). A good 64-bit program has
only DIR64 relocations.

Usage: check-windows-relocations.py PROGRAM.exe...
"""

import struct
import sys

HIGHLOW = 3
RELOCATIONS = 5  # index in the PE data directories


def count_highlow(path):
    with open(path, "rb") as f:
        data = f.read()
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[pe : pe + 4] != b"PE\0\0":
        raise ValueError("not a Windows program")
    sections, optional_size = struct.unpack_from("<H12xH", data, pe + 6)
    optional = pe + 24
    if struct.unpack_from("<H", data, optional)[0] != 0x20B:
        raise ValueError("not a 64-bit program")
    rva, size = struct.unpack_from("<II", data, optional + 112 + 8 * RELOCATIONS)
    for i in range(sections):
        at = optional + optional_size + 40 * i
        _, start, raw_size, raw = struct.unpack_from("<IIII", data, at + 8)
        if start <= rva < start + raw_size:
            pos = raw + rva - start
            break
    else:
        raise ValueError("no relocation table")
    end, found = pos + size, 0
    while pos + 8 <= end:
        _, block = struct.unpack_from("<II", data, pos)
        if block < 8:
            break
        entries = struct.unpack_from(f"<{(block - 8) // 2}H", data, pos + 8)
        found += sum(e >> 12 == HIGHLOW for e in entries)
        pos += block
    return found


def main(paths):
    if not paths:
        sys.exit(__doc__)
    bad = False
    for path in paths:
        try:
            n = count_highlow(path)
        except (OSError, ValueError, struct.error) as e:
            print(f"::error::{path}: {e}")
            bad = True
            continue
        if n:
            print(f"::error::{path} would crash at start: {n} 32-bit relocations (Rust 1.101+ needs GNU ld 2.44+)")
            bad = True
        else:
            print(f"{path}: relocations fine")
    sys.exit(bad)


if __name__ == "__main__":
    main(sys.argv[1:])

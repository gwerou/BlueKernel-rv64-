#!/usr/bin/env python3
# -*- coding: utf-8 -*-
# Copyright (c) 2026 vivo Mobile Communication Co., Ltd.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#       http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
"""Pack an initramfs archive in the Linux `newc` cpio format.

The kernel's `initramfs` module unpacks this archive into the tmpfs root at
boot and starts `/init` from that filesystem, the same way Linux boots from a
built-in initramfs (`CONFIG_INITRAMFS_SOURCE`). Every file the image should
carry is listed once here, so adding a system component later is one more
`--file /bin/<name>=<build output>` entry; no kernel change is needed.

The archive is self-contained (no `cpio` host tool) and reproducible: inode
numbers are assigned in emission order and owner, timestamps and device
numbers are fixed constants.

Usage:
  gen_initramfs.py --output initramfs.cpio \\
      --dir /bin --file /init=/path/to/shell_user
"""

import argparse
import os
import stat
import sys

NEWC_MAGIC = b"070701"
HEADER_SIZE = 110
TRAILER = "TRAILER!!!"
MODE_DIR = 0o040000
MODE_REG = 0o100000


def align4(length):
    return (length + 3) & ~3


def parse_file_arg(arg):
    arc, sep, host = arg.partition("=")
    if not sep or not arc or not host:
        raise argparse.ArgumentTypeError(
            f"expected ARCPATH=HOSTPATH, got {arg!r}")
    return arc, host


def normalize(arc):
    """Turn an archive path into its canonical relative form.

    Returns None for the root directory itself (".", "/", "./").
    """
    path = arc.strip("/")
    while path.startswith("./"):
        path = path[2:]
    parts = [part for part in path.split("/") if part and part != "."]
    if any(part == ".." for part in parts):
        raise ValueError(f"unsupported path component in {arc!r}")
    return "/".join(parts) or None


def collect_entries(args):
    """Return ordered [(kind, name, mode, data)] with parents first."""
    dirs = {}
    files = {}
    for raw in args.dir:
        name = normalize(raw)
        if name is None:
            continue
        dirs[name] = MODE_DIR | 0o755
    for raw_arc, host in args.file:
        name = normalize(raw_arc)
        if name is None:
            raise ValueError(
                f"cannot place a file at the archive root: {raw_arc!r}")
        st = os.stat(host)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"not a regular file: {host}")
        perms = 0o755 if st.st_mode & 0o111 else 0o644
        files[name] = (MODE_REG | perms, host)
        parent = name.rsplit("/", 1)[0] if "/" in name else None
        while parent:
            dirs.setdefault(parent, MODE_DIR | 0o755)
            parent = parent.rsplit("/", 1)[0] if "/" in parent else None

    for name in files:
        if name in dirs:
            raise ValueError(f"path is both a directory and a file: {name}")

    entries = []
    for name in sorted(dirs, key=lambda p: (p.count("/"), p)):
        entries.append(("dir", name, dirs[name], b""))
    for name in sorted(files):
        mode, host = files[name]
        with open(host, "rb") as handle:
            entries.append(("file", name, mode, handle.read()))
    return entries


def emit(buf, ino, mode, name, data):
    name_bytes = name.encode() + b"\0"
    fields = (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(name_bytes), 0)
    buf.extend(NEWC_MAGIC)
    for value in fields:
        buf.extend(b"%08X" % value)
    buf.extend(name_bytes)
    buf.extend(b"\0" * (align4(len(buf)) - len(buf)))
    buf.extend(data)
    buf.extend(b"\0" * (align4(len(buf)) - len(buf)))


def build_archive(entries):
    buf = bytearray()
    ino = 1
    for _, name, mode, data in entries:
        emit(buf, ino, mode, name, data)
        ino += 1
    emit(buf, ino, 0, TRAILER, b"")
    return bytes(buf)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Pack a Linux newc cpio initramfs archive")
    parser.add_argument("--output",
                        required=True,
                        help="archive path to write")
    parser.add_argument("--dir",
                        action="append",
                        default=[],
                        help="archive directory to create, e.g. /bin")
    parser.add_argument("--file",
                        action="append",
                        default=[],
                        type=parse_file_arg,
                        help="ARCPATH=HOSTPATH pair for a file to pack")
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    archive = build_archive(collect_entries(args))
    out_dir = os.path.dirname(args.output)
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    with open(args.output, "wb") as handle:
        handle.write(archive)
    return 0


if __name__ == "__main__":
    sys.exit(main())
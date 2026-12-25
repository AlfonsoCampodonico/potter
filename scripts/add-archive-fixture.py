#!/usr/bin/env python3
"""Writes the archives of fixtures/dockerfile/add-archive: what `ADD <local archive>` meets in the wild and
the corners where extractors differ. Usage: scripts/add-archive-fixture.py (needs the zstd command)"""

import bz2
import gzip
import io
import lzma
import os
import subprocess
import tarfile

OUT = os.path.join(os.path.dirname(__file__), "../fixtures/dockerfile/add-archive")


def tar(entries, fmt=tarfile.GNU_FORMAT):
    """A tar of (type, name, extra): `extra` is a file's data, a link's target or a device's numbers."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=fmt) as t:
        for kind, name, extra, mode, owner in entries:
            i = tarfile.TarInfo(name)
            i.type, i.mode, (i.uid, i.gid), i.mtime = kind, mode, owner, 1700000000
            data = None
            if kind == tarfile.REGTYPE:
                data = extra.encode()
                i.size = len(data)
            elif kind in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                i.linkname = extra
            elif kind in (tarfile.CHRTYPE, tarfile.BLKTYPE):
                i.devmajor, i.devminor = extra
            t.addfile(i, io.BytesIO(data) if data is not None else None)
    return buf.getvalue()


def f(name, data, mode=0o644, owner=(1000, 1001)):
    return (tarfile.REGTYPE, name, data, mode, owner)


def d(name, mode=0o755, owner=(1000, 1001)):
    return (tarfile.DIRTYPE, name, None, mode, owner)


def sym(name, to):
    return (tarfile.SYMTYPE, name, to, 0o777, (1000, 1001))


def link(name, to, mode=0o644):
    return (tarfile.LNKTYPE, name, to, mode, (1000, 1001))


def write(name, data):
    with open(os.path.join(OUT, name), "wb") as out:
        out.write(data)


release = tar(
    [
        d("app-1.0/", 0o750),
        f("app-1.0/bin/app", "#!/bin/sh\n", 0o755),
        f("app-1.0/setuid", "s", 0o4755),
        sym("app-1.0/current", "bin/app"),
        link("app-1.0/hard", "app-1.0/setuid", 0o4755),
        d("app-1.0/tmp", 0o1777),
        f("app-1.0/" + "long/" * 30 + "name", "deep"),
    ]
)
write("release.tar.gz", gzip.compress(release, mtime=0))
write("release.tar.bz2", bz2.compress(release))
write("release.tar.xz", lzma.compress(release))
write("release.tar.zst", subprocess.run(["zstd", "-q", "-c"], input=release, stdout=subprocess.PIPE, check=True).stdout)
write("no-suffix", tar([f("data", "by content"), d("./", 0o700), f("./dotted", "x")], tarfile.PAX_FORMAT))
write("not-really.tar.gz", b"plain text\n")
write("gzipped-text.gz", gzip.compress(b"not a tar\n", mtime=0))
write(
    "corners.tar",
    tar(
        [
            # Nothing leaves the destination here: BuildKit clamps such names and symlinks to it, the
            # Docker engine refuses them.
            f("/absolute", "inside"),
            f("real/a", "a"),
            sym("linked", "real"),
            f("linked/b", "through a symlink"),
            f("twice", "first"),
            link("kept", "twice"),
            f("twice", "second"),
            d("was-dir", 0o700),
            f("was-dir/gone", "gone"),
            f("was-dir", "a file now"),
            f("was-file", "a file"),
            d("was-file", 0o711),
            f("was-file/in", "in"),
            d("merged", 0o700),
            f("merged/a", "a"),
            d("merged", 0o755),
            sym("odd-target", "./a//b/"),
            sym("dangling", "/nowhere/at/all"),
            (tarfile.FIFOTYPE, "pipe", None, 0o600, (0, 0)),
            (tarfile.CHRTYPE, "null", (1, 3), 0o666, (0, 0)),
            f("implied/parents/f", "x", owner=(5, 6)),
        ]
    ),
)
write("image.tar", tar([d("lib"), f("lib/old", "o"), sym("link", "lib"), d("opt"), f("opt/f", "f")]))
write(
    "over.tar",
    tar([d("lib", 0o711), f("lib/new", "n"), f("link/f", "through the image's symlink"), f("opt", "a file over a directory")]),
)
write("again.tar", tar([f("lib", "x"), d("lib", 0o750), f("lib/only", "o")]))

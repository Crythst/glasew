#!/usr/bin/env python3
"""Build a deterministic source tarball for the glasew AUR release package.

Output: dist/glasew-<version>.tar.gz
After bumping Cargo.toml's version, run this script and refresh the checksum in
packaging/aur/glasew/PKGBUILD (for example with `updpkgsums` in that directory).
"""
import gzip
import hashlib
import os
import re
import shutil
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FILES = ["Cargo.toml", "Cargo.lock", "src", "tests", "examples", "README.md", "LICENSE", ".gitignore"]
FIXED_MTIME = 1766000000


def main() -> int:
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', cargo, re.M)
    if not match:
        print("could not read package version from Cargo.toml", file=sys.stderr)
        return 1
    version = match.group(1)
    dist = ROOT / "dist"
    dist.mkdir(exist_ok=True)
    out = dist / f"glasew-{version}.tar.gz"

    stage = Path(tempfile.mkdtemp(prefix="glasew-stage-"))
    try:
        top = stage / f"glasew-{version}"
        top.mkdir()
        for name in FILES:
            src = ROOT / name
            if not src.exists():
                continue
            dst = top / name
            if src.is_dir():
                shutil.copytree(
                    src, dst, ignore=shutil.ignore_patterns("build", "*.class", ".gradle")
                )
            else:
                shutil.copy2(src, dst)

        entries = []
        dirs = set()
        for base, subdirs, files in os.walk(top):
            subdirs.sort()
            files.sort()
            for file in files:
                path = Path(base) / file
                rel = path.relative_to(stage).as_posix()
                entries.append((rel, path))
                parent = Path(rel).parent
                while parent.as_posix() not in ("", "."):
                    dirs.add(parent.as_posix())
                    parent = parent.parent
        entries.sort(key=lambda item: item[0])

        with open(out, "wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz:
                with tarfile.open(fileobj=gz, mode="w|") as tf:
                    for rel in sorted(dirs):
                        info = tf.gettarinfo(str(stage / rel), arcname=rel)
                        info.uid = info.gid = 0
                        info.uname = info.gname = "root"
                        info.mtime = FIXED_MTIME
                        info.type = tarfile.DIRTYPE
                        info.mode = 0o755
                        tf.addfile(info)
                    for rel, path in entries:
                        info = tf.gettarinfo(str(path), arcname=rel)
                        info.uid = info.gid = 0
                        info.uname = info.gname = "root"
                        info.mtime = FIXED_MTIME
                        info.mode = 0o755 if os.access(path, os.X_OK) else 0o644
                        with open(path, "rb") as fh:
                            tf.addfile(info, fh)
    finally:
        shutil.rmtree(stage)

    digest = hashlib.sha256(out.read_bytes()).hexdigest()
    print(f"{out.relative_to(ROOT)}  ({out.stat().st_size} bytes)")
    print(f"sha256: {digest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

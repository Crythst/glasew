#!/usr/bin/env bash
# Build the AUR package locally without requiring the upstream release URL.
#
#   ./packaging/aur/test-local.sh            # test `glasew`
#   ./packaging/aur/test-local.sh glasew-git # test `glasew-git`
#
# Requires: base-devel, git, cargo/rust (rustup or extra/rust).
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
pkg=${1:-glasew}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$here/$pkg/PKGBUILD" "$work/PKGBUILD"

if [[ "$pkg" == "glasew" ]]; then
  # Use the exact release tarball from dist/ while keeping its checksum.
  if [[ ! -f "$repo/dist/glasew-0.1.0.tar.gz" ]]; then
    python3 "$here/make-tarball.py"
  fi
  python3 - "$work/PKGBUILD" "$repo" <<'PY'
import sys
from pathlib import Path
pkgbuild = Path(sys.argv[1])
repo = Path(sys.argv[2]).resolve()
text = pkgbuild.read_text()
old = 'source=("${pkgname}-${pkgver}.tar.gz::${url}/releases/download/v${pkgver}/${pkgname}-${pkgver}.tar.gz")'
new = f'source=("${{pkgname}}-${{pkgver}}.tar.gz::file://{repo}/dist/${{pkgname}}-${{pkgver}}.tar.gz")'
if old not in text:
    raise SystemExit("unexpected source line in PKGBUILD")
pkgbuild.write_text(text.replace(old, new))
PY
else
  # glasew-git: create a temporary local git repository from the working tree.
  gitdir="$work/git-src"
  mkdir -p "$gitdir"
  (cd "$repo" && cp -a Cargo.toml Cargo.lock src tests examples README.md LICENSE .gitignore "$gitdir/")
  (
    cd "$gitdir"
    git init -q
    git add -A
    git -c user.name="glasew test" -c user.email="test@example.invalid" commit -qm "local test snapshot"
  )
  python3 - "$work/PKGBUILD" "$gitdir" <<'PY'
import sys
from pathlib import Path
pkgbuild = Path(sys.argv[1])
gitdir = Path(sys.argv[2]).resolve()
text = pkgbuild.read_text()
old = 'source=("glasew::git+${url}.git")'
new = f'source=("glasew::git+file://{gitdir}")'
if old not in text:
    raise SystemExit("unexpected source line in PKGBUILD")
pkgbuild.write_text(text.replace(old, new))
PY
fi

cd "$work"
makepkg --nodeps --noconfirm -f
ls -lh "$work"/*.pkg.tar.*

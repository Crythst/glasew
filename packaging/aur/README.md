# AUR packaging for glasew

This directory contains ready-to-submit AUR packaging files:

```
packaging/aur/
├── glasew/          # stable source release package (builds dist/glasew-0.1.0.tar.gz)
│   ├── PKGBUILD
│   └── .SRCINFO
├── glasew-git/      # VCS package tracking the upstream git repository
│   ├── PKGBUILD
│   └── .SRCINFO
├── make-tarball.py  # build deterministic dist/glasew-<version>.tar.gz
└── test-local.sh    # local makepkg test without upstream hosting
```

## Current release

- Package version: `0.1.0-1`
- Source tarball: `dist/glasew-0.1.0.tar.gz`
- SHA-256: `d09b60320f7270b0151d5f4f6f172e97f851f83d5462d28b9cb495e620e8e251`
- Runtime dependencies: `glibc`
- Build dependency: `rust` (provides `cargo` / `rustc` on Arch)
- Optional dependency: `jdk-openjdk` (JDK 25/27 recommended for Minecraft 26.x)

## Before publishing to AUR

The PKGBUILDs use the GitHub coordinates `Crythst/glasew`:

```bash
url="https://github.com/Crythst/glasew"
```

The repository and `v0.1.0` release are published at
<https://github.com/Crythst/glasew/releases>. Before submitting to AUR or
bumping a release:

1. Make sure the release asset `glasew-0.1.0.tar.gz` is uploaded to the
   `v0.1.0` GitHub release. The checksum in `glasew/PKGBUILD` matches this exact
   tarball.
   - If you change the source tree or release assets, regenerate the tarball
     and update the checksum with `updpkgsums` in `packaging/aur/glasew/`.
2. For `glasew-git`, the `source` line tracks the upstream git repository;
   `sha256sums` is already `SKIP`.
3. Regenerate `.SRCINFO` after any PKGBUILD change:
   ```bash
   cd packaging/aur/glasew && makepkg --printsrcinfo > .SRCINFO
   cd ../glasew-git && makepkg --printsrcinfo > .SRCINFO
   ```

### Submitting to AUR

```bash
# One-time SSH key setup on accounts.archlinux.org is required.
git clone ssh://aur@aur.archlinux.org/glasew.git
cp packaging/aur/glasew/PKGBUILD packaging/aur/glasew/.SRCINFO glasew/
cd glasew
git add PKGBUILD .SRCINFO
git commit -m "Initial import: glasew 0.1.0-1"
git push

# Optional VCS package
git clone ssh://aur@aur.archlinux.org/glasew-git.git
cp packaging/aur/glasew-git/PKGBUILD packaging/aur/glasew-git/.SRCINFO glasew-git/
cd glasew-git
git add PKGBUILD .SRCINFO
git commit -m "Initial import: glasew-git"
git push
```

## Local testing

Test the exact release PKGBUILD against the local tarball without waiting for
GitHub hosting:

```bash
./packaging/aur/test-local.sh
./packaging/aur/test-local.sh glasew-git
```

The script copies the PKGBUILD into a temporary directory, replaces `source`
with `file://.../dist/glasew-<version>.tar.gz` (keeping the real checksum) or a
temporary local git repository, and runs `makepkg --nodeps`.

The package can also be inspected with:

```bash
namcap packaging/aur/glasew/PKGBUILD
namcap glasew-0.1.0-1-x86_64.pkg.tar.zst
```

## Release process for new versions

1. Update `version` in `Cargo.toml` and `pkgver` / `sha256sums` in
   `packaging/aur/glasew/PKGBUILD`.
2. Rebuild the source tarball:
   ```bash
   python3 packaging/aur/make-tarball.py
   ```
3. Put the printed SHA-256 into `sha256sums` (or run `updpkgsums`).
4. Regenerate `.SRCINFO` for both packages and test with
   `./packaging/aur/test-local.sh`.
5. Create/upload the matching GitHub Release assets (source tarball, Linux
   x86_64 binary and `SHA256SUMS`).

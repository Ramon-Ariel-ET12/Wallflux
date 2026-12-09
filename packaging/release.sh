#!/bin/sh
# Build the two assets of a Wallflux release and refresh the packaging metadata.
#
# Usage: packaging/release.sh      (from a clean checkout, after tagging)
#
# Produces, next to the PKGBUILD:
#   wallflux-$pkgver.tar.gz   git archive of the tag (deterministic)
#   vendor-$pkgver.tar.xz     cargo vendor of the same tree
# and rewrites the PKGBUILD checksums plus .SRCINFO. Attach both tarballs to the
# GitHub release, then commit PKGBUILD and .SRCINFO to the AUR repository.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
srcdir=packaging/aur

pkgver=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$pkgver" ] || {
    echo "release: cannot read the workspace version from Cargo.toml" >&2
    exit 1
}
tag="v$pkgver"

if [ -n "$(git status --porcelain)" ]; then
    echo "release: working tree is dirty; commit before building release assets" >&2
    exit 1
fi
git rev-parse -q --verify "refs/tags/$tag" >/dev/null || {
    echo "release: tag $tag does not exist (git tag -a $tag -m \"$pkgver\")" >&2
    exit 1
}

src="$srcdir/wallflux-$pkgver.tar.gz"
vendor="$srcdir/vendor-$pkgver.tar.xz"

# `.gitattributes` marks packaging/aur export-ignore: the PKGBUILD must not be
# inside the tree whose checksum it carries.
git archive --format=tar.gz --prefix="wallflux-$pkgver/" -o "$src" "$tag"

# Every crate from Cargo.lock, so build() and check() run with --offline.
# xz keeps the asset at ~7 MB instead of ~16 MB for gzip.
rm -rf vendor
cargo vendor --locked --versioned-dirs vendor >/dev/null
tar --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner \
    -cf - vendor | xz -9 -T0 > "$vendor"
rm -rf vendor

(cd "$srcdir" && updpkgsums && makepkg --printsrcinfo > .SRCINFO)

echo
sha256sum "$src" "$vendor"
echo
echo "Attach both files to the GitHub release $tag, then commit"
echo "$srcdir/PKGBUILD and $srcdir/.SRCINFO to the AUR repository."

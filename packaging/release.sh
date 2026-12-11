#!/bin/sh
# Build the wallflux-bin asset and refresh the packaging metadata.
#
# Usage:
#   packaging/release.sh          tagged release: refuses a dirty tree and
#                                 requires the tag, builds from it, updates
#                                 the wallflux-bin checksum (checksums belong
#                                 to the published bytes)
#   packaging/release.sh --dev    build the asset from this checkout (CI and
#                                 local smoke tests); same layout, no tag
#
# Produces packaging/aur/wallflux-bin/wallflux-$pkgver-x86_64.tar.zst with the
# prebuilt /usr tree (bin/, lib/, share/) and regenerates both .SRCINFO files.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
srcdir=packaging/aur
mode=release
case "${1:-}" in
    --dev) mode=dev ;;
    "") ;;
    *)
        echo "release: unknown argument '$1' (only --dev is accepted)" >&2
        exit 2
        ;;
esac

die() {
    echo "release: $*" >&2
    exit 1
}

pkgver=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$pkgver" ] || die "cannot read the workspace version from Cargo.toml"
tag="v$pkgver"

tmp=$(mktemp -d)
stage="$tmp/stage"
# shellcheck disable=SC2064
trap "rm -rf '$tmp'" EXIT INT TERM

if [ "$mode" = release ]; then
    [ -z "$(git status --porcelain)" ] \
        || die "working tree is dirty; commit before building release assets"
    git rev-parse -q --verify "refs/tags/$tag" >/dev/null \
        || die "tag $tag does not exist (git tag -a $tag -m \"$pkgver\")"
    echo "release: extracting $tag"
    git archive --format=tar --prefix=src/ "$tag" | tar -x -C "$tmp"
    work="$tmp/src"
else
    echo "release: building from the working tree"
    work="$root"
fi

[ -f "$work/Cargo.toml" ] || die "no Cargo.toml in $work"
grep -q "^version = \"$pkgver\"" "$work/Cargo.toml" \
    || die "the source tree is not version $pkgver"

echo "release: building the daemon and the CLI"
(
    cd "$work"
    # A stable path in the binaries: the build directory must not leak into
    # panic messages or make the package depend on where it was compiled.
    export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$work=/usr/src/wallflux"
    cargo build --release --locked -p wallflux --features live
)

echo "release: staging the /usr tree"
install -d \
    "$stage/bin" \
    "$stage/lib/systemd/user" \
    "$stage/share/licenses/wallflux" \
    "$stage/share/doc/wallflux/docs" \
    "$stage/share/wallflux/templates"
install -m755 "$work/target/release/wallflux" "$work/target/release/wallfluxd" "$stage/bin/"
install -m644 "$work/packaging/wallflux.service" "$stage/lib/systemd/user/wallflux.service"
install -m644 "$work/LICENSE-MIT" "$stage/share/licenses/wallflux/LICENSE-MIT"
install -m644 "$work/README.md" "$work/packaging/config.toml.example" "$stage/share/doc/wallflux/"
install -m644 "$work/docs/"*.md "$stage/share/doc/wallflux/docs/"
install -m644 "$work/assets/templates/"* "$stage/share/wallflux/templates/"

asset="$srcdir/wallflux-bin/wallflux-$pkgver-x86_64.tar.zst"
echo "release: packing $asset"
# Deterministic archive: sorted names, fixed metadata, no build paths.
(cd "$stage" && tar --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 \
    --numeric-owner -cf - bin lib share | zstd -19 -T0 -q -o "$root/$asset")

# Assertions on the packed layout: a package that installs the wrong tree is
# worse than a failed script.
listing=$(tar --zstd -tf "$asset")
for path in \
    bin/wallflux bin/wallfluxd \
    lib/systemd/user/wallflux.service \
    share/licenses/wallflux/LICENSE-MIT \
    share/doc/wallflux/README.md share/doc/wallflux/config.toml.example \
    share/wallflux/templates/gtk3.css
do
    printf '%s\n' "$listing" | grep -qx "$path" \
        || die "the asset is missing $path"
done
printf '%s\n' "$listing" | grep -q '^share/doc/wallflux/docs/.*\.md$' \
    || die "the asset has no documentation"
"$stage/bin/wallflux" --version | grep -qx "wallflux $pkgver" \
    || die "the built binary does not report version $pkgver"

echo "release: refreshing the packaging metadata"
# `updpkgsums` reads the asset from the package directory, where it was just
# written, so nothing is downloaded.
(cd "$srcdir/wallflux-bin" && updpkgsums && makepkg --printsrcinfo > .SRCINFO)
# A VCS source has no checksum to compute; only regenerate the metadata.
(cd "$srcdir/wallflux-git" && makepkg --printsrcinfo > .SRCINFO)

echo
sha256sum "$asset"
if [ "$mode" = release ]; then
    echo
    echo "Attach the tarball to the release:"
    echo "  gh release create $tag --title $tag $asset"
    echo "  # or, if the release already exists:"
    echo "  gh release upload $tag $asset --clobber"
    echo
    echo "Then commit $srcdir/wallflux-bin/PKGBUILD and both .SRCINFO files,"
    echo "and push."
fi

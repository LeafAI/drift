#!/bin/sh
set -eu
umask 022
format=$1
binary=$2
version=$3
out=$4
dir=$(dirname "$0")
case "$(LC_ALL=C file -b "$binary")" in
    "ELF 64-bit LSB"*x86-64*) arch=x86_64; deb_arch=amd64 ;;
    "ELF 64-bit LSB"*aarch64*) arch=aarch64; deb_arch=arm64 ;;
    *) echo "Expected a Linux x86-64 or ARM64 executable: $binary" >&2; exit 1 ;;
esac
# The packaged musl binary must run without distribution-specific shared libraries.
headers=$(readelf -l "$binary")
if printf '%s\n' "$headers" | grep -q INTERP; then
    echo 'Build a static musl binary for Linux packaging' >&2
    exit 1
fi
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$out"
root=$stage/root
unit=usr/lib/systemd/user
install -Dm755 "$binary" "$root/usr/bin/drift"
install -Dm644 "$dir/drift.service" "$root/$unit/drift.service"
mkdir -p "$root/$unit/default.target.wants"
ln -s ../drift.service "$root/$unit/default.target.wants/drift.service"
install -Dm644 LICENSE "$root/usr/share/doc/drift/LICENSE"
# Use the same hooks for both package formats. An upgrade must not stop the new process.
hook() {
    echo '#!/bin/sh'
    echo "$1"
    echo "set -- $2"
    tail -n +2 "$dir/sessions.sh"
}
case "$format" in
    deb)
        if [ -n "${NIGHTLY:-}" ]; then version="$version~nightly.$NIGHTLY"; fi
        mkdir "$root/DEBIAN"
        cat > "$root/DEBIAN/control" <<EOF
Package: drift
Version: $version
Architecture: $deb_arch
Maintainer: Drift Contributors <noreply@users.noreply.github.com>
Section: utils
Priority: optional
Recommends: systemd, ca-certificates
Description: Drift AI agent with ACP and a web interface
 Runs a loopback ACP server in the signed-in user's systemd session.
EOF
        hook '[ "$1" = configure ] || exit 0' start > "$root/DEBIAN/postinst"
        hook '[ "$1" = remove ] || exit 0' stop > "$root/DEBIAN/prerm"
        chmod 755 "$root/DEBIAN/postinst" "$root/DEBIAN/prerm"
        dpkg-deb --root-owner-group --build "$root" "$out/drift_${version}_$deb_arch.deb"
        ;;
    rpm)
        release=1
        if [ -n "${NIGHTLY:-}" ]; then release="0.nightly.$NIGHTLY"; fi
        hook ':' start > "$stage/post"
        hook '[ "$1" = 0 ] || exit 0' stop > "$stage/preun"
        rpmbuild -bb --target "$arch" --define "_topdir $stage" \
            --define "drift_version $version" --define "drift_release $release" \
            "$dir/drift.spec"
        cp "$stage/RPMS/$arch/"*.rpm "$out/"
        ;;
    *) echo "Expected deb or rpm" >&2; exit 1 ;;
esac

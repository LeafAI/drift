#!/bin/sh
set -eu
binary=$1
out=$(realpath "$2")
version=$3
dir=$(dirname "$0")
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
case "$(LC_ALL=C file -b "$binary")" in
    *x86-64*) arch=x86_64; deb_arch=amd64 ;;
    *aarch64*) arch=aarch64; deb_arch=arm64 ;;
    *) exit 1 ;;
esac
deb="$out/drift_${version}${NIGHTLY:+~nightly.$NIGHTLY}_$deb_arch.deb"
release=1
if [ -n "${NIGHTLY:-}" ]; then release="0.nightly.$NIGHTLY"; fi
rpm="$out/drift-$version-$release.$arch.rpm"
test "$(dpkg-deb -f "$deb" Architecture)" = "$deb_arch"
test "$(rpm -qp --qf '%{ARCH}' "$rpm")" = "$arch"
dpkg-deb -R "$deb" "$stage/deb"
sh -n "$stage/deb/DEBIAN/postinst"
sh -n "$stage/deb/DEBIAN/prerm"
mkdir "$stage/rpm"
rpm2cpio "$rpm" > "$stage/payload"
(cd "$stage/rpm" && cpio -idm < "$stage/payload")
for root in "$stage/deb" "$stage/rpm"; do
    cmp "$binary" "$root/usr/bin/drift"
    test -x "$root/usr/bin/drift"
    unit="$root/usr/lib/systemd/user"
    cmp "$dir/drift.service" "$unit/default.target.wants/drift.service"
    grep -Fx 'ExecStart=/usr/bin/drift acp --listen 127.0.0.1:8765 --stream' "$unit/drift.service"
    grep -Fx 'ConditionUser=!root' "$unit/drift.service"
    grep -Fx 'Restart=always' "$unit/drift.service"
done

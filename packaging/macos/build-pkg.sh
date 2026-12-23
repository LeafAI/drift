#!/bin/sh
set -eu
umask 022

binary=$1
version=$2
output=$3
dir=$(dirname "$0")
label=com.leafai.drift
arch=${4:-$(uname -m)}
case "$arch" in
    aarch64) arch=arm64 ;;
esac
lipo "$binary" -verify_arch "$arch"
plutil -lint "$dir/$label.plist"
sh -n "$dir/postinstall"

stage=$(mktemp -d "${TMPDIR:-/tmp}/drift-pkg.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
root="$stage/root"
mkdir -p "$root/usr/local/bin" "$root/Library/LaunchAgents" "$stage/scripts"
install -m 755 "$binary" "$root/usr/local/bin/drift"
install -m 644 "$dir/$label.plist" "$root/Library/LaunchAgents/"
install -m 755 "$dir/postinstall" "$stage/scripts/"
pkgbuild --root "$root" --install-location / --ownership recommended \
    --identifier "$label" --version "$version" --scripts "$stage/scripts" "$stage/drift.pkg"

# Tell Installer which architecture the native executable supports.
plutil -create xml1 "$stage/requirements.plist"
plutil -insert arch -array "$stage/requirements.plist"
plutil -insert arch.0 -string "$arch" "$stage/requirements.plist"
productbuild --synthesize --product "$stage/requirements.plist" \
    --package "$stage/drift.pkg" "$stage/Distribution"
productbuild --distribution "$stage/Distribution" --package-path "$stage" "$stage/DriftInstaller.pkg"
mv -f "$stage/DriftInstaller.pkg" "$output"
echo "Built $output"

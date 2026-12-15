#!/bin/sh
set -eu
binary=$1
version=$2
out=$3
case "$(LC_ALL=C file -b "$binary")" in
    PE32+*x86-64*) ;;
    *) echo "Expected an x64 Windows executable: $binary" >&2; exit 1 ;;
esac
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$out"
cp "$binary" "$stage/drift.exe"
dir=$(dirname "$0")
cp "$dir/DriftAgent.cs" "$dir/drift.wxs" "$dir/setup.nsi" "$stage/"
(
    cd "$stage"
    mcs -target:winexe -optimize+ -out:DriftAgent.exe DriftAgent.cs
    wixl -a x64 -D "Version=$version" -o Drift.msi drift.wxs
    makensis -V2 setup.nsi
    msiextract -C extracted Drift.msi
    cmp drift.exe extracted/Drift/drift.exe
    cmp DriftAgent.exe extracted/Drift/DriftAgent.exe
)
name="drift-$version-windows-x64"
cp "$stage/drift.exe" "$out/$name.exe"
cp "$stage/Drift.msi" "$out/$name.msi"
cp "$stage/DriftSetup.exe" "$out/$name-setup.exe"

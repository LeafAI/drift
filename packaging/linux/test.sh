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
    grep -Fx 'OOMPolicy=continue' "$unit/drift.service"
    grep -Fx 'ExecStopPost=-/usr/bin/drift notify --service-ended' "$unit/drift.service"
done

# An upgrade leaves a running daemon alone, a first installation starts one, a removal stops it.
mkdir "$stage/bin"
cat > "$stage/bin/loginctl" <<'STUB'
#!/bin/sh
case "$1" in
    list-users) echo "1000 someone yes active" ;;
    show-user) echo active ;;
esac
STUB
cat > "$stage/bin/systemctl" <<'STUB'
#!/bin/sh
echo "$*" >> "$CALLS"
case "$*" in *is-active*) [ "$RUNNING" = yes ] ;; esac
STUB
chmod 755 "$stage/bin/"*
hook_calls() { # running, script, argument
    : > "$stage/calls"
    sed 's|^\[ -d /run/systemd/system \]|true|' "$2" > "$stage/hook"
    CALLS="$stage/calls" RUNNING="$1" PATH="$stage/bin:$PATH" sh "$stage/hook" "$3" >&2
    cat "$stage/calls"
}
rpm -qp --qf '%{POSTIN}' "$rpm" > "$stage/post"
rpm -qp --qf '%{PREUN}' "$rpm" > "$stage/preun"
for hooks in "$stage/deb/DEBIAN/postinst configure $stage/deb/DEBIAN/prerm remove upgrade" \
             "$stage/post 2 $stage/preun 0 1"; do
    # shellcheck disable=SC2086
    set -- $hooks
    calls=$(hook_calls yes "$1" "$2")
    if echo "$calls" | grep -E ' (restart|stop|start) '; then exit 1; fi
    hook_calls no "$1" "$2" | grep -q ' start drift.service'
    hook_calls yes "$3" "$4" | grep -q ' stop drift.service'
    test -z "$(hook_calls yes "$3" "$5")"
done

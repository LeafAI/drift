#!/bin/sh
# Run inside the package manager. Offline installs take effect at next login.
[ -d /run/systemd/system ] || exit 0
command -v loginctl >/dev/null || exit 0
loginctl list-users --no-legend --no-pager 2>/dev/null |
while read -r uid user rest; do
    [ "$uid" -gt 0 ] || continue
    [ "$(loginctl show-user "$uid" -p State --value 2>/dev/null)" = active ] || continue
    manager() { systemctl --user --machine="$user@.host" "$@"; }
    case "$1" in
        start)
            # A running daemon may be in the middle of someone's work: when to restart is theirs.
            if manager daemon-reload && manager is-active --quiet drift.service; then
                echo "Drift: $user's running service keeps the previous version until" \
                    "'systemctl --user restart drift.service'."
            else
                manager start drift.service
            fi ;;
        stop)
            manager stop drift.service ;;
    esac || echo "Drift: could not $1 service for $user. Check systemctl --user at login." >&2
done
exit 0

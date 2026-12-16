#!/usr/bin/env bash
# Runs a command that cannot reach this PC's power: for PhotonVision on a PC, whose page has a
# Reboot Device button.
#
#   guarded.sh <log> <command...>
#
# The command gets its own view of the files: `systemctl`, and so `reboot`, `shutdown`, `poweroff`
# and `halt`, which are links to it, only write their names to <log> and fail; and the sockets that
# systemd and the desktop take such requests on (/run/dbus, /run/systemd, /run/user) are not there.
# The command is not run unless that is so. Needs unprivileged user namespaces, as Gaia's builds do.
set -euo pipefail
[ $# -ge 2 ] || { sed -n '2,12p' "$0" >&2; exit 2; }
log="$(realpath -m "$1")"
shift
exec unshare --user --map-root-user --mount bash -euo pipefail -c '
    log="$1"; shift
    no() { echo "guarded.sh: $1; nothing was run" >&2; exit 125; }
    systemctl="$(realpath "$(command -v systemctl)")"
    for d in /run/dbus /run/systemd /run/user; do
        [ ! -d "$d" ] || mount -t tmpfs -o mode=755 none "$d"
    done
    stub=/run/systemd/stub
    printf "#!/bin/sh\necho \"\${0##*/} \$*\" >> %q\nexit 1\n" "$log" > "$stub"
    chmod 755 "$stub"
    mount --bind "$stub" "$systemctl"
    for name in systemctl reboot shutdown poweroff halt; do
        at="$(command -v "$name")" || continue
        cmp -s "$at" "$stub" || no "$at is still this PC'"'"'s"
    done
    for s in /run/dbus/system_bus_socket /run/systemd/private "/run/user/$(stat -c %u "$stub")/bus" "${XDG_RUNTIME_DIR:-/run/user/none}/bus"; do
        [ ! -e "$s" ] || no "$s is still there"
    done
    unset DBUS_SESSION_BUS_ADDRESS DBUS_SYSTEM_BUS_ADDRESS
    exec "$@"' guarded "$log" "$@"

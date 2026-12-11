#!/bin/sh
# Remove a kit-installed release from the robot and leave the board able to take another.
#
#   sudo ./install/uninstall.sh              # stop + disable, drop `current`, keep the files
#   sudo ./install/uninstall.sh --purge      # also delete the release directories
#
# What it deliberately does NOT do: delete /etc/robot/robotd.toml, /etc/robot/updater.toml or the
# policy set. Those are the robot's own configuration and its trained weights — re-running the
# installer is supposed to pick them up again, and a rescue from a bad package should not cost
# an operator their calibration.
set -eu

PURGE=no
[ "${1:-}" = "--purge" ] && PURGE=yes

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarn:\033[0m %s\n' "$*" >&2; }

[ "$(id -u)" = 0 ] || { echo "run as root: sudo ./install/uninstall.sh" >&2; exit 1; }

say "stopping the daemons this kit can have started"
for unit in robotd.service configd.service mediad.service btd.service padd.service \
            netpadd.service tofd.service nfcd.service; do
    systemctl is-enabled "$unit" >/dev/null 2>&1 || continue
    systemctl disable --now "$unit" 2>/dev/null || warn "could not disable $unit"
    printf '  %s disabled\n' "$unit"
done

say "dropping the current symlink"
if [ -L /opt/robot/daemon/current ]; then
    target="$(readlink /opt/robot/daemon/current)"
    case "$target" in
        bundle-*) rm -f /opt/robot/daemon/current; printf '  removed (was %s)\n' "$target" ;;
        *) warn "current points at $target, which this kit did not install; leaving it alone" ;;
    esac
fi

if [ "$PURGE" = yes ]; then
    say "purging bundle directories"
    for d in /opt/robot/daemon/bundle-*; do
        [ -d "$d" ] || continue
        rm -rf "$d"
        printf '  removed %s\n' "$d"
    done
fi

systemctl daemon-reload 2>/dev/null || true
say "done"
printf '  kept: /etc/robot/robotd.toml, /etc/robot/updater.toml, /opt/robot/policies\n'
printf '  install again:  sudo ./install.sh\n'

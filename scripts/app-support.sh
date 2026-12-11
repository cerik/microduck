#!/bin/sh
# Everything the phone app needs from this robot, in one command.
#
#   sudo ./app-support.sh install                   # from the unpacked bundle; `install.sh --app` calls this
#   sudo /usr/local/sbin/robot-app-support finish   # run by robot-app-support.service after the reboot
#   ./app-support.sh status                         # what the app will see, read-only
#
# What the app needs, and what this does for each:
#
#   video + control on 8443    `mediad` enabled, its binary checked for a GStreamer runtime, and
#                              listening on 0.0.0.0 -- it binds loopback by default, and the app
#                              comes from the LAN. The WebRTC signalling, video and datachannel all
#                              live on that port.
#   `hello`                    `/etc/robot/updater.toml` plus `updaterd`. The app's first call is
#                              `hello`; without updaterd it answers "Updater is not answering" and
#                              the app can only warn about a version it cannot compare.
#   BLE, with pairing          a `btd.service` drop-in adding `--require-pairing`, and `btd`
#                              enabled. `btd` ships pairing-off, which is right for a bench and
#                              wrong for a robot a phone pairs with.
#   wifi the app can configure NetworkManager owns wlan0. `configd` has no other backend, so
#   and an address to show      `net.scan`/`net.connect` fail without it -- and `btd` asks
#                              `configd` for the IPv4 it advertises, which is why a board with no
#                              NetworkManager advertises 0.0.0.0 and the phone has to be told the
#                              address by hand.
#
# The wifi step is the only one that can strand a headless board, so it is staged in `install`
# and finished after the reboot by a oneshot unit: one `sudo reboot`, and no second command to
# remember. The backstop `scripts/migrate-network.sh` arms is what makes that safe -- if wlan0
# has no address 90s after boot it restores netplan by itself.
set -eu

SELF=/usr/local/sbin/robot-app-support
MIGRATE=/usr/local/sbin/robot-migrate-network
HANDOFF=/etc/robot/app.txt
PENDING=/var/lib/robot/app-support.pending
UNIT=/etc/systemd/system/robot-app-support.service
DROPIN_DIR=/etc/systemd/system/btd.service.d
DROPIN="${DROPIN_DIR}/10-require-pairing.conf"
MEDIAD_DROPIN=/etc/systemd/system/mediad.service.d/10-lan-signalling.conf
CONFIG_DIR=/etc/robot

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run as root: sudo $0 $*"

BUNDLE="$(cd "$(dirname "$0")" && pwd)"
PAYLOAD="${BUNDLE}/payload"

# Write stdin to $1 unless it already holds exactly that, so a re-run says nothing new.
write_if_changed() {
    _wc_path=$1
    _wc_tmp="$(mktemp)"
    cat > "$_wc_tmp"
    if [ -f "$_wc_path" ] && cmp -s "$_wc_tmp" "$_wc_path"; then
        rm -f "$_wc_tmp"
        return 1
    fi
    mkdir -p "$(dirname "$_wc_path")"
    install -m 0644 "$_wc_tmp" "$_wc_path"
    rm -f "$_wc_tmp"
    return 0
}

# ── the handoff file ───────────────────────────────────────────────────────────────────
#
# One file the operator -- or the factory -- can read to know what to type into the phone.
# It carries the pairing PIN because there is nowhere better for it to go; that is why the file
# is 0640 root:robot and not world-readable.
write_handoff() {
    robotctl="${ROBOTCTL:-robotctl}"
    info="$("$robotctl" system info --json 2>/dev/null || true)"
    pin_json="$("$robotctl" system pin --json 2>/dev/null || true)"

    # `system info` is robotd's own answer -- the name a phone sees over Bluetooth and the serial
    # that outlives a rename. `hostname` is the fallback, but it is the *image's* name
    # (`radxa-zero3`), not the robot's, and printing that into a handoff file is how somebody ends
    # up pairing with the wrong duck.
    name="$(printf '%s' "$info" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')"
    [ -n "$name" ] || name="$(hostname -s 2>/dev/null || echo duck)"
    serial="$(printf '%s' "$info" | sed -n 's/.*"serial":"\([^"]*\)".*/\1/p')"
    [ -n "$serial" ] || serial="$(cat /proc/device-tree/serial-number 2>/dev/null | tr -d '\0' || true)"

    pin="$(printf '%s' "$pin_json" | sed -n 's/.*"pin":"\([0-9]*\)".*/\1/p')"
    case "$pin_json" in
        *'"is_default":true'*)
            pin_note="factory default -- set one: sudo robotctl system set-pin <6 digits>" ;;
        "") pin_note="see: robotctl system pin" ;;
        *) pin_note="as set on this robot" ;;
    esac

    addr="$(ip -4 -o addr show wlan0 2>/dev/null | awk '{print $4}' | cut -d/ -f1 | head -1)"
    [ -n "$addr" ] || addr="(no address)"

    install -d -m 0755 "$CONFIG_DIR"
    write_if_changed "$HANDOFF" <<EOF || true
# This robot, as the phone app needs it. Written by robot-app-support.
name    = ${name}
serial  = ${serial:-(unknown)}
address = ${addr}
webrtc  = ws://${addr}:8443
ble     = ${name} (pairing required)
pin     = ${pin:-(see: robotctl system pin)}
# ${pin_note}
EOF
    chmod 0640 "$HANDOFF"
    chgrp robot "$HANDOFF" 2>/dev/null || true
}

# Put a copy where the unit can call it, unless this *is* that copy. `install` onto itself fails
# with "are the same file", which under `set -e` turned the post-reboot run into a failed unit
# that never retired the backstop.
persist_self() {
    [ "$(readlink -f "$0" 2>/dev/null)" = "$(readlink -f "$SELF" 2>/dev/null)" ] && return 0
    install -m 0755 "$0" "$SELF"
}

# ── the four things the app needs ─────────────────────────────────────────────────────

enable_mediad() {
    if [ ! -x /opt/robot/daemon/current/bin/mediad ]; then
        warn "no mediad in this release; the app has no video and no control channel"
        return 0
    fi
    # Same judgement install.sh makes: a mediad built against the sysroot's GStreamer cannot load
    # on an image that has none, and the failure is a service that will not start rather than a
    # message about GStreamer.
    if ! /opt/robot/daemon/current/bin/mediad --version >/dev/null 2>&1; then
        warn "mediad cannot load (no GStreamer runtime?). Video and control stay dark.
  sudo ./setup-gstreamer.sh       # then re-run: sudo ./install.sh --app"
        return 0
    fi
    systemctl enable --now mediad.service >/dev/null 2>&1 ||
        warn "could not enable mediad.service"
    # **The app arrives from the LAN, and `mediad` listens on loopback unless told otherwise.**
    # `--host` defaults to 127.0.0.1 for good reason (`mediad --help`: keep it loopback until an
    # authenticated gateway exists), but a phone connecting to the robot's address is the whole of
    # what this script is for, and 0.17.2 bound 0.0.0.0 without being asked — so an upgrade that
    # did not do this read as "the app is broken": signalling 8443 refused from the phone while
    # `curl 127.0.0.1:8443` on the board answered happily.
    #
    # The drop-in rather than an edit to the unit, for `enable_btd_paired`'s reason: every install
    # rewrites /etc/systemd/system/mediad.service.
    #
    # The cost is that the console on 8080 and the signalling on 8443 have no authentication, so
    # anyone on the same network can drive the robot. `mediad.service.d/10-lan-signalling.conf` is
    # the whole of it: delete it and restart to go back to loopback.
    if write_if_changed "$MEDIAD_DROPIN" <<'EOF'; then
# Written by robot-app-support: the phone app reaches the signalling server over the LAN.
#
# Without this, mediad binds 127.0.0.1 and the app cannot open its 8443 WebSocket at all.
# Same file as microduck_app/Common/deploy/mediad-lan-signalling.conf.
[Service]
ExecStart=
ExecStart=/opt/robot/daemon/current/bin/mediad --host 0.0.0.0
EOF
        systemctl daemon-reload
        say "mediad: LAN drop-in written"
    fi
    # The file being right does not mean the daemon has read it: `install.sh --app` over a robot
    # whose mediad started before the drop-in existed would otherwise leave it on loopback, which
    # looks exactly like the fault this fixes. Ask the socket, not the unit file.
    if command -v ss >/dev/null 2>&1; then
        ss -lnt 2>/dev/null | grep -q '0\.0\.0\.0:8443' || mediad_needs_restart=yes
    else
        mediad_needs_restart=yes
    fi
    if [ "${mediad_needs_restart:-no}" = yes ]; then
        systemctl restart mediad.service >/dev/null 2>&1 ||
            warn "could not restart mediad.service to pick up the LAN bind"
    fi
    say "mediad: enabled (WebRTC 8443, video and control)"
}

enable_updaterd() {
    if [ ! -f "${CONFIG_DIR}/updater.toml" ]; then
        # **Offline on purpose.** `hello` needs updaterd running, and updaterd needs a
        # `trusted_keys_dir` and a component `source` -- but this robot cannot reach the public
        # release repository (a mainland network cannot), and a source it cannot reach turns the
        # 6-hourly check into a permanent "update failed" the app would have to explain.
        #
        # So: a `local_dir` source and **no `check_interval`**, which the config documents as
        # "disables periodic checking entirely". updaterd answers `hello`, `update.status` and
        # `update.check` honestly (there is nothing in the local directory), and nothing is ever
        # fetched. Re-enabling the network path is a deliberate edit of this one file.
        write_if_changed "${CONFIG_DIR}/updater.toml" <<'EOF' || true
# /etc/robot/updater.toml -- written by robot-app-support.
#
# Offline by design: `hello` requires updaterd to be running, and updaterd requires a trusted
# key set and a component source. This board cannot reach the public release repository, so the
# source is a local directory and `check_interval` is absent -- which disables the periodic
# check entirely, leaving nothing to fail.
#
# To go back to network updates, replace the source block with the release repository and add
# `check_interval = "6h"`; `deploy/updater.toml` in the source repository is that file.

trusted_keys_dir = "/etc/robot/trusted_keys"
state_dir        = "/var/lib/robot/updater"

allow_dev_keys        = false
allow_fault_injection = false

# No timer, so this is inert -- `off` rather than `mandatory` so nobody reads it as a promise.
auto_apply = "off"

# `btd` may relay an update request from the phone; `mediad` may serve the console's account and
# policy calls. Both are read-mostly without an update path of their own.
allow_users = ["btd", "mediad"]

[component.daemon]
install_dir = "/opt/robot/daemon"

source = { type = "local_dir", path = "/var/lib/robot/updates" }

[component.daemon.on_apply]
action = "restart"
units  = ["robotd", "configd"]
EOF
        say "updater.toml: written, offline (no polling; nothing to fail in a network that cannot reach us)"
    fi
    if [ -f "${CONFIG_DIR}/updater.toml" ]; then
        systemctl enable --now updaterd.service >/dev/null 2>&1 ||
            warn "could not enable updaterd.service"
        say "updaterd: enabled (\`hello\` answers, so the app can compare API versions)"
    fi
}

enable_btd_paired() {
    if ! command -v bluetoothctl >/dev/null 2>&1; then
        warn "no BlueZ on this image; BLE provisioning stays unavailable"
        return 0
    fi
    # The drop-in rather than an edit to the unit: /etc/systemd/system/btd.service is rewritten
    # by every install, and a drop-in is the one place an operator's decision survives that.
    write_if_changed "$DROPIN" <<'EOF' || true
# Written by robot-app-support: the phone app pairs before it may read anything.
#
# Without this, btd serves without pairing and the PIN and any wifi passphrase cross the link
# in clear. See microduck_app/Common/deploy/btd-require-pairing.conf for the same file.
[Service]
ExecStart=
ExecStart=/opt/robot/daemon/current/bin/btd --require-pairing
EOF
    systemctl daemon-reload
    systemctl enable --now btd.service >/dev/null 2>&1 || warn "could not enable btd.service"
    say "btd: enabled with --require-pairing"
}

# Whether NetworkManager actually *owns* wlan0. Not "is NetworkManager running" and not "does
# wlan0 have an address": between the install and the reboot both are true while wifi is still
# networkd's, and treating that as done is how the cutover ends up never staged.
nm_owns_wifi() {
    command -v nmcli >/dev/null 2>&1 || return 1
    nmcli -t -f DEVICE,STATE device status 2>/dev/null | grep -q '^wlan0:connected'
}

# Staged, not done: the cutover needs a reboot, and the second half has to run on the other side
# of it. `migrate-network.sh` installs itself to $MIGRATE, which is what the unit calls.
stage_wifi() {
    if [ ! -f "${BUNDLE}/migrate-network.sh" ]; then
        warn "no migrate-network.sh in the bundle; wifi stays on netplan and the app cannot
  scan or configure it (net.scan/net.connect), and the BLE advertisement keeps 0.0.0.0"
        return 0
    fi
    if nm_owns_wifi; then
        say "wifi: already NetworkManager's, nothing to stage"
        return 0
    fi

    say "staging the wifi cutover to NetworkManager"
    # Before the marker is written: this is the step that installs the package and dies with a
    # message if the board cannot reach a repository. Nothing is changed in that case.
    if ! sh "${BUNDLE}/migrate-network.sh"; then
        warn "the cutover was not staged -- wifi stays on netplan, everything else is done"
        return 0
    fi

    install -d -m 0755 "$(dirname "$PENDING")"
    date -u +%Y-%m-%dT%H:%M:%SZ > "$PENDING"

    write_if_changed "$UNIT" <<'EOF' || true
# Written by robot-app-support: the second half of the wifi cutover, one boot later.
#
# `ConditionPathExists` is the whole safety story here: the marker is written by `install` and
# removed by `finish`, so this runs exactly once, on the boot after the cutover was staged. A
# board whose backstop reverted to netplan never reaches this unit again.
[Unit]
Description=Robot app support: finish the NetworkManager cutover
After=NetworkManager.service network-online.target
Wants=NetworkManager.service
ConditionPathExists=/var/lib/robot/app-support.pending

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/robot-app-support finish

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable robot-app-support.service >/dev/null 2>&1 ||
        warn "could not enable robot-app-support.service; run \`sudo robot-app-support finish\` after the reboot"
    say "wifi: staged -- the reboot finishes it, with nothing else to run"
}

# ── phases ────────────────────────────────────────────────────────────────────────────

install_phase() {
    persist_self
    enable_mediad
    enable_updaterd
    enable_btd_paired
    stage_wifi
    write_handoff
    say "what the app needs is in ${HANDOFF}"
    sed 's/^/  /' "$HANDOFF"
    if [ -f "$PENDING" ]; then
        printf '\n  \033[1mOne reboot left:\033[0m  sudo reboot\n'
        printf '  The board finishes the wifi move on the way up; nothing else to run.\n'
    fi
}

finish_phase() {
    persist_self

    if nm_owns_wifi; then
        say "wifi: NetworkManager has wlan0, retiring the backstop"
        [ -x "$MIGRATE" ] && "$MIGRATE" || warn "no ${MIGRATE}; the backstop may still be armed"
    else
        warn "wifi: NetworkManager does not have an address on wlan0.
  The backstop has most likely reverted to netplan -- the migrated key is worth checking with
  \`nmcli -s connection show robot-wifi\`. Leaving the board on netplan: everything except
  net.scan/net.connect works, and the phone needs the address typed in."
    fi

    systemctl disable robot-app-support.service >/dev/null 2>&1 || true
    rm -f "$PENDING"
    write_handoff
    say "done -- what the app needs is in ${HANDOFF}"
    sed 's/^/  /' "$HANDOFF"
}

status_phase() {
    printf '==> %s\n' "$HANDOFF"
    if [ -f "$HANDOFF" ]; then
        sed 's/^/  /' "$HANDOFF"
    else
        echo "  (absent -- this robot has not had \`install.sh --app\`)"
    fi
    printf '\n==> services\n'
    for unit in robotd configd mediad btd updaterd NetworkManager; do
        printf '  %-16s %s\n' "$unit" "$(systemctl is-active "$unit" 2>/dev/null || echo -)"
    done
    printf '\n==> wifi\n'
    if command -v nmcli >/dev/null 2>&1; then
        nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device status 2>/dev/null | sed 's/^/  /' ||
            echo "  (nmcli failed)"
    else
        echo "  no NetworkManager: net.scan/net.connect unavailable, advertisement has no address"
    fi
}

case "${1:-}" in
    install) install_phase ;;
    finish)  finish_phase ;;
    status)  ;;
    -h|--help) sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    "") status_phase ;;
    *) die "unknown command: $1 (install | finish | status)" ;;
esac

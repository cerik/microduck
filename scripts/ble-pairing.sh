#!/bin/sh
# Turn `btd`'s pairing requirement on or off, and say what that costs.
#
#   sudo robot-ble-pairing status     # what is in force now
#   sudo robot-ble-pairing on         # encrypted link required (default for a phone)
#   sudo robot-ble-pairing off        # no encryption; the session PIN still gates every call
#
# Why both exist: `btd --require-pairing` sets `encrypt_write` on the RPC characteristic, so a
# central that has not bonded cannot write at all -- the request never reaches `btd`, no PIN
# attempt is spent, and the client sees a timeout that looks like a wrong PIN. A phone whose
# Android runtime is a container may not be allowed to initiate bonding, and then this is the
# only way to provision it.
#
# `off` is not "unauthenticated": `btd::session` still serves nothing but `hello` and
# `system.authenticate` until the PIN is proven, and closes the session after three wrong ones.
# What it does cost is confidentiality -- the PIN and any wifi passphrase cross the air in clear,
# readable by anything within range that is listening. Use it to get a robot onto wifi, then turn
# it back on.
set -eu

DROPIN_DIR=/etc/systemd/system/btd.service.d
DROPIN="${DROPIN_DIR}/10-require-pairing.conf"

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run as root: sudo $0 $*"

case "${1:-status}" in
    status)
        if [ -f "$DROPIN" ]; then
            say "pairing ON  — the link must be encrypted before a write is accepted"
            printf '  still no bond? a container that cannot initiate pairing will time out here\n'
        else
            say "pairing OFF — writes are accepted unencrypted; the session PIN still applies"
            warn "the PIN and any wifi passphrase cross the air in clear. Provision, then: $0 on"
        fi
        systemctl is-active btd >/dev/null 2>&1 && echo "  btd: active" || echo "  btd: inactive"
        ;;
    on)
        install -d -m 0755 "$DROPIN_DIR"
        cat > "$DROPIN" <<'EOF'
# Written by robot-ble-pairing: a phone pairs before it may read or write.
[Service]
ExecStart=
ExecStart=/opt/robot/daemon/current/bin/btd --require-pairing
EOF
        systemctl daemon-reload
        systemctl restart btd
        say "pairing ON — btd restarted"
        ;;
    off)
        if [ -f "$DROPIN" ]; then
            rm -f "$DROPIN"
            systemctl daemon-reload
            systemctl restart btd
            say "pairing OFF — btd restarted; the session PIN still gates every call"
            warn "unencrypted link: the PIN and any wifi passphrase are readable in range"
        else
            say "pairing already OFF"
        fi
        ;;
    *) die "unknown command: $1 (status | on | off)" ;;
esac

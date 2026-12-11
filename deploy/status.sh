#!/bin/sh
# One-screen health report from the robot. Read-only: it starts nothing, stops nothing, and
# writes nothing except its own output.
#
#   ./install/status.sh                 # over ssh, on the board
#   ssh user@192.168.3.182 'sh ~/duck-bundle/status.sh'
#
# What each line is for:
#   version   which build is actually running 鈥?`robotctl version` reports the revision compiled
#             in, which is how a board that was never updated is told apart from one that was
#   health    the daemon's own verdict: servos answering, IMU ready, policy loaded
#   monitor   the first lines of the live state 鈥?gravity is the one that catches a
#             mis-mounted IMU, which no electrical check does
set -eu

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }

ROBOTCTL=/usr/local/bin/robotctl
[ -x "$ROBOTCTL" ] || ROBOTCTL=robotctl

say "release"
"$ROBOTCTL" version 2>&1 | sed 's/^/  /' || echo "  (robotctl not answering)"

say "config"
printf '  robotd.toml : %s\n' /etc/robot/robotd.toml
[ -f /etc/robot/robotd.toml ] || printf '  \033[33m(absent 鈥?robotd runs on built-in defaults)\033[0m\n'
printf '  release     : %s\n' "$(readlink -f /opt/robot/daemon/current 2>/dev/null || echo none)"
printf '  policies    : %s\n' "$(readlink -f /opt/robot/policies/current 2>/dev/null || echo none)"

say "health"
"$ROBOTCTL" health 2>&1 | sed 's/^/  /' || echo "  (robotctl health failed 鈥?see journalctl below)"

say "app (phone)"
# `/etc/robot/app.txt` is what a phone needs to reach this robot: name, address, WebRTC URL and
# the pairing PIN. Written by `install.sh --app`; 0640 root:robot because of the PIN, so a user
# outside the robot group gets the section rather than the file.
if [ -r /etc/robot/app.txt ]; then
    sed 's/^/  /' /etc/robot/app.txt
elif [ -f /etc/robot/app.txt ]; then
    echo "  (present but not readable here -- needs root or the robot group)"
else
    echo "  (not set up for the app -- install with: sudo ./install.sh --app)"
fi
printf '  mediad %s | btd %s | updaterd %s | NetworkManager %s\n' \
    "$(systemctl is-active mediad 2>/dev/null || echo -)" \
    "$(systemctl is-active btd 2>/dev/null || echo -)" \
    "$(systemctl is-active updaterd 2>/dev/null || echo -)" \
    "$(systemctl is-active NetworkManager 2>/dev/null || echo -)"
# 8443 is the only port the app opens: signalling, video and the control datachannel.
if command -v ss >/dev/null 2>&1 && ss -ltn 2>/dev/null | grep -q ':8443 '; then
    echo "  listening on 8443 (signalling + video + control)"
else
    echo "  8443 not listening -- the app gets no video and no control channel"
fi

say "bus and IMU, from the daemon's own log"
# `journalctl` is silently empty for a user outside `adm`/`systemd-journal` 鈥?it prints a hint on
# stderr and nothing else, which in a status script reads as "the daemon logged nothing". Ask
# first, so the answer is a sentence rather than a blank section.
if [ "$(id -u)" = 0 ] || id -nG 2>/dev/null | tr ' ' '\n' | grep -qxE 'adm|systemd-journal'; then
    journalctl -u robotd -b --no-pager -q 2>/dev/null |
        grep -E "opening the servo bus|body IMU|servo|missing|imu|motor register" |
        tail -n 12 | sed 's/^/  /' ||
        echo "  (no matching lines this boot)"
else
    echo "  needs root or the adm group 鈥?this shell can only see its own messages:"
    echo "    sudo journalctl -u robotd -b --no-pager | grep -E 'servo bus|body IMU|motor register'"
fi

say "live state (3 s)"
# `monitor` prints nothing until the robot answers on the bus: on a board waiting for servo power
# the section stays empty, and that is the daemon's answer, not a failure of this script.
if command -v timeout >/dev/null 2>&1; then
    timeout 3 "$ROBOTCTL" monitor 2>&1 | head -n 8 | sed 's/^/  /' || true
else
    echo "  (no timeout(1); run: robotctl monitor)"
fi
printf '  \033[33m(empty means the control loop has not completed a cycle yet 鈥?check "health" above)\033[0m\n'

say "what to do with gravity"
cat <<'TXT'
  upright        [0, 0, -1]
  nose down 90掳  [+1, 0, 0]
  on its side    [0, 卤1, 0]
  Anything else is a mounting problem: fix [bus.imu] mount in /etc/robot/robotd.toml,
  not the policy.
TXT

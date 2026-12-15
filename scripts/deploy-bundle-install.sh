#!/bin/sh
# Install this bundle on a Radxa Zero 3W. Runs *on the board*, as root, from the unpacked
# directory:  sudo ./install.sh
#
#   --profile NAME        robotd.toml to install when the board has none (default radxa-hd1910)
#   --skip-setup-board    do not touch /boot/armbianEnv.txt or the serial console
#   --setup-board         run the repository's full bring-up afterwards (audio, camera, ToF,
#                         Bluetooth) — needs network and a DUCK_TOKEN on a private repository
#   --all-units           enable every shipped daemon, not just robotd and configd
#   --app                 make this robot ready for the phone app (the default): video and
#                         control on 8443, `hello`, BLE with pairing, and wifi under
#                         NetworkManager so it can be scanned and configured from the phone.
#                         One reboot finishes it; see `app-support.sh`. Implies mediad, btd
#                         and updaterd, and installs the GStreamer runtime first.
#   --no-app              minimal install: robotd + configd only; skips GStreamer, app support
#                         and the wifi cutover
#   --with-updater        also enable updaterd and the boot-check timer (needs a real
#                         /etc/robot/updater.toml with a repository this robot can reach)
#   --force               replace a `current` that an updater installed
#   --no-start            install everything, start nothing
#   --dry-run             print what would happen
#
# This is a *first install*, not an update: it lays down the same layout `scripts/install.sh`
# produces, from files on this card instead of from a signed release. After it, use
# `scripts/dev-push.sh` — that path keeps the signature check, the health gate and rollback,
# and this one deliberately has none of them.
set -eu

BUNDLE="$(cd "$(dirname "$0")" && pwd)"
PAYLOAD="${BUNDLE}/payload"
VERSION="$(cat "${BUNDLE}/VERSION")"

INSTALL_ROOT=/opt/robot/daemon
INSTALL_DIR="${INSTALL_ROOT}/bundle-${VERSION}"
CONFIG_DIR=/etc/robot
KEYS_DIR=/etc/robot/trusted_keys
UNIT_DIR=/etc/systemd/system
SYSUSERS_DIR=/usr/lib/sysusers.d
SBIN_DIR=/usr/local/sbin
ORT_DIR=/usr/local/lib
POLICY_ROOT=/opt/robot/policies

PROFILE=radxa-hd1910
SETUP_BOARD=auto
UNITS=default
WITH_UPDATER=no
APP=yes
FORCE=no
START=yes
DRY=no

while [ $# -gt 0 ]; do
    case "$1" in
        --profile)          shift; PROFILE="$1" ;;
        --skip-setup-board) SETUP_BOARD=no ;;
        --setup-board)      SETUP_BOARD=yes ;;
        --all-units)        UNITS=all ;;
        --app)              APP=yes ;;
        --no-app)           APP=no ;;
        --with-updater)     WITH_UPDATER=yes ;;
        --force)            FORCE=yes ;;
        --no-start)         START=no ;;
        --dry-run)          DRY=yes ;;
        -h|--help)          sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }
run()  {
    if [ "$DRY" = yes ]; then printf '    would run: %s\n' "$*"; else "$@"; fi
}

# ── preflight ─────────────────────────────────────────────────────────────────────────
[ "$(id -u)" = 0 ] || die "run as root: sudo ./install.sh"
[ "$(uname -m)" = aarch64 ] || die "these are aarch64 binaries and this box is $(uname -m)"
command -v systemctl >/dev/null 2>&1 || die "systemd is required"
[ -d "$PAYLOAD" ] || die "payload/ is missing; unpack the tarball completely"

say "verifying $VERSION"
if [ "$DRY" = no ]; then
    ( cd "$BUNDLE" && sha256sum -c MANIFEST.sha256 --quiet ) \
        || die "the bundle is damaged (a hash above does not match). Copy it again."
fi

# Not fatal, and nothing else in the bundle needs it: `net.mode ap` — the robot serving its own
# access point so a phone can drive it without one — is served by NetworkManager's internal DHCP,
# which is `dnsmasq-base`. A board migrated before this check existed has the daemon installed
# without it (`--no-install-recommends`), and what an owner sees then is "IP configuration could
# not be reserved", which names neither the package nor the feature.
if ! command -v dnsmasq >/dev/null 2>&1; then
    warn "dnsmasq-base is missing, so \`net.mode ap\` (the robot's own hotspot) cannot serve DHCP.
  Everything else works. To have it: apt-get install dnsmasq-base"
fi

# A board that already runs an updater-managed release must not be quietly overlaid: `current`
# is what the updater swaps, and pointing it at a hand-made directory makes the next update and
# every rollback reason about a release the updater has never seen.
if [ -L "${INSTALL_ROOT}/current" ] || [ -e "${INSTALL_ROOT}/current" ]; then
    live="$(readlink "${INSTALL_ROOT}/current" 2>/dev/null || echo "a directory")"
    case "$live" in
        bundle-*) : ;;
        *)
            if [ "$FORCE" = no ]; then
                die "a release is already installed (${INSTALL_ROOT}/current -> ${live}).
  Use scripts/dev-push.sh for that board, or pass --force to replace it with this bundle."
            fi
            warn "replacing ${INSTALL_ROOT}/current -> ${live}"
            ;;
    esac
fi

# ── board bring-up: the two steps robotd cannot work without ───────────────────────────
#
# `scripts/setup-board.sh` does far more (vendor kernel, audio codec, camera, ToF, Bluetooth),
# all of it Radxa-specific, some of it slow, and parts of it fetch from the repository. The two
# below are the minimum for the servo bus to exist and for nothing else to fight over it, and
# they are small enough to keep here so the bundle works with no network at all.
needs_reboot=0
ENV_TXT=/boot/armbianEnv.txt
DTBO_DIR=/boot/dtbo
U_BOOT_UPDATE=/usr/sbin/u-boot-update

if [ "$SETUP_BOARD" = no ]; then
    say "board bring-up skipped (--skip-setup-board)"
else
    say "board bring-up: motor UART"
    if [ -f "$ENV_TXT" ]; then
        # ── Armbian ──────────────────────────────────────────────────────────────────
        # `uart2-m0` is the overlay that puts UART2 on the HAT's pins. Without it
        # /dev/ttyS2 does not exist and every servo looks unplugged.
        if ! grep -qw 'uart2-m0' "$ENV_TXT"; then
            say "adding overlays=uart2-m0 to $ENV_TXT"
            if grep -q '^overlays=' "$ENV_TXT"; then
                run sed -i "s|^overlays=\(.*\)$|overlays=\1 uart2-m0|" "$ENV_TXT"
            else
                run sh -c "printf 'overlays=uart2-m0\n' >> '$ENV_TXT'"
            fi
            needs_reboot=1
        fi
        # Armbian ships `overlay_prefix=rk35xx`, which finds nothing on an RK3566: the overlays
        # in the image are named `rk3568-*`. Wrong prefix loads nothing and boots happily, so
        # this fails silently unless it is fixed here.
        if grep -q '^overlay_prefix=rk35xx$' "$ENV_TXT"; then
            say "fixing overlay_prefix rk35xx -> rk3568"
            run sed -i 's/^overlay_prefix=rk35xx$/overlay_prefix=rk3568/' "$ENV_TXT"
            needs_reboot=1
        fi
        # The kernel console is the other thing that writes to those wires. Armbian boots with
        # `console=both`, which expands to `console=ttyS2,1500000` — at the wrong baud, into the
        # middle of servo transactions. `console=display` is the supported Armbian value that
        # keeps a console on HDMI and takes it off the UART.
        #
        # Only `both` and `serial` are rewritten: an image already set to `display`, or set to
        # something this script does not know, is left alone rather than guessed at.
        if grep -Eq '^console=(both|serial)$' "$ENV_TXT"; then
            say "taking the kernel console off the motor UART (console=display)"
            run sed -i 's/^console=both$/console=display/' "$ENV_TXT"
            run sed -i 's/^console=serial$/console=display/' "$ENV_TXT"
            needs_reboot=1
        fi
        # Rockchip's FIQ debugger is what actually owns UART2 on these images: `serial@fe660000`
        # reads `disabled` and /dev/ttyS2 does not exist, while the debug UART shows up as
        # /dev/ttyFIQ0 with a getty on it. Nothing to do about it here — the `uart2-m0` overlay
        # disables that node in its own second fragment — but a getty on ttyFIQ0 has to go, and
        # it is only there on images where the debugger was still on.
        if [ -e /dev/ttyFIQ0 ] && [ ! -e /dev/ttyS2 ]; then
            say "UART2 is held by the FIQ debugger; the uart2-m0 overlay turns that off"
            printf '  not before the reboot, and the serial debug console goes away with it:\n'
            printf '  HDMI and ssh remain. Undo with: remove uart2-m0 from overlays= in %s\n' "$ENV_TXT"
        fi
    elif [ -x "$U_BOOT_UPDATE" ] && [ -d "$DTBO_DIR" ]; then
        # ── Radxa's own Debian image ─────────────────────────────────────────────────
        #
        # This image does not use armbianEnv.txt at all. Overlays live in /boot/dtbo as
        # `*.dtbo.disabled`, and `/usr/sbin/u-boot-update` regenerates extlinux.conf from
        # whatever is left un-disabled. So "enabling" is a rename plus a regeneration — and the
        # regeneration is what makes it real: renaming alone changes nothing at boot.
        #
        # `rsetup` is the vendor's interactive way to do the same thing; it is not installed on
        # every image and cannot be scripted, which is why the steps are spelled out here.
        found=""
        for dtbo in "$DTBO_DIR"/*uart2-m0*.dtbo; do
            [ -f "$dtbo" ] && found="$dtbo"
        done
        if [ -z "$found" ]; then
            for dtbo in "$DTBO_DIR"/*uart2-m0*.dtbo.disabled; do
                [ -f "$dtbo" ] || continue
                say "enabling $(basename "$dtbo") for the motor UART"
                run mv "$dtbo" "${dtbo%.disabled}"
                found="${dtbo%.disabled}"
            done
        fi
        if [ -z "$found" ]; then
            warn "no uart2-m0 overlay in $DTBO_DIR — this kernel may not offer the HAT's UART."
        else
            if ! grep -q 'fdtoverlays.*uart2-m0' /boot/extlinux/extlinux.conf 2>/dev/null; then
                say "regenerating the boot menu (u-boot-update)"
                run "$U_BOOT_UPDATE" || warn "u-boot-update failed; enable the overlay from the
  bootloader menu or with \`rsetup\`, then re-run this installer"
                needs_reboot=1
            fi
            # Say out loud what actually landed in the menu: a rename without this line boots
            # happily with no /dev/ttyS2, which looks exactly like unplugged servos.
            if grep -q 'fdtoverlays.*uart2-m0' /boot/extlinux/extlinux.conf 2>/dev/null; then
                say "boot menu now applies $(basename "$found")"
            else
                warn "/boot/extlinux/extlinux.conf has no fdtoverlays line for uart2-m0;
  the servo bus will be missing after reboot"
            fi
        fi
    else
        warn "this image is neither Armbian ($ENV_TXT) nor Radxa vendor ($U_BOOT_UPDATE +
  $DTBO_DIR): enable the motor UART however it does it, then re-run. Everything else here
  still applies."
    fi

    # The getty is the other half. It does not merely hold the port open — it reads from it,
    # eating the servos' replies before robotd sees them, so every servo looks absent and the
    # fault reads like wiring. Masked rather than disabled: `getty.target` pulls it back in.
    #
    # Both names, because the same UART answers to two of them depending on the image:
    # `/dev/ttyS2` once `uart2-m0` is applied, and `/dev/ttyFIQ0` on the Rockchip images where
    # the FIQ debugger still owns it. Masking the one that is not there yet costs nothing.
    for getty in ttyS2 ttyFIQ0; do
        unit="serial-getty@${getty}.service"
        if systemctl is-enabled "$unit" >/dev/null 2>&1 ||
           systemctl is-active "$unit" >/dev/null 2>&1; then
            say "taking the login console off /dev/${getty}"
            run systemctl disable --now "$unit" >/dev/null 2>&1 || true
            run systemctl mask "$unit" >/dev/null 2>&1 ||
                warn "could not mask ${unit}; it will keep consuming bytes on /dev/${getty}"
        fi
    done
fi

# ── ONNX Runtime, if this bundle carries it ───────────────────────────────────────────
#
# robotd dlopens it to run any policy. Absent, the robot holds its pose and reports degraded —
# which is a fine state for a bench test of the bus, and a wall for actually walking.
if [ -d "${BUNDLE}/ort" ]; then
    so="$(find "${BUNDLE}/ort" -name 'libonnxruntime.so.*' -type f | head -1)"
    if [ -n "$so" ]; then
        name="$(basename "$so")"
        if [ -e "${ORT_DIR}/libonnxruntime.so" ] &&
           [ "$(readlink -f "${ORT_DIR}/libonnxruntime.so" 2>/dev/null)" = "${ORT_DIR}/${name}" ]; then
            say "ONNX Runtime ${name#libonnxruntime.so.} already present"
        else
            say "installing ${name} into ${ORT_DIR}"
            run install -m 644 "$so" "${ORT_DIR}/${name}"
            run ln -sfn "$name" "${ORT_DIR}/libonnxruntime.so"
            run ldconfig || warn "no ldconfig; robotd may need ORT_DYLIB_PATH"
        fi
    fi
else
    warn "this bundle carries no ONNX Runtime; policies will not load until it is installed
  (scripts/setup-board.sh installs it, or set ORT_DYLIB_PATH)"
fi

# ── accounts ──────────────────────────────────────────────────────────────────────────
#
# Taken from the payload rather than written here, so this and hooks/postinstall cannot drift:
# the unit files and the accounts they name arrive together.
say "creating the robot group and the service accounts"
if [ -d "${PAYLOAD}/systemd/sysusers.d" ]; then
    run install -d "$SYSUSERS_DIR"
    for conf in "${PAYLOAD}"/systemd/sysusers.d/*.conf; do
        [ -f "$conf" ] || continue
        run install -m 644 "$conf" "${SYSUSERS_DIR}/$(basename "$conf")"
    done
    if command -v systemd-sysusers >/dev/null 2>&1; then
        run systemd-sysusers || warn "systemd-sysusers failed; a unit may not start"
    fi
fi
for daemon in btd padd netpadd; do
    [ -f "${PAYLOAD}/systemd/${daemon}.service" ] || continue
    if ! getent passwd "$daemon" >/dev/null; then
        run useradd --system --no-create-home --shell /usr/sbin/nologin "$daemon" \
            || warn "could not create the ${daemon} user; ${daemon}.service will not start"
    fi
done
if ! getent group robot >/dev/null; then
    run groupadd --system robot
fi
[ "$DRY" = yes ] || getent group robot >/dev/null || die "the robot group could not be created"

# The sockets are root:robot mode 0660, so group membership is the whole of what lets a
# non-root shell run `robotctl health`. Mutations stay root-only regardless.
operator="${SUDO_USER:-}"
if [ -n "$operator" ] && [ "$operator" != root ]; then
    if ! id -nG "$operator" 2>/dev/null | tr ' ' '\n' | grep -qx robot; then
        run usermod -aG robot "$operator"
        say "added ${operator} to the robot group (run \`newgrp robot\` in this shell)"
    fi
fi

# ── the payload ───────────────────────────────────────────────────────────────────────
#
# A versioned directory plus a `current` symlink, exactly as a release lays itself out: the
# units' ExecStart paths name `current`, and a second bundle must be able to sit beside the
# first without either being half-referenced.
#
# One case needs care: re-installing the *same* version while it is running. Then INSTALL_DIR is
# the live directory, and writing over a binary the kernel is executing fails with ETXTBSY —
# `cp` returns non-zero and `set -e` stops the script **mid-copy**, leaving a release whose files
# are partly replaced while `current` still points at it. A new version gets a new directory and
# never hits this, which is why the normal upgrade path does not show it.
if [ -L "${INSTALL_ROOT}/current" ] &&
   [ "$(readlink "${INSTALL_ROOT}/current")" = "bundle-${VERSION}" ]; then
    if [ "$START" = no ]; then
        die "this bundle is ${VERSION}, the version already running, so its files are in use and
  cannot be overwritten — and --no-start leaves the daemons running. Stop them first
  (sudo systemctl stop robotd configd) or install without --no-start."
    fi
    say "replacing a release that is running: stopping the units it has open"
    printf '  they stay stopped until this install reaches the end\n'
    # Only the units this bundle ships, so an unrelated service is not disturbed. They are
    # stopped *before* `enable --now` sees them, which is also why they are not restarted later:
    # they will not be in `was_running`, they will simply be started fresh.
    for unit_file in "${PAYLOAD}"/systemd/*.service; do
        [ -f "$unit_file" ] || continue
        name="$(basename "$unit_file")"
        systemctl is-active --quiet "$name" || continue
        run systemctl stop "$name" || warn "could not stop ${name}; the copy below may fail"
    done
fi

say "installing binaries into ${INSTALL_DIR}"
run install -d "$INSTALL_DIR"
for dir in bin systemd deploy scripts models docs; do
    [ -d "${PAYLOAD}/${dir}" ] || continue
    run cp -a "${PAYLOAD}/${dir}" "${INSTALL_DIR}/"
done
# `cp -a` preserves the ownership the files had when the operator unpacked the tarball, which is
# their own login account. That leaves root executing binaries an unprivileged account can
# rewrite. Not a privilege boundary (that account can sudo anyway), but wrong on its own terms,
# and it breaks the moment a unit stops running as root.
run chown -R root:root "${INSTALL_DIR}"
# `robotd.service` documents itself with a path under the release directory; without these the
# Documentation= line dangles, which is cosmetic and free to avoid.
if [ -d "$INSTALL_DIR/bin" ]; then
    run chmod 755 "$INSTALL_DIR"/bin/*
fi
run ln -sfn "bundle-${VERSION}" "${INSTALL_ROOT}/current"

# `mediad` is built against the GStreamer the sysroot carried, and there are two distinct ways
# for it to fail on a board — both of which read like "the install is broken":
#
#   * the runtime is not installed at all (`cannot open shared object file`), which a minimal
#     server image is entitled to do, and which one apt line fixes;
#   * the runtime is older than the sysroot and lacks a symbol the binary references
#     (`symbol lookup error`), which no package fixes.
#
# Only a warning either way: `robotd`, the servo bus and the policies do not touch GStreamer,
# and a robot with no camera is a working robot.
if [ "$DRY" = no ] && [ "$APP" = yes ]; then
    if [ -f "${BUNDLE}/setup-gstreamer.sh" ]; then
        say "installing GStreamer runtime for mediad"
        sh "${BUNDLE}/setup-gstreamer.sh" ||
            warn "setup-gstreamer.sh failed — mediad may stay unavailable until it is re-run:
  sudo ${BUNDLE}/setup-gstreamer.sh"
    else
        warn "this bundle carries no setup-gstreamer.sh; mediad will need GStreamer installed by hand"
    fi
fi
if [ "$DRY" = no ] && [ -x "${INSTALL_DIR}/bin/mediad" ]; then
    if probe="$(timeout 5 "${INSTALL_DIR}/bin/mediad" --version 2>&1)"; then
        :
    else
        first="$(printf '%s' "$probe" | head -1)"
        case "$probe" in
            *"cannot open shared object file"*|*"error while loading shared libraries"*)
                warn "mediad cannot start because this image has no GStreamer runtime.
  robotd, the servo bus and the policies do not use it, so this only matters if you want the web
  console (http://<robot>:8443/, which is also how the robot is driven from a browser) or the
  camera. Neither needs a camera: with [media] source = "test" the console gets a test pattern
  and its control channel works.
  This bundle carries the installer for it, next to this script:
    sudo ${BUNDLE}/setup-gstreamer.sh
  That is more than an apt line on purpose — webrtcsink and the H.264 encoders it negotiates are
  in no Debian suite, so the script also fetches the pinned plugin release. Run it now or later;
  it leaves a copy at /usr/local/sbin/robot-setup-gstreamer either way.
  Details: ${first}"
                ;;
            *"symbol lookup error"*|*"undefined symbol"*)
                warn "mediad cannot load on this image: it was built against a newer GStreamer
  than is installed here. Same fix as a missing runtime — run
    sudo ${BUNDLE}/setup-gstreamer.sh
  which installs the version the build expects, or rebuild the sysroot for this image's release
  (\`DUCK_DEBIAN_SUITE=<codename> sh scripts/cross-sysroot.sh\`). Details: ${first}"
                ;;
        esac
    fi
fi

# ── units, paths and the login shell ──────────────────────────────────────────────────
say "installing systemd units"
run install -d "$UNIT_DIR"
shipped=""
for unit in "${PAYLOAD}"/systemd/*.service "${PAYLOAD}"/systemd/*.timer; do
    [ -f "$unit" ] || continue
    name="$(basename "$unit")"
    run install -m 644 "$unit" "${UNIT_DIR}/${name}"
    shipped="${shipped} ${name}"
done
say "units:${shipped}"

# journald persistence, so an incident's logs outlive the reboot that followed it.
if [ -f "${PAYLOAD}/deploy/10-robot.conf" ]; then
    run install -d /etc/systemd/journald.conf.d
    run install -m 644 "${PAYLOAD}/deploy/10-robot.conf" /etc/systemd/journald.conf.d/10-robot.conf
    run systemctl restart systemd-journald || warn "could not restart systemd-journald"
fi

# `robotctl` follows the active release; the recovery scripts are copied, because they exist for
# boards whose release cannot start.
run ln -sfn "${INSTALL_ROOT}/current/bin/robotctl" /usr/local/bin/robotctl
run install -d "$SBIN_DIR"
for script in robot-rescue robot-boot-check; do
    [ -f "${INSTALL_DIR}/scripts/${script}" ] || continue
    run install -m 755 "${INSTALL_DIR}/scripts/${script}" "${SBIN_DIR}/${script}"
done
if [ -f "${INSTALL_DIR}/scripts/setup-login.sh" ] && [ "$DRY" = no ]; then
    sh "${INSTALL_DIR}/scripts/setup-login.sh" \
        || warn "login-shell files did not install; they are cosmetic"
fi

# The rest of the board bring-up, only when asked for: it installs the vendor kernel (for the
# audio codec), compiles device-tree overlays, and configures Bluetooth, ToF and the camera.
# Most of it is Radxa-specific and some of it fetches from the repository, so it is not
# something a bundle should decide to do to a robot unasked.
if [ "$SETUP_BOARD" = yes ]; then
    say "full board bring-up (audio, camera, ToF, Bluetooth)"
    if [ "$DRY" = yes ]; then
        printf '    would run: sh %s/scripts/setup-board.sh\n' "$INSTALL_DIR"
    elif [ -f "${INSTALL_DIR}/scripts/setup-board.sh" ]; then
        sh "${INSTALL_DIR}/scripts/setup-board.sh" ||
            warn "the board bring-up reported a failure; the robot still has its motor bus"
    else
        warn "this bundle carries no scripts/setup-board.sh"
    fi
fi

# ── config ────────────────────────────────────────────────────────────────────────────
#
# One robotd.toml and no other. The profile installed here is the full annotated template with
# this board's values switched on, so the one file is both the config robotd reads and the
# documentation of everything it leaves at its default. Never overwritten: it is per-robot, and
# a re-run of this installer must not undo what an operator changed in it.
run install -d -m 755 "$CONFIG_DIR" "$KEYS_DIR"
# Without these `updaterd` exits on startup and `hello` answers "Updater is not answering" on
# every transport -- the one call a client makes before anything else, so the failure looks like
# the app's rather than the installer's.
if [ -d "${PAYLOAD}/deploy/trusted_keys" ]; then
    for key in "${PAYLOAD}"/deploy/trusted_keys/*.pub; do
        [ -f "$key" ] || continue
        run install -m 644 "$key" "${KEYS_DIR}/$(basename "$key")"
    done
fi
if [ -f "${CONFIG_DIR}/robotd.toml" ]; then
    say "keeping the existing ${CONFIG_DIR}/robotd.toml"
    say "  this build's profile is ${PROFILE}: compare it with"
    say "  ${INSTALL_DIR}/profiles/${PROFILE}.toml (installed below)"
else
    [ -f "${BUNDLE}/profiles/${PROFILE}.toml" ] || die "no profiles/${PROFILE}.toml in the bundle"
    say "installing ${CONFIG_DIR}/robotd.toml from profile '${PROFILE}'"
    run cp "${BUNDLE}/profiles/${PROFILE}.toml" "${CONFIG_DIR}/robotd.toml"
    run chmod 644 "${CONFIG_DIR}/robotd.toml"
fi
# Kept inside the release as well, so a board installed months ago still carries the profile it
# was built for — that is the file to diff against when someone asks what changed.
if [ -f "${BUNDLE}/profiles/${PROFILE}.toml" ] && [ "$DRY" = no ]; then
    install -d "${INSTALL_DIR}/profiles"
    cp "${BUNDLE}/profiles/${PROFILE}.toml" "${INSTALL_DIR}/profiles/"
fi
# Older bundles put a second copy of the template here as `robotd.toml.full`. There is one
# file now — the full template *is* robotd.toml — so drop the leftover.
if [ -f "${CONFIG_DIR}/robotd.toml.full" ]; then
    say "removing the old ${CONFIG_DIR}/robotd.toml.full (the full template is robotd.toml now)"
    run rm -f "${CONFIG_DIR}/robotd.toml.full"
fi
# robotd reads two layers: the base `${CONFIG_DIR}/robotd.toml`, and the owner's layer
# `/var/lib/robot/robotd.toml`, which is what `robotctl configure` writes and what an OS update
# keeps. The base installed above is the whole profile, so the owner's layer starts out empty —
# and the file has to exist for it to stay that way. With no user layer, robotd's first start
# adopts every live value in the base that no shipped template ever set (`protocol =
# "feetech-sts"`, `gain = 12`, …) as if an owner had typed it: it copies them into the user
# layer and comments them out of the base. An empty layer answers that question in advance —
# nothing to move, the base stays the profile as installed, and the layer holds only what is
# changed on this robot afterwards.
ROBOT_STATE=/var/lib/robot
USER_LAYER="${ROBOT_STATE}/robotd.toml"
if [ -e "$USER_LAYER" ]; then
    say "keeping the existing ${USER_LAYER}"
elif [ "$DRY" = yes ]; then
    printf '    would write an empty user layer: %s\n' "$USER_LAYER"
else
    say "writing an empty user layer: ${USER_LAYER}"
    install -d -m 755 "$ROBOT_STATE"
    cat > "$USER_LAYER" <<'EOF'
# This robot's own settings, layered over /etc/robot/robotd.toml key by key.
# Change them with `robotctl configure`. This file survives OS updates; that one does not.
# Nothing here yet: every value comes from the profile installed in /etc/robot/robotd.toml.
EOF
    chmod 644 "$USER_LAYER"
fi

# ── the voice bank and the policy set ─────────────────────────────────────────────────
#
# Both are outside the release on purpose (a retrain is a tag, not a daemon build), so both are
# best-effort here: a robot with no voice walks, and a robot with no policy holds its pose.
if [ -x "${INSTALL_DIR}/bin/sounds" ] && [ "$DRY" = no ]; then
    say "rendering the voice bank"
    install -d -m 755 /var/lib/robot
    "${INSTALL_DIR}/bin/sounds" ensure-bank --dir /var/lib/robot/sounds \
        || warn "could not render the voice bank; the robot stays quiet"
fi

if [ -d "${BUNDLE}/policies" ]; then
    say "installing the bundled policy set"
    run install -d "${POLICY_ROOT}/releases"
    run cp -a "${BUNDLE}/policies" "${POLICY_ROOT}/releases/bundle-${VERSION}"
    # Same reason as the release directory: these are weights a daemon loads, not the operator's
    # files, so they belong to root.
    run chown -R root:root "${POLICY_ROOT}/releases/bundle-${VERSION}"
    # Marked as ours so `robotctl policy update` and seed-policies.sh leave it alone rather than
    # replacing a local set with the Hub's.
    if [ "$DRY" = no ]; then
        printf 'repo=local-bundle\nversion=bundle\nfetched=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
            > "${POLICY_ROOT}/releases/bundle-${VERSION}/.source"
    fi
    run ln -sfn "releases/bundle-${VERSION}" "${POLICY_ROOT}/current"
fi

# ── start ────────────────────────────────────────────────────────────────────────────
if [ "$START" = yes ] && [ "$DRY" = no ]; then
    say "enabling daemons"
    systemctl daemon-reload

    # `robotd` is the robot. `configd` is what makes Wi-Fi configurable from `robotctl` rather
    # than by editing files. Everything else is a feature with its own prerequisites, so it is
    # opt-in: `--all-units` enables what is shipped, and `updaterd` stays out of both unless
    # asked for — it needs a repository this robot can actually reach, and a boot-check timer
    # pointed at an unreachable repository is a robot that rolls itself back.
    units="robotd.service configd.service"
    if [ "$UNITS" = all ]; then
        for unit in $shipped; do
            case "$unit" in
                updaterd.service|robot-boot-check.timer) continue ;;
            esac
            units="$units $unit"
        done
    fi
    if [ "$WITH_UPDATER" = yes ]; then
        [ -f "${CONFIG_DIR}/updater.toml" ] || warn "no ${CONFIG_DIR}/updater.toml; updaterd
  needs one with a repository URL and, while the repository is private, a token"
        units="$units updaterd.service"
    fi

    # `enable --now` starts a unit that is not running and leaves one that is — so an install over
    # a live board used to leave the *previous* release's processes running underneath a `current`
    # pointing at the new one: `robotctl version` then reported two revisions in one package,
    # which reads as a broken build rather than a restart that never happened.
    #
    # Only a unit that is already running needs restarting. On a fresh board nothing is running,
    # and restarting what `enable --now` has just started stops and starts a daemon that was never
    # on the old code — visible in the journal as a start, a stop and a start three seconds apart.
    #
    # Read `$shipped`, not just `$units`. The opt-in list decides what this install *starts*; it
    # must not decide what it leaves running on the previous release. `mediad` is the case that
    # found this: installed without `--all-units` it stayed up on the old binary, and the console
    # it served announced "this page speaks API v41 and the robot speaks v73" — a page and a set of
    # daemons from two releases, which is what the restart above exists to prevent.
    #
    # Timers and units without `[Install]` stay out: something other than this install drives
    # their lifecycle, and restarting `robot-boot-check.timer` sets its deadline to now, firing a
    # rollback check into daemons that are still coming up.
    was_running=""
    for unit in $units $shipped; do
        [ -f "${UNIT_DIR}/${unit}" ] || continue
        case "$unit" in *.timer) continue ;; esac
        grep -q '^\[Install\]' "${UNIT_DIR}/${unit}" || continue
        case " $was_running " in *" ${unit} "*) continue ;; esac
        if systemctl is-active --quiet "$unit"; then
            was_running="$was_running $unit"
        fi
    done

    fails=""
    for unit in $units; do
        [ -f "${UNIT_DIR}/${unit}" ] || continue
        grep -q '^\[Install\]' "${UNIT_DIR}/${unit}" || continue
        systemctl enable --now "$unit" || fails="$fails $unit"
    done
    for unit in $was_running; do
        systemctl restart "$unit" || fails="$fails $unit"
    done
    if [ "$WITH_UPDATER" = yes ] && [ -f "${UNIT_DIR}/robot-boot-check.timer" ]; then
        # Enabled, not started: an `OnBootSec=` timer started past its deadline fires at once,
        # which is a rollback check running against daemons that are still coming up.
        systemctl enable robot-boot-check.timer || warn "could not enable robot-boot-check.timer"
    fi
    [ -z "$fails" ] || warn "these units did not start:$fails"

    sleep 2
    say "health"
    # `robotctl health` exits non-zero whenever anything is not green, and on a board with no
    # servos attached nothing is — so a bare `|| warn` turned a correct answer into what looked
    # like a failed install and sent the reader to the journal for a fault that does not exist.
    # Read the answer instead of the exit code.
    if health="$(/usr/local/bin/robotctl health 2>&1)"; then
        printf '%s\n' "$health" | sed 's/^/  /'
    else
        printf '%s\n' "$health" | sed 's/^/  /'
        case "$health" in
            *"no robot on the motor bus"*)
                say "expected: nothing is on the servo bus yet"
                printf '  Attach the HAT and its servos, then: sudo robotctl health\n'
                ;;
            *"cannot reach robotd"*)
                warn "robotd is not answering on its socket — that is a real failure.
  systemctl status robotd --no-pager
  journalctl -u robotd -n 40 --no-pager"
                ;;
            *)
                warn "health is not green; the output above says which part"
                ;;
        esac
    fi
fi

# ── the phone app ────────────────────────────────────────────────────────────────────
#
# On by default, and after the daemons rather than among them: this is the one group of settings
# that exists for a *client* instead of for the robot. `--no-app` is the minimal robot-only path.
# Runs even with `--no-start`, because most of it is configuration; `app-support.sh` is the one
# place that decides what it can turn on.
if [ "$APP" = yes ] && [ "$DRY" = no ]; then
    printf '\n'
    if [ -f "${BUNDLE}/app-support.sh" ]; then
        sh "${BUNDLE}/app-support.sh" install ||
            warn "app-support.sh failed — the app will not find this robot ready.
  Re-run it on its own: sudo ./app-support.sh install"
    else
        warn "this bundle carries no app-support.sh; rebuild with a release that has one"
    fi
fi

# ── what an operator needs to know next ──────────────────────────────────────────────
printf '\n'
say "installed ${VERSION}"
printf '  config   : %s\n' "${CONFIG_DIR}/robotd.toml"
printf '  release  : %s\n' "${INSTALL_DIR}"
if [ "$needs_reboot" = 1 ]; then
    printf '\n  \033[33mreboot required:\033[0m the motor UART overlay is set but not active.\n'
    printf '  sudo reboot\n'
fi
printf '\n  Verify, in this order:\n'
printf '    sudo journalctl -u robotd -b --no-pager | grep -E "protocol|servo|IMU"\n'
printf '    sudo robotctl health          # servos answering, imu.ready\n'
printf '    sudo robotctl monitor         # gravity: upright [0,0,-1]\n'
printf '  After this first install, pushes from the build machine are\n'
printf '    scripts/dev-push.sh user@<board>\n'
printf '  which keeps the signature check and the rollback this path has none of.\n'
printf '\n  \033[33mnote:\033[0m %s/robotd.toml comes from this bundle and uses\n' "$CONFIG_DIR"
printf '  keys ([bus.imu]) only a build from this branch understands. A release older than\n'
printf '  the one installed here would refuse to start against it — the config and the\n'
printf '  binaries travel together.\n'

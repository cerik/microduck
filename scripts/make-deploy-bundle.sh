#!/bin/sh
# Build a self-contained deployment bundle for a Radxa Zero 3W and nothing else.
#
#   ./scripts/make-deploy-bundle.sh                       # cross-compile, tar.gz into dist/
#   ./scripts/make-deploy-bundle.sh --ort onnxruntime-linux-aarch64-1.28.0.tgz
#   ./scripts/make-deploy-bundle.sh --policies ~/policies # local ONNX set to carry along
#   ./scripts/make-deploy-bundle.sh --docker              # no zig on this machine
#   ./scripts/make-deploy-bundle.sh --no-build            # re-package what target/ already holds
#   ./scripts/make-deploy-bundle.sh --servo-web DIR       # carry servo-web as tools/servo-web (optional)
#
# Output: `dist/microduck-bundle-<sha7>-<YYYYMMDD-HHMMSS>-aarch64.tar.gz` (time is build start;
# DUCK_BUILD_TZ overrides the default Asia/Shanghai). Copy it to the board, unpack, run
# `install.sh`. No signature, no GitHub release, no network on the board — which is the point:
# this is the path for a board that has never seen a release, where `dev-push.sh` cannot help
# because there is no `updaterd` to apply it.
#
# **Why not `xtask package`.** That builds the *signed release artifact* the updater installs,
# and on a fresh board the updater is exactly what is missing. This bundle installs the same
# binaries into the same layout `install.sh` would have produced, by hand, once. After the first
# bundle, `scripts/dev-push.sh` works and is the thing to use — it keeps the signature check,
# the health gate and the rollback.
#
# **What it does not do.** No vendor kernel, no audio codec, no camera, no ToF, no Bluetooth
# tuning: those are `scripts/setup-board.sh`'s job and several of them are Radxa-specific and
# slow. The bundle does the two board steps robotd cannot work without (the `uart2-m0` overlay
# and taking the serial console off the motor UART), and stops there. `install.sh --setup-board`
# runs the full bring-up afterwards if the robot is to have a voice, a camera or a pad.
set -eu

cd "$(dirname "$0")/.."

OUT=dist
BUILD=yes
DOCKER=no
ORT_TGZ=""
POLICIES_DIR=""
SERVO_WEB=""
PROFILE=radxa-hd1910

while [ $# -gt 0 ]; do
    case "$1" in
        --out)          shift; OUT="$1" ;;
        --no-build)     BUILD=no ;;
        --docker)       DOCKER=yes ;;
        --ort)          shift; ORT_TGZ="$1" ;;
        --policies)     shift; POLICIES_DIR="$1" ;;
        --servo-web)    shift; SERVO_WEB="$1" ;;
        --profile)      shift; PROFILE="$1" ;;
        -h|--help)      sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31merror:\033[0m %s\n' "$*" >&2; exit 1; }

# ── the version this bundle calls itself ───────────────────────────────────────────────
#
# Not the release version scheme: this artifact never goes through the updater, so a
# `-bundle.<epoch>` prerelease is the honest label. The epoch is in it so two bundles built from
# the same commit are distinguishable — which is what someone comparing two boards needs.
SHA="$(git rev-parse HEAD)"
SHA7="$(git rev-parse --short=7 HEAD)"
# Read from the workspace manifest rather than `cargo metadata`: the members inherit
# `version.workspace = true`, and this keeps the builder free of a Python dependency — the one
# thing `dev-push.sh` needs python3 for, and the reason it cannot run on a bare container.
CRATE="$(awk '
    /^\[workspace\.package\]/ { inblock = 1; next }
    /^\[/                     { inblock = 0 }
    inblock && /^version *=/  { gsub(/[",]/, "", $3); print $3; exit }
' Cargo.toml)"
[ -n "$CRATE" ] || die "cannot read the workspace version from Cargo.toml"
EPOCH="$(date +%s)"
BUILD_TZ="${DUCK_BUILD_TZ:-Asia/Shanghai}"
STAMP="$(TZ="$BUILD_TZ" date +%Y%m%d-%H%M%S)"
VERSION="${CRATE}-bundle.${EPOCH}.g${SHA7}"
STAGE="target/bundle/${VERSION}"
PAYLOAD="${STAGE}/payload"

# ── build ──────────────────────────────────────────────────────────────────────────────
#
# `cargo board` is `zigbuild --release --target aarch64-unknown-linux-gnu.2.31`: the glibc floor
# is the reason not to use plain `cargo build --target`, which links against whatever the build
# host has and loads on this laptop and not on the board.
if [ "$BUILD" = yes ]; then
    if [ "$DOCKER" = no ]; then
        command -v cargo-zigbuild >/dev/null 2>&1 || die "cargo-zigbuild is not installed.
  cargo install cargo-zigbuild --locked  and  pip install ziglang  (then symlink \`zig\`),
  or pass --docker and skip the toolchain entirely."
        command -v zig >/dev/null 2>&1 || die "zig is not on PATH; see cargo-zigbuild's README,
  or pass --docker."

        # `mediad` cross-compiles against the board's own GStreamer headers, and that dependency is
        # unconditional on Linux (mediad/Cargo.toml gates it by target, not by feature) — so
        # without the sysroot the only way to build the rest is to name the packages.
        #
        # Named, not `--workspace --exclude mediad`: `--workspace` would also pull in `duckctl`,
        # which the workspace's `default-members` leaves out on purpose — it is the client a
        # developer runs on their laptop, and cross-compiling a Bluetooth stack for the board is
        # both pointless and a build failure.
        # `padd` and `netpadd` also sit out: both link libudev through `gilrs`, so they need the
        # same sysroot `mediad` does. Without it they fail at `pkg-config has not been configured
        # to support cross-compilation`, which is a confusing way to learn about a missing sysroot.
        NO_MEDIA_PKGS="-p updater -p robotctl -p robotd -p configd -p btd \
-p sounds -p pet-detect -p tof -p nfc"

        if ! sh scripts/cross-sysroot.sh --check >/dev/null 2>&1; then
            warn "no aarch64 sysroot; building without mediad, padd and netpadd.
  Run \`sh scripts/cross-sysroot.sh\` once to include them."
            SKIP_MEDIA=yes
        else
            eval "$(sh scripts/cross-sysroot.sh | grep '^export')"
            SKIP_MEDIA=no
        fi

        say "building for aarch64 (zigbuild)"
        # `option_env!("DUCK_REVISION")` is invisible to cargo: changing it does not recompile the
        # crate that embeds it, so an incremental rebuild after a commit leaves `robotctl`
        # reporting the new revision and `robotd` the previous one — inside the same package.
        # Touching each binary's root source makes every shipped daemon report *this* build's
        # revision; their dependencies stay cached, so the cost is the workspace's own crates.
        for f in */src/main.rs */src/bin/*.rs; do
            [ -f "$f" ] && touch "$f"
        done
        if [ "$SKIP_MEDIA" = no ]; then
            DUCK_REVISION="$SHA" cargo board --bins
        else
            # shellcheck disable=SC2086  # the package list is a list on purpose
            DUCK_REVISION="$SHA" cargo board --bins $NO_MEDIA_PKGS
        fi
        BIN="target/aarch64-unknown-linux-gnu/release"
    else
        command -v docker >/dev/null 2>&1 || die "--docker needs a running Docker daemon"
        say "building for aarch64 (docker, board userland)"
        BIN="target/docker/aarch64-unknown-linux-gnu/release"
        docker build -q -t duck-dev-build -f scripts/dev-build.Dockerfile scripts/ >/dev/null
        # The container has libudev but not GStreamer, so it is the no-mediad build by
        # construction. That is the trade the Dockerfile documents; add the gstreamer dev
        # packages there to include the camera.
        docker run --rm --platform linux/arm64 \
            -v "$PWD:/src" -w /src \
            -v duck-dev-cargo-registry:/usr/local/cargo/registry \
            -e CARGO_TARGET_DIR=/src/target/docker \
            -e DUCK_REVISION="$SHA" \
            duck-dev-build \
            cargo build --release --target aarch64-unknown-linux-gnu --bins $NO_MEDIA_PKGS
    fi
else
    BIN="target/aarch64-unknown-linux-gnu/release"
    say "re-using $BIN (--no-build)"
    # `--no-build` is for iterating on policies, the profile or the board-side installer, which
    # do not touch Rust. Shipping binaries older than the source is the one thing it can get
    # wrong, and it gets it wrong silently: the package is named after the current commit while
    # the daemons inside report an older revision. Refuse instead.
    [ -x "${BIN}/robotd" ] || die "no ${BIN}/robotd; run without --no-build"
    stale="$(find . -path ./target -prune -o -type f \
                  \( -name '*.rs' -o -name Cargo.toml -o -name Cargo.lock \) \
                  -newer "${BIN}/robotd" -print 2>/dev/null | head -5 || true)"
    if [ -n "$stale" ]; then
        printf '%s\n' "$stale" | sed 's/^/    /' >&2
        die "the files above are newer than ${BIN}/robotd, so these binaries are stale.
  Build them (drop --no-build), or check out the revision they came from."
    fi
fi

[ -d "$BIN" ] || die "$BIN does not exist; run without --no-build"

# ── stage the payload ──────────────────────────────────────────────────────────────────
rm -rf "$STAGE"
mkdir -p "$PAYLOAD"/bin "$PAYLOAD"/systemd/sysusers.d "$PAYLOAD"/deploy \
         "$PAYLOAD"/scripts "$PAYLOAD"/models "$STAGE"/profiles

# The same binary list `scripts/dev-push.sh` and the release workflows carry, so what a bundle
# installs and what an update installs cannot drift. Missing ones are skipped with a warning
# rather than aborting: `--docker` without the sysroot cannot produce `mediad`, and a robot with
# no camera does not need it.
missing=""
for bin in updaterd robotctl robotd configd btd padd netpadd mediad sounds pet-detect \
           pet-features tofd nfcd; do
    if [ -x "${BIN}/${bin}" ] || [ -f "${BIN}/${bin}" ]; then
        cp "$BIN/$bin" "$PAYLOAD/bin/"
    else
        missing="$missing $bin"
    fi
done
[ -z "$missing" ] || warn "not built, left out of the bundle:$missing"

# Units and the accounts they name.
for unit in updater/systemd/*.service updater/systemd/*.timer \
            robotd/systemd/*.service configd/systemd/*.service btd/systemd/*.service \
            padd/systemd/*.service netpadd/systemd/*.service mediad/systemd/*.service \
            tof/systemd/*.service nfc/systemd/*.service; do
    [ -f "$unit" ] || continue
    cp "$unit" "$PAYLOAD/systemd/"
done
for conf in updater/systemd/sysusers.d/*.conf btd/systemd/sysusers.d/*.conf \
            padd/systemd/sysusers.d/*.conf netpadd/systemd/sysusers.d/*.conf \
            mediad/systemd/sysusers.d/*.conf tof/systemd/sysusers.d/*.conf \
            nfc/systemd/sysusers.d/*.conf; do
    [ -f "$conf" ] || continue
    cp "$conf" "$PAYLOAD/systemd/sysusers.d/"
done

# Config, plus the recovery scripts the units and `robotctl` reach for.
#
# No `robotd.toml.full`: the profile copied into `profiles/` below is the whole annotated
# template with its board's values switched on, and it is the only robotd.toml a board gets.
cp deploy/updater.toml "$PAYLOAD/deploy/updater.toml.example"
cp deploy/journald.conf.d/10-robot.conf "$PAYLOAD/deploy/"
# The trust anchor `updaterd` refuses to start without: "no trusted keys in /etc/robot/trusted_keys
# -- refusing to run with an empty trust anchor". A board installed without them answers every
# `hello` with "Updater is not answering", which is the first call a client makes.
#
# All three, not the one that signs today: a robot can verify only against the set baked into it,
# so carrying the spares is the one chance to make key rotation possible without re-flashing.
if [ -d deploy/trusted_keys ]; then
    mkdir -p "$PAYLOAD/deploy/trusted_keys"
    cp deploy/trusted_keys/*.pub "$PAYLOAD/deploy/trusted_keys/" 2>/dev/null || true
fi
for script in robot-rescue robot-boot-check setup-login.sh setup-quiet-boot.sh \
              setup-board.sh seed-policies.sh seed-detector.sh; do
    [ -f "scripts/$script" ] && cp "scripts/$script" "$PAYLOAD/scripts/"
done
[ -f deploy/profiles/"$PROFILE".toml ] || die "no deploy/profiles/$PROFILE.toml"
cp deploy/profiles/"$PROFILE".toml "$STAGE/profiles/"

for model in pet-detect/models/pet_detect.onnx duck-control/models/pickup_detector.onnx; do
    [ -f "$model" ] && cp "$model" "$PAYLOAD/models/"
done

# ONNX Runtime, if the caller has the tarball. Worth carrying: `setup-board.sh` dies when it
# cannot download it, and a board on a bench with no route to github.com otherwise comes up
# unable to run any policy at all.
if [ -n "$ORT_TGZ" ]; then
    [ -f "$ORT_TGZ" ] || die "no such ONNX Runtime tarball: $ORT_TGZ"
    say "bundling ONNX Runtime from $ORT_TGZ"
    mkdir -p "$STAGE/ort"
    tmp="$(mktemp -d)"
    tar -xzf "$ORT_TGZ" -C "$tmp" || die "cannot unpack $ORT_TGZ"
    found="$(find "$tmp" -name 'libonnxruntime.so.*' -type f | head -1)"
    [ -n "$found" ] || die "no libonnxruntime.so.* in $ORT_TGZ"
    cp "$found" "$STAGE/ort/"
    rm -rf "$tmp"
fi

# A local policy set, for a robot that should walk on first boot without reaching the Hub.
if [ -n "$POLICIES_DIR" ]; then
    [ -d "$POLICIES_DIR" ] || die "no such policy directory: $POLICIES_DIR"
    say "bundling policies from $POLICIES_DIR"
    mkdir -p "$STAGE/policies"
    cp "$POLICIES_DIR"/*.onnx "$STAGE/policies/" 2>/dev/null || die "no .onnx in $POLICIES_DIR"
    [ -f "$POLICIES_DIR/manifest.json" ] && cp "$POLICIES_DIR/manifest.json" "$STAGE/policies/"
    # Provenance travels with the weights: which training run and which sha256 each graph
    # came from. The board never reads it, but a robot behaving oddly is diagnosed by
    # comparing these hashes against the daemon's own revision.
    [ -f "$POLICIES_DIR/EXPORTS.json" ] && cp "$POLICIES_DIR/EXPORTS.json" "$STAGE/policies/"
fi

# Normalised, not copied: a Windows checkout with `core.autocrlf` holds this file with CRLF
# endings, and `#!/bin/sh\r` is a shebang no kernel can execute — the failure reads as "cannot
# execute: no such file or directory" against a file that is plainly there.
tr -d '\r' < scripts/deploy-bundle-install.sh > "$STAGE/install.sh"
chmod 755 "$STAGE/install.sh"

# Deploy-time helpers, next to `install.sh` and nothing more: run one while setting the board up,
# then delete the whole unpacked directory. None of them is installed, so none belongs in the
# payload — `setup-gstreamer.sh` leaves its own copy at /usr/local/sbin/robot-setup-gstreamer for
# later re-checks, which is why running it from here is enough.
#
# Sources: everything that ends up *inside* the bundle is defined by this repository, so
# `status.sh` and `uninstall.sh` live in `deploy/`. The packaging kit under `microduck_build`
# is the build machine's tooling and ships nothing.
for helper in status.sh uninstall.sh setup-gstreamer.sh app-support.sh migrate-network.sh; do
    case "$helper" in
        status.sh|uninstall.sh) src="deploy/${helper}" ;;
        *)                      src="scripts/${helper}" ;;
    esac
    tr -d '\r' < "$src" > "$STAGE/${helper}"
    chmod 755 "$STAGE/${helper}"
done
# Optional servo-web toolkit: an on-demand online calibration web service. It is carried for the
# operator to start by hand when needed — it is deliberately outside payload/, install.sh never
# copies or starts it, and the noisy local state directories are not packaged.
if [ -n "$SERVO_WEB" ]; then
    [ -d "$SERVO_WEB" ] || die "no such servo-web directory: $SERVO_WEB"
    [ -f "$SERVO_WEB/server.py" ] || die "no server.py in $SERVO_WEB (not the servo-web toolkit?)"
    say "bundling servo-web toolkit from $SERVO_WEB"
    mkdir -p "$STAGE/tools/servo-web"
    ( cd "$SERVO_WEB" && tar -cf - \
        --exclude='./.git' --exclude='./calib' --exclude='./logs' \
        --exclude='./.venv' --exclude='./.pytest_cache' \
        --exclude='./__pycache__' --exclude='*/__pycache__' \
        --exclude='*.pyc' --exclude='./poses/.trash' \
        --exclude='./imu-jlink.json' --exclude='./imu-jlink.local.json' \
        --exclude='./8081.pid' --exclude='./8081.log' . ) |
        tar -C "$STAGE/tools/servo-web" -xf -
    # The bundle may be built from a checkout whose shell scripts lost their executable bit;
    # make the start/stop helpers runnable in the unpacked bundle regardless.
    find "$STAGE/tools/servo-web" -type f -name '*.sh' -exec chmod 755 {} +
else
    warn "no --servo-web toolkit given; bundle will not carry the optional servo-web calibration tool"
fi
printf '%s\n' "$VERSION" > "$STAGE/VERSION"
printf 'revision=%s\nbuilt=%s\nprofile=%s\n' "$SHA" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    "$PROFILE" > "$STAGE/BUILD-INFO"

# Every file the installer will run or execute, hashed, so a truncated copy is caught on the
# board rather than halfway through an install.
#
# The deploy-time helpers above are excluded, and that is deliberate: `sha256sum -c` fails on a
# *missing* file, so hashing them would mean an operator who moved one after using it made the
# next `install.sh` refuse with "the bundle is damaged". They are scripts to read and run, not
# things the daemon depends on. The optional `tools/` toolkit is excluded for the same reason:
# install.sh does not use it, and the operator may move or delete it after enabling it.
( cd "$STAGE" && find . -type f ! -name MANIFEST.sha256 \
        ! -path './status.sh' ! -path './uninstall.sh' ! -path './setup-gstreamer.sh' \
        ! -path './app-support.sh' ! -path './migrate-network.sh' \
        ! -path './tools/*' |
        sed 's|^\./||' | sort |
    while IFS= read -r f; do sha256sum "$f"; done > MANIFEST.sha256 )

mkdir -p "$OUT"
# Named by source commit and build start time in human-readable form, so the archive is easy to
# identify and two builds of one commit stay distinct. VERSION inside keeps the epoch prerelease
# that names the installed release directory (`bundle-${VERSION}`).
TAR="${OUT}/microduck-bundle-${SHA7}-${STAMP}-aarch64.tar.gz"
say "packing $TAR"
tar -czf "$TAR" -C "$STAGE" .
# No `latest` symlink on purpose: it makes `dist/microduck-bundle-*.tar.gz` match two paths, and
# the board-side `tar xzf /tmp/microduck-bundle-*.tar.gz` then reads one archive twice (or a
# symlink scp cannot open). One file per build, and its name is printed above.

say "done"
printf '  version : %s\n' "$VERSION"
printf '  bundle  : %s (%s)\n' "$TAR" "$(du -h "$TAR" | cut -f1)"
printf '  payload : %s binaries, %s units\n' \
    "$(ls -1 "$PAYLOAD/bin" | wc -l | tr -d ' ')" \
    "$(ls -1 "$PAYLOAD/systemd"/*.service "$PAYLOAD/systemd"/*.timer 2>/dev/null | wc -l | tr -d ' ')"
printf '\n  Next, on the build machine:\n'
printf '    scp %s radxa@192.168.3.182:/tmp/\n' "$(basename "$TAR")"
printf '  Then, on the board:\n'
printf "    mkdir -p ~/duck-bundle && tar xzf /tmp/%s -C ~/duck-bundle\n" "$(basename "$TAR")"
printf '    cd ~/duck-bundle && sudo ./install.sh\n'

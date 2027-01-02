#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Idempotent, transactional live deployment script for Lenovo Xiaoxin Pad Pro 12.7 2025 (TB375FC) buntOS.
# Stages stripped release binaries (bunt-comp, bunt-shell, bunt-settings, buntd-agent), auto-brightness daemon,
# boot units, charge guard, input rules and session configuration with per-generation backup and automatic rollback.
# The stock shell and settings executables remain available through their existing launcher guards.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

HOST="root@172.16.42.1"
TARGET_USER="${BUNTOS_TARGET_USER:-buntos}"
LIMA_VM="buntos-dev"
LIMA_RELEASE_DIR="${BUNTOS_LIMA_RELEASE_DIR:-/var/tmp/buntos-build/cargo-target/release}"
RELOAD_SHELL=1
RELOAD_COMP=0
DRY_RUN=0
SEED_USER_DEFAULTS=0
INSTALL_USB_FALLBACK=0
ROLLBACK_LATEST=0
ALLOW_DIRTY=0

usage() {
  cat <<'EOF'
Usage: deploy-live.sh [options]

Options:
  --host <root@ip>         SSH target (default: root@172.16.42.1)
  --user <username>        Desktop user on target (default: $BUNTOS_TARGET_USER or buntos)
  --lima-vm <name>         Lima VM holding aarch64 release artifacts (default: buntos-dev)
  --release-dir <path>     Path to cargo release dir inside Lima/Linux
  --no-reload-shell        Stage bunt-shell without triggering 500ms hot-respawn
  --reload-comp            Also terminate bunt-comp to reload the full Wayland session (CLOSES APPS!)
  --seed-user-defaults     Explicitly overwrite user foot.ini/.tmux.conf and apply tablet GSettings defaults
  --usb-net-fallback       Stage the supervisor script for an existing USB fallback service
  --rollback-latest        Restore the latest committed generation's system files and reload unit definitions
  --allow-dirty            Allow deploying from a dirty git working tree (not recommended for production)
  --dry-run                Validate inputs, strip staging bundle, and run remote preflight without mutating
  -h, --help               Show this help

The Wi-Fi recovery and slot units take effect on the next boot. This deploy
leaves the charge guard and USB fallback service running. Package selection
and removal are handled by the full-image profile.

Committed rollback preserves user preferences and running processes.
Save open work before rebooting to load the restored system and compositor.
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --host)
      [ "$#" -ge 2 ] || { echo "deploy-live.sh: --host requires a value" >&2; exit 2; }
      HOST="$2"; shift 2 ;;
    --user)
      [ "$#" -ge 2 ] || { echo "deploy-live.sh: --user requires a value" >&2; exit 2; }
      TARGET_USER="$2"; shift 2 ;;
    --lima-vm)
      [ "$#" -ge 2 ] || { echo "deploy-live.sh: --lima-vm requires a value" >&2; exit 2; }
      LIMA_VM="$2"; shift 2 ;;
    --release-dir)
      [ "$#" -ge 2 ] || { echo "deploy-live.sh: --release-dir requires a value" >&2; exit 2; }
      LIMA_RELEASE_DIR="$2"; shift 2 ;;
    --no-reload-shell)
      RELOAD_SHELL=0; shift ;;
    --reload-comp)
      RELOAD_COMP=1; shift ;;
    --seed-user-defaults)
      SEED_USER_DEFAULTS=1; shift ;;
    --usb-net-fallback)
      INSTALL_USB_FALLBACK=1; shift ;;
    --rollback-latest)
      ROLLBACK_LATEST=1; shift ;;
    --allow-dirty)
      ALLOW_DIRTY=1; shift ;;
    --dry-run)
      DRY_RUN=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      echo "deploy-live.sh: unknown option: $1" >&2
      usage >&2
      exit 2 ;;
  esac
done

if [[ ! "$TARGET_USER" =~ ^[a-z_][a-z0-9_-]*$ ]]; then
  echo "deploy-live.sh: invalid --user '${TARGET_USER}'" >&2
  exit 2
fi

if [ "$ROLLBACK_LATEST" -eq 1 ] && { [ "$DRY_RUN" -eq 1 ] || [ "$RELOAD_COMP" -eq 1 ] ||
    [ "$SEED_USER_DEFAULTS" -eq 1 ] || [ "$INSTALL_USB_FALLBACK" -eq 1 ]; }; then
  echo 'deploy-live.sh: --rollback-latest cannot be combined with deployment actions' >&2
  exit 2
fi

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=8)

if [ "$ROLLBACK_LATEST" -eq 0 ]; then

DEPLOY_GIT_REV="unknown"
DEPLOY_GIT_BRANCH="unknown"
if git -C "$REPO_ROOT" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  if [ "$ALLOW_DIRTY" -eq 0 ] && [ -n "$(git -C "$REPO_ROOT" status --porcelain)" ]; then
    echo "deploy-live.sh: refusing to deploy from a dirty git working tree in ${REPO_ROOT}!" >&2
    echo "  Commit/merge your changes first, or pass --allow-dirty for temporary testing." >&2
    exit 1
  fi
  DEPLOY_GIT_REV="$(git -C "$REPO_ROOT" rev-parse --short=12 HEAD)"
  DEPLOY_GIT_BRANCH="$(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD)"
  if [ -n "$(git -C "$REPO_ROOT" status --porcelain)" ]; then
    DEPLOY_GIT_REV="${DEPLOY_GIT_REV}-dirty"
  fi
fi

IMAGE_OVERLAY="${REPO_ROOT}/image/mkosi.extra"
TB_OVERLAY="${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra"
TB_SYSTEMD="${TB_OVERLAY}/usr/lib/systemd/system"
TB_LIBEXEC="${TB_OVERLAY}/usr/libexec/buntos"
STYLUS_RULE="/usr/lib/udev/rules.d/70-buntos-tb375fc-internal-input.rules"
PACKAGEKIT_RULE="/usr/share/polkit-1/rules.d/49-buntos-packagekit.rules"

RELEASE_BINS=(bunt-comp bunt-shell bunt-settings buntd-agent)
if [ "$RELOAD_COMP" -eq 1 ]; then
  RELEASE_BINS+=(bunt-greeter bunt-lock)
fi

REQUIRED_FILES=(
  "${REPO_ROOT}/tools/tb375fc/tb-webapp-launch"
  "${REPO_ROOT}/tools/tb375fc/90-buntos-mozilla-wayland.sh"
  "${IMAGE_OVERLAY}${PACKAGEKIT_RULE}"
  "${IMAGE_OVERLAY}/usr/libexec/buntos/session-file-modes"
  "${IMAGE_OVERLAY}/usr/lib/environment.d/90-buntos-wayland.conf"
  "${IMAGE_OVERLAY}/etc/firefox-esr/buntos-touch.js"
  "${TB_OVERLAY}/etc/firefox-esr/buntos-refresh.js"
  "${TB_OVERLAY}/etc/profile.d/91-buntos-webkit-mesa.sh"
  "${TB_OVERLAY}/usr/lib/systemd/user-environment-generators/91-buntos-webkit-mesa"
  "${TB_OVERLAY}${STYLUS_RULE}"
  "${TB_SYSTEMD}/buntos-wifi-boot-kick.service"
  "${TB_SYSTEMD}/buntos-slot-keep.service"
  "${TB_LIBEXEC}/wifi-boot-kick"
  "${TB_LIBEXEC}/charge-guard"
  "${TB_LIBEXEC}/usb-host-watch"
  "${TB_LIBEXEC}/irq-balance"
  "${TB_SYSTEMD}/buntos-irq-balance.service"
  "${TB_SYSTEMD}/buntos-root-compression.service"
  "${TB_OVERLAY}/etc/udev/rules.d/90-tb375fc-ufs-rpm.rules"
  "${IMAGE_OVERLAY}/usr/lib/systemd/user/buntos-desktop-ready.target"
  "${TB_OVERLAY}/usr/sbin/buntos-factory"
  "${TB_OVERLAY}/usr/sbin/buntos-usb-workstation"
  "${REPO_ROOT}/tools/tb375fc/tb-app-launch"
  "${REPO_ROOT}/tools/tb375fc/tb-ux-ctl"
  "${REPO_ROOT}/tools/tb375fc/WeChatAppEx-wrapper"
  "${REPO_ROOT}/tools/tb375fc/90-buntos-wayland"
  "${REPO_ROOT}/tools/tb375fc/foot.ini"
  "${REPO_ROOT}/tools/tb375fc/tmux.conf"
  "${REPO_ROOT}/theme/gtk4-apps.css"
  "${REPO_ROOT}/theme/gtk3-apps.css"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/auto-brightness"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/greeter-brightness"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/lib/modprobe.d/tb375fc-scp.conf"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/wireplumber.service.d/no-root.conf"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/filter-chain.service.d/no-root.conf"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/sysctl.d/90-tb375fc-quiet.conf"
)
if [ "$INSTALL_USB_FALLBACK" -eq 1 ]; then
  REQUIRED_FILES+=("${REPO_ROOT}/tools/tb375fc/tb-usb-net-fallback")
fi

for f in "${REQUIRED_FILES[@]}"; do
  if [ ! -f "$f" ]; then
    echo "deploy-live.sh: missing required source file: $f" >&2
    exit 1
  fi
done

STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/tb375fc-deploy.XXXXXX")"
cleanup() {
  rm -rf "$STAGE_DIR"
}
trap cleanup EXIT

mkdir -p "${STAGE_DIR}/payload/bin" \
         "${STAGE_DIR}/payload/libexec" \
         "${STAGE_DIR}/payload/tools" \
         "${STAGE_DIR}/payload/theme" \
         "${STAGE_DIR}/payload/systemd" \
         "${STAGE_DIR}/payload/sbin" \
         "${STAGE_DIR}/payload/modprobe" \
         "${STAGE_DIR}/payload/sysctl"

echo "[1/5] Preparing stripped aarch64 release binaries & staging payload..."
if [ "$(uname -s)" = "Darwin" ]; then
  for bin in "${RELEASE_BINS[@]}"; do
    limactl shell "$LIMA_VM" -- bash -c '
      set -euo pipefail
      src="$1"
      [ -x "$src" ] || { echo "Missing binary in Lima: $src" >&2; exit 1; }
      tmp="$(mktemp /tmp/tb375fc-strip.XXXXXX)"
      trap "rm -f \"$tmp\"" EXIT
      cp -f "$src" "$tmp"
      strip --strip-unneeded "$tmp"
      cat "$tmp"
    ' _ "${LIMA_RELEASE_DIR}/${bin}" > "${STAGE_DIR}/payload/bin/${bin}"
    chmod 0755 "${STAGE_DIR}/payload/bin/${bin}"
  done
else
  for bin in "${RELEASE_BINS[@]}"; do
    src="${LIMA_RELEASE_DIR}/${bin}"
    [ -x "$src" ] || { echo "Missing binary: $src" >&2; exit 1; }
    cp -f "$src" "${STAGE_DIR}/payload/bin/${bin}"
    strip --strip-unneeded "${STAGE_DIR}/payload/bin/${bin}"
    chmod 0755 "${STAGE_DIR}/payload/bin/${bin}"
  done
fi

cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/auto-brightness" \
      "${STAGE_DIR}/payload/libexec/auto-brightness"
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/greeter-brightness" \
      "${STAGE_DIR}/payload/libexec/greeter-brightness"
cp -f "${REPO_ROOT}/tools/tb375fc/tb-ux-ctl" "${STAGE_DIR}/payload/tools/tb-ux-ctl"
chmod 0755 "${STAGE_DIR}/payload/libexec/auto-brightness" "${STAGE_DIR}/payload/libexec/greeter-brightness" "${STAGE_DIR}/payload/tools/tb-ux-ctl"
python3 -m py_compile "${STAGE_DIR}/payload/libexec/auto-brightness" "${STAGE_DIR}/payload/libexec/greeter-brightness" "${STAGE_DIR}/payload/tools/tb-ux-ctl"
rm -rf "${STAGE_DIR}/payload/libexec/__pycache__" "${STAGE_DIR}/payload/tools/__pycache__"

# Verify every staged binary is a valid non-empty AArch64 ELF (e_machine == 0xB7 == 183)
# and record SHA-256 digests for post-deploy verification.
python3 - "${STAGE_DIR}/payload" "${RELEASE_BINS[@]}" <<'PY'
import hashlib, os, struct, sys

payload = sys.argv[1]
digests = {}

for name in sys.argv[2:]:
    p = os.path.join(payload, "bin", name)
    st = os.stat(p)
    if st.st_size < 1024 * 1024:
        raise SystemExit(f"{name}: unexpectedly small ({st.st_size} bytes)")
    with open(p, "rb") as f:
        hdr = f.read(20)
        f.seek(0)
        h = hashlib.sha256()
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    if hdr[:4] != b"\x7fELF" or hdr[4] != 2 or hdr[5] != 1:
        raise SystemExit(f"{name}: not a 64-bit little-endian ELF")
    (e_type, e_machine) = struct.unpack("<HH", hdr[16:20])
    if e_type not in (2, 3):
        raise SystemExit(f"{name}: expected ET_EXEC (2) or ET_DYN (3), got e_type={e_type}")
    if e_machine != 183:
        raise SystemExit(f"{name}: expected EM_AARCH64 (183), got {e_machine}")
    digests[name] = h.hexdigest()
    print(f"  verified {name}: ELF64 AArch64, {st.st_size / (1024*1024):.2f} MiB, sha256={digests[name][:12]}")

for subdir, helper in (("libexec", "auto-brightness"), ("libexec", "greeter-brightness"), ("tools", "tb-ux-ctl")):
    hp = os.path.join(payload, subdir, helper)
    with open(hp, "rb") as f:
        digests[helper] = hashlib.sha256(f.read()).hexdigest()
    print(f"  verified {helper}: Python syntax OK, sha256={digests[helper][:12]}")

with open(os.path.join(payload, "digests.env"), "w", encoding="utf-8") as out:
    out.write(f"EXPECTED_COMP_SHA='{digests['bunt-comp']}'\n")
    out.write(f"EXPECTED_SHELL_SHA='{digests['bunt-shell']}'\n")
    out.write(f"EXPECTED_SETTINGS_SHA='{digests['bunt-settings']}'\n")
    out.write(f"EXPECTED_AGENT_SHA='{digests['buntd-agent']}'\n")
    out.write(f"EXPECTED_GREETER_SHA='{digests.get('bunt-greeter', '')}'\n")
    out.write(f"EXPECTED_LOCK_SHA='{digests.get('bunt-lock', '')}'\n")
    out.write(f"EXPECTED_AB_SHA='{digests['auto-brightness']}'\n")
    out.write(f"EXPECTED_GB_SHA='{digests['greeter-brightness']}'\n")
    out.write(f"EXPECTED_UX_CTL_SHA='{digests['tb-ux-ctl']}'\n")
PY

# shellcheck disable=SC1091
source "${STAGE_DIR}/payload/digests.env"

cp -f "${REPO_ROOT}/tools/tb375fc/tb-webapp-launch" "${STAGE_DIR}/payload/tools/tb-webapp-launch"
cp -f "${REPO_ROOT}/tools/tb375fc/90-buntos-mozilla-wayland.sh" "${STAGE_DIR}/payload/tools/90-buntos-mozilla-wayland.sh"
cp -f "${IMAGE_OVERLAY}${PACKAGEKIT_RULE}" "${STAGE_DIR}/payload/tools/packagekit.rules"
cp -f "${TB_OVERLAY}${STYLUS_RULE}" "${STAGE_DIR}/payload/tools/internal-input.rules"
cp -f "${IMAGE_OVERLAY}/usr/libexec/buntos/session-file-modes" "${STAGE_DIR}/payload/libexec/session-file-modes"
cp -f "${IMAGE_OVERLAY}/usr/lib/environment.d/90-buntos-wayland.conf" "${STAGE_DIR}/payload/tools/90-buntos-wayland.conf"
cp -f "${IMAGE_OVERLAY}/etc/firefox-esr/buntos-touch.js" "${STAGE_DIR}/payload/tools/buntos-touch.js"
cp -f "${TB_OVERLAY}/etc/firefox-esr/buntos-refresh.js" "${STAGE_DIR}/payload/tools/buntos-refresh.js"
cp -f "${TB_OVERLAY}/etc/profile.d/91-buntos-webkit-mesa.sh" "${STAGE_DIR}/payload/tools/91-buntos-webkit-mesa.sh"
cp -f "${TB_OVERLAY}/usr/lib/systemd/user-environment-generators/91-buntos-webkit-mesa" "${STAGE_DIR}/payload/tools/91-buntos-webkit-mesa"
cp -f "${REPO_ROOT}/tools/tb375fc/tb-app-launch" "${STAGE_DIR}/payload/tools/tb-app-launch"
cp -f "${REPO_ROOT}/tools/tb375fc/WeChatAppEx-wrapper" "${STAGE_DIR}/payload/tools/WeChatAppEx-wrapper"
cp -f "${REPO_ROOT}/tools/tb375fc/90-buntos-wayland" "${STAGE_DIR}/payload/tools/90-buntos-wayland"
cp -f "${REPO_ROOT}/tools/tb375fc/foot.ini" "${STAGE_DIR}/payload/tools/foot.ini"
cp -f "${REPO_ROOT}/tools/tb375fc/tmux.conf" "${STAGE_DIR}/payload/tools/tmux.conf"
cp -f "${REPO_ROOT}/theme/gtk4-apps.css" "${STAGE_DIR}/payload/theme/gtk4-apps.css"
cp -f "${REPO_ROOT}/theme/gtk3-apps.css" "${STAGE_DIR}/payload/theme/gtk3-apps.css"
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/wireplumber.service.d/no-root.conf" \
      "${STAGE_DIR}/payload/systemd/wireplumber-no-root.conf"
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/filter-chain.service.d/no-root.conf" \
      "${STAGE_DIR}/payload/systemd/filter-chain-no-root.conf"
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/usr/lib/modprobe.d/tb375fc-scp.conf" \
      "${STAGE_DIR}/payload/modprobe/tb375fc-scp.conf"
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/sysctl.d/90-tb375fc-quiet.conf" \
      "${STAGE_DIR}/payload/sysctl/90-tb375fc-quiet.conf"
cp -f "${TB_SYSTEMD}/buntos-wifi-boot-kick.service" "${TB_SYSTEMD}/buntos-slot-keep.service" \
      "${STAGE_DIR}/payload/systemd/"
bash -n "${TB_LIBEXEC}/charge-guard"
bash -n "${TB_LIBEXEC}/wifi-boot-kick"
bash -n "${TB_LIBEXEC}/usb-host-watch"
bash -n "${TB_LIBEXEC}/irq-balance"
cp -f "${TB_LIBEXEC}/irq-balance" "${STAGE_DIR}/payload/libexec/"
cp -f "${TB_SYSTEMD}/buntos-irq-balance.service" "${TB_SYSTEMD}/buntos-root-compression.service" "${IMAGE_OVERLAY}/usr/lib/systemd/user/buntos-desktop-ready.target" "${STAGE_DIR}/payload/systemd/"
cp -f "${TB_OVERLAY}/etc/udev/rules.d/90-tb375fc-ufs-rpm.rules" "${STAGE_DIR}/payload/tools/"
cp -f "${TB_LIBEXEC}/charge-guard" "${TB_LIBEXEC}/wifi-boot-kick" \
      "${TB_LIBEXEC}/usb-host-watch" "${STAGE_DIR}/payload/libexec/"
sh -n "${TB_OVERLAY}/usr/sbin/buntos-factory"
sh -n "${TB_OVERLAY}/usr/sbin/buntos-usb-workstation"
cp -f "${TB_OVERLAY}/usr/sbin/buntos-factory" "${TB_OVERLAY}/usr/sbin/buntos-usb-workstation" "${STAGE_DIR}/payload/sbin/"
if [ "$INSTALL_USB_FALLBACK" -eq 1 ]; then
  bash -n "${REPO_ROOT}/tools/tb375fc/tb-usb-net-fallback"
  cp -f "${REPO_ROOT}/tools/tb375fc/tb-usb-net-fallback" "${STAGE_DIR}/payload/tools/tb-usb-net-fallback"
fi

cat > "${STAGE_DIR}/payload/systemd/buntos-auto-brightness-override.conf" <<'EOF'
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
[Service]
ExecStart=
ExecStart=/usr/local/libexec/tb375fc/auto-brightness
EOF

cat > "${STAGE_DIR}/payload/systemd/buntos-greeter-brightness.service" <<'EOF'
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
[Unit]
Description=Set comfortable TB375FC greeter brightness before login
After=systemd-modules-load.service buntos-display.service systemd-backlight@backlight:backlight.service
Before=greetd.service

[Service]
Type=oneshot
ExecStart=/usr/local/libexec/tb375fc/greeter-brightness

[Install]
WantedBy=multi-user.target
EOF

echo "[2/5] Running remote preflight checks on ${HOST}..."
ssh "${SSH_OPTS[@]}" "$HOST" "TARGET_USER='${TARGET_USER}' bash -s" <<'PREFLIGHT'
set -euo pipefail

if [ "$(uname -m)" != "aarch64" ]; then
  echo "Remote host is not aarch64: $(uname -m)" >&2
  exit 1
fi

id -u "$TARGET_USER" >/dev/null
avail_kb="$(df -Pk /usr | awk 'NR==2 {print $4}')"
if [ "${avail_kb:-0}" -lt 524288 ]; then
  echo "Insufficient free space on /usr (${avail_kb} KiB < 512 MiB)" >&2
  exit 1
fi

resolve_session_path() {
  local sp
  sp="$(systemctl --user -M "${TARGET_USER}@" show-environment 2>/dev/null | sed -n 's/^PATH=//p' | head -n1 || true)"
  if [ -z "$sp" ]; then
    sp="$(su - "$TARGET_USER" -c 'printf %s "$PATH"' 2>/dev/null || true)"
  fi
  printf '%s' "$sp"
}

resolve_as_user() {
  local check_path="$1" name="$2"
  su - "$TARGET_USER" -c 'PATH="$1" command -v "$2" 2>/dev/null || true' _ "$check_path" "$name"
}

verify_wrapper() {
  local name="$1"
  local wrapper="/usr/local/bin/${name}"
  local stock="/usr/bin/${name}"
  local target="/usr/local/libexec/tb375fc/${name}"

  if [ ! -x "$wrapper" ]; then
    echo "Missing required wrapper ${wrapper}; refusing to deploy to ${target} without verified wrapper guard!" >&2
    exit 1
  fi
  if [ ! -f "$stock" ]; then
    echo "Missing stock binary ${stock}; cannot validate ${wrapper}!" >&2
    exit 1
  fi
  local session_path resolved
  session_path="$(resolve_session_path)"
  if [ -z "$session_path" ]; then
    echo "Unable to determine target user session PATH for ${TARGET_USER}!" >&2
    exit 1
  fi
  resolved="$(resolve_as_user "$session_path" "$name")"
  if [ "$resolved" != "$wrapper" ]; then
    echo "Wrapper ${wrapper} does not take precedence in ${TARGET_USER} session PATH (${session_path}); resolved=${resolved:-none}!" >&2
    exit 1
  fi
  local comp_pid comp_path comp_resolved
  comp_pid="$(pgrep -u "$(id -u "$TARGET_USER")" -x bunt-comp | head -n1 || true)"
  if [ -n "$comp_pid" ]; then
    if [ ! -r "/proc/${comp_pid}/environ" ]; then
      echo "Live bunt-comp PID ${comp_pid} environ is unreadable; refusing to assume wrapper PATH precedence!" >&2
      exit 1
    fi
    comp_path="$(tr '\0' '\n' < "/proc/${comp_pid}/environ" | sed -n 's/^PATH=//p' | head -n1 || true)"
    if [ -z "$comp_path" ]; then
      echo "Live bunt-comp PID ${comp_pid} has no PATH in environ; refusing to assume wrapper PATH precedence!" >&2
      exit 1
    fi
    comp_resolved="$(resolve_as_user "$comp_path" "$name")"
    if [ "$comp_resolved" != "$wrapper" ]; then
      echo "Wrapper ${wrapper} does not take precedence in live bunt-comp PATH (${comp_path}); resolved=${comp_resolved:-none}!" >&2
      exit 1
    fi
  fi
  bash -n "$wrapper" || { echo "Wrapper ${wrapper} has invalid shell syntax!" >&2; exit 1; }
  local actual_sha
  actual_sha="$(sha256sum "$stock" | awk '{print $1}')"
  python3 - "$name" "$wrapper" "$stock" "$target" "$actual_sha" <<'PY'
import sys
name, wrapper, stock, target, actual_sha = sys.argv[1:6]
actual = open(wrapper, "rb").read()
label = "shell" if name == "bunt-shell" else "settings"
canonical_plain = (
    "#!/bin/sh\n"
    f"# Revert to the packaged {label} on a system update.\n"
    f"if [ -x {target} ] && /usr/bin/sha256sum --status -c - <<'VERIFY'\n"
    f"{actual_sha}  {stock}\n"
    "VERIFY\n"
    "then\n"
    f'    exec {target} "$@"\n'
    "fi\n"
    f'exec {stock} "$@"\n'
).encode("utf-8")
canonical_gsk = (
    "#!/bin/sh\n"
    f"# Revert to the packaged {label} on a system update.\n"
    f"if [ -x {target} ] && /usr/bin/sha256sum --status -c - <<'VERIFY'\n"
    f"{actual_sha}  {stock}\n"
    "VERIFY\n"
    "then\n"
    '    if [ -z "${GSK_CACHE_TIMEOUT+x}" ]; then\n'
    "        export GSK_CACHE_TIMEOUT=90 BUNT_SHELL_LOCAL_CACHE=1\n"
    "    fi\n"
    f'    exec {target} "$@"\n'
    "fi\n"
    f'exec {stock} "$@"\n'
).encode("utf-8")
allowed = (canonical_plain, canonical_gsk) if name == "bunt-shell" else (canonical_plain,)
if actual not in allowed:
    raise SystemExit(
        f"Wrapper {wrapper} does not match byte-exact canonical SHA-256 guard for {stock} ({actual_sha}) -> {target}; refusing to deploy!"
    )
PY
}

verify_wrapper bunt-shell
verify_wrapper bunt-settings

echo "  remote preflight OK (arch=aarch64, free=$((avail_kb / 1024)) MiB, wrapper guards verified strictly)"
PREFLIGHT

if [ "$DRY_RUN" -eq 1 ]; then
  echo "[DRY-RUN] All preflight and binary checks succeeded; exiting without modifying ${HOST}."
  exit 0
fi

cat > "${STAGE_DIR}/payload/deploy.rev" <<EOF
rev=${DEPLOY_GIT_REV}
branch=${DEPLOY_GIT_BRANCH}
deployed_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
EOF

echo "[3/5] Uploading staging payload to ${HOST} (${DEPLOY_GIT_BRANCH}@${DEPLOY_GIT_REV})..."
REMOTE_STAGE="$(ssh "${SSH_OPTS[@]}" "$HOST" 'mktemp -d /tmp/tb375fc-stage.XXXXXX')"
cleanup_remote() {
  ssh "${SSH_OPTS[@]}" "$HOST" "rm -rf '${REMOTE_STAGE}'" >/dev/null 2>&1 || true
}
trap 'cleanup_remote; cleanup' EXIT

TAR_XATTR_OPTS=()
if [ "$(uname -s)" = "Darwin" ]; then
  TAR_XATTR_OPTS=(--no-xattrs)
fi
COPYFILE_DISABLE=1 tar "${TAR_XATTR_OPTS[@]}" -C "${STAGE_DIR}/payload" -czf - . | \
  ssh "${SSH_OPTS[@]}" "$HOST" "tar -C '${REMOTE_STAGE}' -xzf -"

echo "[4/5] Applying transactional installs, live activations & in-transaction verification on ${HOST}..."
else
  echo "Restoring the latest committed system files on ${HOST}..."
fi

ssh "${SSH_OPTS[@]}" "$HOST" \
  "REMOTE_STAGE='${REMOTE_STAGE:-}' TARGET_USER='${TARGET_USER}' RELOAD_SHELL='${RELOAD_SHELL}' RELOAD_COMP='${RELOAD_COMP}' SEED_USER_DEFAULTS='${SEED_USER_DEFAULTS}' INSTALL_USB_FALLBACK='${INSTALL_USB_FALLBACK}' ROLLBACK_LATEST='${ROLLBACK_LATEST}' EXPECTED_COMP_SHA='${EXPECTED_COMP_SHA:-}' EXPECTED_SHELL_SHA='${EXPECTED_SHELL_SHA:-}' EXPECTED_SETTINGS_SHA='${EXPECTED_SETTINGS_SHA:-}' EXPECTED_AGENT_SHA='${EXPECTED_AGENT_SHA:-}' EXPECTED_GREETER_SHA='${EXPECTED_GREETER_SHA:-}' EXPECTED_LOCK_SHA='${EXPECTED_LOCK_SHA:-}' EXPECTED_AB_SHA='${EXPECTED_AB_SHA:-}' EXPECTED_GB_SHA='${EXPECTED_GB_SHA:-}' EXPECTED_UX_CTL_SHA='${EXPECTED_UX_CTL_SHA:-}' bash -s" <<'APPLY'
set -euo pipefail

# M3: Hold an exclusive lock across backup, install, activation, verification, commit, and pruning.
install -d -m 0755 /var/lock
exec 9>/var/lock/tb375fc-deploy.lock
if ! flock -n 9; then
  echo "ERROR: another deploy-live.sh instance holds /var/lock/tb375fc-deploy.lock" >&2
  exit 1
fi

BACKUP_ROOT="/var/backups/tb375fc-deploy"
install -d -m 0700 "$BACKUP_ROOT"
CURRENT_GENERATION="${BACKUP_ROOT}/current"
ACTIVE_GENERATION=""
if [ -f "$CURRENT_GENERATION" ]; then
  read -r ACTIVE_GENERATION < "$CURRENT_GENERATION"
  if [[ ! "$ACTIVE_GENERATION" =~ ^[0-9]{8}T[0-9]{6}Z-[0-9]+$ ]]; then
    echo "ERROR: invalid committed generation ID '${ACTIVE_GENERATION}'" >&2
    exit 1
  fi
fi
if [ "$ROLLBACK_LATEST" -eq 1 ]; then
  if [ -z "$ACTIVE_GENERATION" ]; then
    echo 'ERROR: no committed generation is available for rollback' >&2
    exit 1
  fi
  GEN_ID="$ACTIVE_GENERATION"
else
  if [ -n "$ACTIVE_GENERATION" ] && [ -e "${BACKUP_ROOT}/gen-${ACTIVE_GENERATION}/rollback.in-progress" ]; then
    echo 'ERROR: a system rollback is in progress. Finish it with --rollback-latest before deploying.' >&2
    exit 1
  fi
  GEN_ID="$(date -u +%Y%m%dT%H%M%SZ)-$$"
fi
GEN_DIR="${BACKUP_ROOT}/gen-${GEN_ID}"
MANIFEST="${GEN_DIR}/manifest.tsv"
if [ "$ROLLBACK_LATEST" -eq 0 ]; then
  mkdir -p "${GEN_DIR}/files"
  : > "$MANIFEST"
fi

AB_RESTARTED=0
AGENT_INSTALLED=0
AGENT_RESTARTED=0
ROOT_USER_MGR_TOUCHED=0
ROOT_WP_STOPPED=0
ROOT_FC_STOPPED=0
PREV_TMUX_RESTORE="${GEN_DIR}/prev-tmux-restore.conf"
TMUX_CONF_EXISTED=0
TMUX_SOURCED=0
GREETD_STOPPED=0
COMP_RELOADED=0
SHELL_RESTARTED=0
AUX_SERVICES_RESTARTED=0
SNIP_WAS_ACTIVE=0
CS_WAS_ACTIVE=0
OLD_COMP_EXE_SHA=""
OLD_SHELL_EXE_SHA=""
OLD_SHELL_PID=""
PREV_POLL_MS=""
POLL_MS_CHANGED=0
PREV_SYSCTL_FILE="${GEN_DIR}/prev-sysctl.conf"
SYSCTL_APPLIED=0
GSETTINGS_CHANGED=0
PREV_DOCK_AUTOHIDE=""
PREV_CC_LAYOUT=""
ORIG_GREETD_CFG=""
ORIG_GREETD_SHA=""
TMP_GREETD_CFG=""
CURRENT_GENERATION_TMP=""
declare -A RECORDED_PATHS=()
STYLUS_RULE="/usr/lib/udev/rules.d/70-buntos-tb375fc-internal-input.rules"
PACKAGEKIT_RULE="/usr/share/polkit-1/rules.d/49-buntos-packagekit.rules"
STYLUS_RULE_INSTALLED=0
STYLUS_PATHS=()

refresh_stylus_rules() {
  if [ "${#STYLUS_PATHS[@]}" -ne 0 ]; then
    udevadm control --reload && udevadm trigger --action=change --settle "${STYLUS_PATHS[@]}"
  fi
}

# Record committed system paths so rollback can detect intervening local or package changes.
generation_state() {
  python3 - "$1" "$MANIFEST" "$GEN_DIR" <<'PY'
import hashlib
import json
import os
import pathlib
import stat
import sys

action, manifest, generation = sys.argv[1:]
state_path = pathlib.Path(generation) / "installed.json"
retry = (pathlib.Path(generation) / "rollback.in-progress").exists()

def state(path):
    try:
        attrs = os.lstat(path)
    except FileNotFoundError:
        return None
    metadata = [stat.S_IMODE(attrs.st_mode), attrs.st_uid, attrs.st_gid]
    if stat.S_ISLNK(attrs.st_mode):
        return ["symlink", metadata, os.readlink(path)]
    if stat.S_ISREG(attrs.st_mode):
        with open(path, "rb") as file:
            return ["file", metadata, hashlib.file_digest(file, "sha256").hexdigest()]
    return ["other", metadata]

def snapshots():
    for record in pathlib.Path(manifest).read_text().splitlines():
        kind, path = record.split("\t")
        if kind in ("EX", "NEW"):
            if not path.startswith("/") or ".." in pathlib.PurePosixPath(path).parts:
                raise SystemExit(f"ERROR: invalid system path in rollback manifest: {path!r}")
            previous = state(f"{generation}/files{path}") if kind == "EX" else None
            if kind == "EX" and (previous is None or previous[0] == "other"):
                raise SystemExit(f"ERROR: rollback backup missing or invalid for {path}")
            yield path, previous

if action == "record":
    installed = {path: [state(path), previous] for path, previous in snapshots()}
    with state_path.open("w") as file:
        json.dump(installed, file)
        file.flush()
        os.fsync(file.fileno())
else:
    installed = json.loads(state_path.read_text())
    previous_states = dict(snapshots())
    if installed.keys() != previous_states.keys():
        raise SystemExit("ERROR: committed path list no longer matches the rollback manifest")
    errors = []
    for path, previous in previous_states.items():
        expected, saved = installed[path]
        current = state(path)
        if previous != saved:
            errors.append(f"backup changed for {path}")
        if current != expected and not (retry and current == previous):
            errors.append(f"installed path changed since deployment: {path}")
    if errors:
        raise SystemExit("ERROR: rollback refused\n" + "\n".join(errors))
PY
}

restore_greetd() {
  if [ -n "$TMP_GREETD_CFG" ]; then
    rm -f "$TMP_GREETD_CFG" || true
    TMP_GREETD_CFG=""
  fi
  if [ -n "$ORIG_GREETD_CFG" ]; then
    if [ ! -s "$ORIG_GREETD_CFG" ]; then
      echo "ERROR: original greetd backup ${ORIG_GREETD_CFG} is missing or empty!" >&2
      return 1
    fi
    if [ -n "$ORIG_GREETD_SHA" ]; then
      local backup_sha
      backup_sha="$(sha256sum "$ORIG_GREETD_CFG" | awk '{print $1}')"
      if [ "$backup_sha" != "$ORIG_GREETD_SHA" ]; then
        echo "ERROR: greetd backup ${ORIG_GREETD_CFG} SHA-256 mismatch before restore (${backup_sha} != ${ORIG_GREETD_SHA}); refusing to overwrite live config!" >&2
        return 1
      fi
    fi
    local tmp_restore
    tmp_restore="$(mktemp /etc/greetd/.config.toml.restore.XXXXXX 2>/dev/null || true)"
    if [ -z "$tmp_restore" ]; then
      echo "ERROR: failed to create temp file to restore /etc/greetd/config.toml (backup ${ORIG_GREETD_CFG} retained)" >&2
      return 1
    fi
    if ! cp -a "$ORIG_GREETD_CFG" "$tmp_restore" || ! sync "$tmp_restore"; then
      rm -f "$tmp_restore" || true
      echo "ERROR: failed to stage /etc/greetd/config.toml from ${ORIG_GREETD_CFG} (backup retained)" >&2
      return 1
    fi
    if [ -n "$ORIG_GREETD_SHA" ]; then
      local staged_sha
      staged_sha="$(sha256sum "$tmp_restore" | awk '{print $1}')"
      if [ "$staged_sha" != "$ORIG_GREETD_SHA" ]; then
        rm -f "$tmp_restore" || true
        echo "ERROR: staged greetd restore SHA-256 mismatch (${staged_sha} != ${ORIG_GREETD_SHA}); live config untouched, backup ${ORIG_GREETD_CFG} retained!" >&2
        return 1
      fi
    fi
    if ! mv -f "$tmp_restore" /etc/greetd/config.toml; then
      rm -f "$tmp_restore" || true
      echo "ERROR: failed to atomically replace /etc/greetd/config.toml (backup retained)" >&2
      return 1
    fi
    if [ -n "$ORIG_GREETD_SHA" ]; then
      local restored_sha
      restored_sha="$(sha256sum /etc/greetd/config.toml | awk '{print $1}')"
      if [ "$restored_sha" != "$ORIG_GREETD_SHA" ]; then
        echo "ERROR: restored /etc/greetd/config.toml SHA-256 mismatch (${restored_sha} != ${ORIG_GREETD_SHA}); backup ${ORIG_GREETD_CFG} retained!" >&2
        return 1
      fi
    fi
    # Only discard backup reference AFTER both pre-rename and post-rename digest verification pass.
    rm -f "$ORIG_GREETD_CFG" || true
    ORIG_GREETD_CFG=""
    ORIG_GREETD_SHA=""
  fi
  return 0
}

rollback_generation() {
  local rc=$?
  local rollback_failures=0
  local greetd_restore_ok=1
  trap - EXIT
  set +e
  if [ -n "$CURRENT_GENERATION_TMP" ]; then
    rm -f "$CURRENT_GENERATION_TMP" || rollback_failures=$((rollback_failures + 1))
  fi
  if ! restore_greetd; then
    greetd_restore_ok=0
    rollback_failures=$((rollback_failures + 1))
  fi
  if [ "$ROLLBACK_LATEST" -eq 0 ]; then
    echo "ERROR: deploy failed (rc=${rc}); rolling back generation ${GEN_ID}..." >&2
  else
    echo "Restoring committed generation ${GEN_ID}..."
  fi
  if [ ! -f "$MANIFEST" ] || { [ "$ROLLBACK_LATEST" -eq 1 ] && [ ! -s "$MANIFEST" ]; }; then
    echo "ERROR: rollback manifest ${MANIFEST} is missing!" >&2
    rollback_failures=$((rollback_failures + 1))
  else
    # Strictly parse & reverse manifest in Python (EOF-safe, no tac concatenation, no bash IFS tab collapsing).
    local parsed_manifest bad_count_file
    parsed_manifest="$(mktemp "${GEN_DIR}/.parsed-manifest.XXXXXX" 2>/dev/null || true)"
    bad_count_file="$(mktemp "${GEN_DIR}/.bad-manifest.XXXXXX" 2>/dev/null || true)"
    if [ -z "$parsed_manifest" ] || [ -z "$bad_count_file" ] || ! python3 - "$MANIFEST" "$parsed_manifest" "$bad_count_file" <<'PY'
import pathlib, sys
manifest_path, out_path, bad_path = sys.argv[1:4]
raw = open(manifest_path, "r", encoding="utf-8", errors="surrogateescape").read()
valid = []
bad = 0
for idx, line in enumerate(raw.splitlines(), 1):
    if line == "":
        continue
    parts = line.split("\t")
    if (len(parts) != 2 or parts[0] not in ("EX", "NEW", "UEX", "UNEW")
            or not pathlib.PurePosixPath(parts[1]).is_absolute()
            or ".." in pathlib.PurePosixPath(parts[1]).parts):
        sys.stderr.write(f"ERROR: malformed rollback manifest record at line {idx}: {line!r}\n")
        bad += 1
        continue
    valid.append((parts[0], parts[1]))
with open(out_path, "wb") as out:
    for kind, dst in reversed(valid):
        out.write(kind.encode("utf-8") + b"\0" + dst.encode("utf-8", "surrogateescape") + b"\0")
with open(bad_path, "w", encoding="utf-8") as bf:
    bf.write(str(bad))
PY
    then
      echo "ERROR: failed to parse rollback manifest ${MANIFEST}" >&2
      rm -f "$parsed_manifest" "$bad_count_file" || true
      rollback_failures=$((rollback_failures + 1))
    else
      local bad_records
      bad_records="$(cat "$bad_count_file" 2>/dev/null || echo 1)"
      if [ "${bad_records:-0}" -gt 0 ]; then
        rollback_failures=$((rollback_failures + bad_records))
      fi
      while IFS= read -r -d '' kind && IFS= read -r -d '' dst; do
        if [ "$kind" = "EX" ]; then
          local src="${GEN_DIR}/files${dst}"
          if [ -e "$src" ] || [ -L "$src" ]; then
            local dir base tmp
            dir="$(dirname "$dst")"
            base="$(basename "$dst")"
            if ! install -d -m 0755 "$dir"; then
              rollback_failures=$((rollback_failures + 1))
              continue
            fi
            tmp="$(mktemp "${dir}/.${base}.rollback.XXXXXX" 2>/dev/null || true)"
            if [ -z "$tmp" ]; then
              rollback_failures=$((rollback_failures + 1))
              continue
            fi
            if ! { cp -a "$src" "$tmp" && { [ -L "$tmp" ] || sync "$tmp"; } && mv -fT "$tmp" "$dst"; }; then
              rm -f "$tmp" || true
              echo "ERROR: could not replace ${dst} with its backup" >&2
              rollback_failures=$((rollback_failures + 1))
            elif [ -L "$src" ]; then
              if [ ! -L "$dst" ] || [ "$(readlink "$src")" != "$(readlink "$dst")" ]; then
                echo "ERROR: restored symlink does not match the backup for ${dst}" >&2
                rollback_failures=$((rollback_failures + 1))
              fi
            elif ! cmp -s "$src" "$dst" || [ "$(stat -c '%a:%u:%g' "$src")" != "$(stat -c '%a:%u:%g' "$dst")" ]; then
              echo "ERROR: restored file does not match the backup for ${dst}" >&2
              rollback_failures=$((rollback_failures + 1))
            fi
          else
            echo "ERROR: rollback backup missing for ${dst}" >&2
            rollback_failures=$((rollback_failures + 1))
          fi
        elif [ "$kind" = "NEW" ]; then
          if [ -e "$dst" ] || [ -L "$dst" ]; then
            if ! rm -f "$dst"; then
              rollback_failures=$((rollback_failures + 1))
            fi
          fi
        elif [ "$ROLLBACK_LATEST" -eq 1 ]; then
          continue
        elif [ "$kind" = "UEX" ]; then
          local src="${GEN_DIR}/files${dst}"
          if [ -f "$src" ]; then
            local umode
            umode="$(stat -c %a "$src" 2>/dev/null || echo 0644)"
            if ! su - "$TARGET_USER" -c '
              set -euo pipefail
              dst="$1"; mode="$2"
              dir="$(dirname "$dst")"; base="$(basename "$dst")"
              [ ! -L "$dir" ] && [ ! -L "$dst" ]
              [ -d "$dir" ] || install -d -m 0755 "$dir"
              tmp="$(mktemp "${dir}/.${base}.rollback.XXXXXX")"
              trap "rm -f \"$tmp\"" ERR
              cat > "$tmp"
              chmod "$mode" "$tmp"
              sync "$tmp"
              mv -f "$tmp" "$dst"
            ' _ "$dst" "$umode" < "$src"; then
              rollback_failures=$((rollback_failures + 1))
            fi
          else
            echo "ERROR: user rollback backup missing for ${dst}" >&2
            rollback_failures=$((rollback_failures + 1))
          fi
        elif [ "$kind" = "UNEW" ]; then
          if ! su - "$TARGET_USER" -c 'if [ -e "$1" ] || [ -L "$1" ]; then rm -f "$1"; fi' _ "$dst"; then
            rollback_failures=$((rollback_failures + 1))
          fi
        fi
      done < "$parsed_manifest"
      rm -f "$parsed_manifest" "$bad_count_file" || true
    fi
  fi

  if [ "$ROLLBACK_LATEST" -eq 1 ]; then
    systemctl daemon-reload || rollback_failures=$((rollback_failures + 1))
    if [ "$rollback_failures" -eq 0 ] && rm -f "$CURRENT_GENERATION"; then
      rm -f "${GEN_DIR}/rollback.in-progress" || true
      echo "Restored system files from ${GEN_DIR}. Reboot to load them."
      exit 0
    fi
    echo "INCOMPLETE ROLLBACK of generation ${GEN_ID} (backup preserved at ${GEN_DIR})." >&2
    exit 1
  fi

  if [ "$STYLUS_RULE_INSTALLED" -eq 1 ]; then
    refresh_stylus_rules || rollback_failures=$((rollback_failures + 1))
  fi

  for created_dir in ${CREATED_USER_DIRS:-}; do
    su - "$TARGET_USER" -c 'if [ -d "$1" ] && [ ! -L "$1" ]; then rmdir "$1" >/dev/null 2>&1 || true; fi' _ "$created_dir" || true
  done

  systemctl daemon-reload >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
  if [ "$ROOT_USER_MGR_TOUCHED" -eq 1 ]; then
    systemctl --user -M root@ daemon-reload >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
  fi
  if [ "$ROOT_WP_STOPPED" -eq 1 ]; then
    systemctl --user -M root@ start wireplumber.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
  fi
  if [ "$ROOT_FC_STOPPED" -eq 1 ]; then
    systemctl --user -M root@ start filter-chain.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
  fi
  systemctl --user -M "${TARGET_USER}@" daemon-reload >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))

  if [ "$POLL_MS_CHANGED" -eq 1 ]; then
    if [ -n "$PREV_POLL_MS" ] && [ -w /sys/module/tb375fc_scp/parameters/poll_ms ]; then
      printf '%s\n' "$PREV_POLL_MS" > /sys/module/tb375fc_scp/parameters/poll_ms || rollback_failures=$((rollback_failures + 1))
    else
      echo "ERROR: cannot restore previous SCP poll_ms (${PREV_POLL_MS:-unset})" >&2
      rollback_failures=$((rollback_failures + 1))
    fi
  fi
  if [ "$SYSCTL_APPLIED" -eq 1 ]; then
    if [ -s "$PREV_SYSCTL_FILE" ]; then
      sysctl -p "$PREV_SYSCTL_FILE" >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
    else
      echo "ERROR: previous sysctl snapshot ${PREV_SYSCTL_FILE} is missing or empty" >&2
      rollback_failures=$((rollback_failures + 1))
    fi
  fi
  if [ "$TMUX_SOURCED" -eq 1 ]; then
    if su - "$TARGET_USER" -c "tmux list-sessions >/dev/null 2>&1"; then
      if [ -s "$PREV_TMUX_RESTORE" ]; then
        local user_tmux_tmp
        user_tmux_tmp="$(mktemp /tmp/.tb375fc-tmux-restore.XXXXXX 2>/dev/null || true)"
        if [ -z "$user_tmux_tmp" ] || ! cp "$PREV_TMUX_RESTORE" "$user_tmux_tmp" || ! chown "${TARGET_USER}:${TARGET_GID}" "$user_tmux_tmp" || ! chmod 0600 "$user_tmux_tmp"; then
          rm -f "$user_tmux_tmp" || true
          echo "ERROR: failed to stage user-readable tmux restore snapshot" >&2
          rollback_failures=$((rollback_failures + 1))
        else
          if ! su - "$TARGET_USER" -c "tmux source-file '${user_tmux_tmp}'" >/dev/null 2>&1; then
            echo "ERROR: failed to source pre-deployment tmux snapshot" >&2
            rollback_failures=$((rollback_failures + 1))
          fi
          rm -f "$user_tmux_tmp" || true
        fi
      else
        echo "ERROR: pre-deployment tmux snapshot ${PREV_TMUX_RESTORE} is missing or empty; cannot revert live tmux state" >&2
        rollback_failures=$((rollback_failures + 1))
      fi
    fi
  fi
  if [ "$GSETTINGS_CHANGED" -eq 1 ]; then
    if [ ! -S "/run/user/${TARGET_UID}/bus" ]; then
      echo "ERROR: session D-Bus unavailable; cannot restore GSettings" >&2
      rollback_failures=$((rollback_failures + 1))
    else
      if [ -n "$PREV_DOCK_AUTOHIDE" ]; then
        su - "$TARGET_USER" -c "
          export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
          export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
          gsettings set org.buntos.shell dock-autohide \"\$1\"
        " _ "$PREV_DOCK_AUTOHIDE" || rollback_failures=$((rollback_failures + 1))
      fi
      if [ -n "$PREV_CC_LAYOUT" ]; then
        su - "$TARGET_USER" -c "
          export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
          export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
          gsettings set org.buntos.shell control-center-layout \"\$1\"
        " _ "$PREV_CC_LAYOUT" || rollback_failures=$((rollback_failures + 1))
      fi
    fi
  fi
  if [ "$AB_RESTARTED" -eq 1 ]; then
    systemctl --user -M "${TARGET_USER}@" restart buntos-auto-brightness.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
  fi
  if [ "$AGENT_RESTARTED" -eq 1 ] || [ "$AGENT_INSTALLED" -eq 1 ]; then
    if [ "${AGENT_WAS_ACTIVE:-0}" -eq 1 ]; then
      systemctl --user -M "${TARGET_USER}@" restart buntd-agent.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
    else
      rb_agent_state="$(systemctl --user -M "${TARGET_USER}@" is-active buntd-agent.service 2>/dev/null || true)"
      if [ "$rb_agent_state" != "inactive" ] && [ "$rb_agent_state" != "failed" ]; then
        systemctl --user -M "${TARGET_USER}@" stop buntd-agent.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
      fi
    fi
  fi
  # Helper: recover the target user's Wayland session via greetd auto-relogin against restored binaries (MED-3).
  recover_user_session_via_greetd() {
    if [ "$greetd_restore_ok" -ne 1 ] || [ -n "$ORIG_GREETD_CFG" ]; then
      echo "ERROR: refusing greetd user-session recovery because original /etc/greetd/config.toml was not cleanly restored (backup preserved)" >&2
      return 1
    fi
    local rb_orig_sha rb_orig_cfg rb_tmp_cfg rb_comp_pid="" rb_shell_pid=""
    rb_orig_sha="$(sha256sum /etc/greetd/config.toml 2>/dev/null | awk '{print $1}' || true)"
    rb_orig_cfg="$(mktemp /etc/greetd/.config.toml.rb-orig.XXXXXX 2>/dev/null || true)"
    if [ -z "$rb_orig_sha" ] || [ -z "$rb_orig_cfg" ] || ! cp -a /etc/greetd/config.toml "$rb_orig_cfg"; then
      rm -f "$rb_orig_cfg" || true
      echo "ERROR: failed to snapshot /etc/greetd/config.toml for user-session rollback recovery" >&2
      return 1
    fi
    ORIG_GREETD_CFG="$rb_orig_cfg"
    ORIG_GREETD_SHA="$rb_orig_sha"
    rb_tmp_cfg="$(mktemp /etc/greetd/.config.toml.rb-relogin.XXXXXX 2>/dev/null || true)"
    if [ -z "$rb_tmp_cfg" ] || ! cat "$ORIG_GREETD_CFG" > "$rb_tmp_cfg"; then
      rm -f "$rb_tmp_cfg" || true
      restore_greetd || true
      return 1
    fi
    printf '\n[initial_session]\ncommand = "/usr/libexec/buntos/session"\nuser = "%s"\n' "$TARGET_USER" >> "$rb_tmp_cfg"
    chmod 0644 "$rb_tmp_cfg"
    if ! mv -f "$rb_tmp_cfg" /etc/greetd/config.toml; then
      rm -f "$rb_tmp_cfg" || true
      restore_greetd || true
      return 1
    fi
    rm -f /run/greetd.run || true
    if ! systemctl restart greetd.service >/dev/null 2>&1 || ! systemctl is-active --quiet greetd.service; then
      restore_greetd || true
      echo "ERROR: failed to restart greetd.service for user-session rollback recovery" >&2
      return 1
    fi
    for _ in $(seq 1 40); do
      sleep 0.25
      local c_pid s_pid
      c_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
      if [ -n "$c_pid" ]; then
        s_pid="$(pgrep -u "$TARGET_UID" -P "$c_pid" -f 'bunt-shell' | head -n1 || true)"
        if [ -n "$s_pid" ]; then
          rb_comp_pid="$c_pid"
          rb_shell_pid="$s_pid"
          break
        fi
      fi
    done
    if ! restore_greetd; then
      return 1
    fi
    if [ -z "$rb_comp_pid" ] || [ -z "$rb_shell_pid" ]; then
      echo "ERROR: user session (${TARGET_USER}) bunt-comp / bunt-shell did not recover during rollback" >&2
      return 1
    fi
    if [ -n "$OLD_COMP_EXE_SHA" ]; then
      local rb_comp_sha
      rb_comp_sha="$(sha256sum "/proc/${rb_comp_pid}/exe" 2>/dev/null | awk '{print $1}' || true)"
      if [ "$rb_comp_sha" != "$OLD_COMP_EXE_SHA" ]; then
        echo "ERROR: recovered bunt-comp PID ${rb_comp_pid} exe SHA mismatch (${rb_comp_sha:-none} != ${OLD_COMP_EXE_SHA})" >&2
        return 1
      fi
    fi
    if [ -n "$OLD_SHELL_EXE_SHA" ]; then
      local rb_shell_sha
      rb_shell_sha="$(sha256sum "/proc/${rb_shell_pid}/exe" 2>/dev/null | awk '{print $1}' || true)"
      if [ "$rb_shell_sha" != "$OLD_SHELL_EXE_SHA" ]; then
        echo "ERROR: recovered bunt-shell PID ${rb_shell_pid} exe SHA mismatch (${rb_shell_sha:-none} != ${OLD_SHELL_EXE_SHA})" >&2
        return 1
      fi
    fi
    return 0
  }

  # Runtime session recovery against the restored binaries (MED-3).
  if [ "$COMP_RELOADED" -eq 1 ] || [ "$GREETD_STOPPED" -eq 1 ]; then
    if [ "$COMP_WAS_RUNNING" -eq 1 ]; then
      if ! recover_user_session_via_greetd; then
        rollback_failures=$((rollback_failures + 1))
      fi
    else
      rm -f /run/greetd.run || true
      if ! systemctl restart greetd.service >/dev/null 2>&1 || ! systemctl is-active --quiet greetd.service; then
        echo "ERROR: failed to recover greetd.service against restored compositor binary" >&2
        rollback_failures=$((rollback_failures + 1))
      else
        local rb_comp_pid="" rb_comp_sha=""
        for _ in $(seq 1 40); do
          sleep 0.25
          rb_comp_pid="$(pgrep -x bunt-comp | head -n1 || true)"
          if [ -n "$rb_comp_pid" ] && [ -r "/proc/${rb_comp_pid}/exe" ]; then
            break
          fi
        done
        if [ -z "$rb_comp_pid" ]; then
          echo "ERROR: bunt-comp did not recover after greetd restart during rollback" >&2
          rollback_failures=$((rollback_failures + 1))
        elif [ -n "$OLD_COMP_EXE_SHA" ]; then
          rb_comp_sha="$(sha256sum "/proc/${rb_comp_pid}/exe" 2>/dev/null | awk '{print $1}' || true)"
          if [ "$rb_comp_sha" != "$OLD_COMP_EXE_SHA" ]; then
            echo "ERROR: recovered bunt-comp PID ${rb_comp_pid} exe SHA mismatch (${rb_comp_sha:-none} != ${OLD_COMP_EXE_SHA})" >&2
            rollback_failures=$((rollback_failures + 1))
          fi
        fi
      fi
    fi
  elif [ "$SHELL_RESTARTED" -eq 1 ]; then
    local rb_comp_pid rb_shell_pid rb_new_shell=""
    rb_comp_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
    rb_shell_pid="$( [ -n "$rb_comp_pid" ] && pgrep -u "$TARGET_UID" -P "$rb_comp_pid" -f 'bunt-shell' | head -n1 || true )"
    if [ -n "$rb_comp_pid" ] && [ -n "$rb_shell_pid" ]; then
      kill -TERM "$rb_shell_pid" >/dev/null 2>&1 || true
      for _ in $(seq 1 25); do
        sleep 0.2
        local cand
        cand="$(pgrep -u "$TARGET_UID" -P "$rb_comp_pid" -f 'bunt-shell' | head -n1 || true)"
        if [ -n "$cand" ] && [ "$cand" != "$rb_shell_pid" ]; then
          rb_new_shell="$cand"
          break
        fi
      done
    fi
    if [ -n "$rb_new_shell" ]; then
      if [ -n "$OLD_SHELL_EXE_SHA" ]; then
        local rb_shell_sha
        rb_shell_sha="$(sha256sum "/proc/${rb_new_shell}/exe" 2>/dev/null | awk '{print $1}' || true)"
        if [ "$rb_shell_sha" != "$OLD_SHELL_EXE_SHA" ]; then
          echo "ERROR: recovered bunt-shell PID ${rb_new_shell} exe SHA mismatch (${rb_shell_sha:-none} != ${OLD_SHELL_EXE_SHA})" >&2
          rollback_failures=$((rollback_failures + 1))
        fi
      fi
    else
      # Replacement shell failed to spawn (bunt-comp does not retry shell_exited(None)) or compositor exited:
      # recover the full user session against the restored binaries via greetd.
      if ! recover_user_session_via_greetd; then
        rollback_failures=$((rollback_failures + 1))
      fi
    fi
  fi
  if [ "$AUX_SERVICES_RESTARTED" -eq 1 ] || [ "$COMP_RELOADED" -eq 1 ] || [ "$GREETD_STOPPED" -eq 1 ] || [ "$SHELL_RESTARTED" -eq 1 ]; then
    if [ "$SNIP_WAS_ACTIVE" -eq 1 ]; then
      systemctl --user -M "${TARGET_USER}@" restart tb-snip-pin.service >/dev/null 2>&1 \
        && systemctl --user -M "${TARGET_USER}@" is-active --quiet tb-snip-pin.service \
        || rollback_failures=$((rollback_failures + 1))
    elif systemctl --user -M "${TARGET_USER}@" is-active --quiet tb-snip-pin.service 2>/dev/null; then
      systemctl --user -M "${TARGET_USER}@" stop tb-snip-pin.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
    fi
    if [ "$CS_WAS_ACTIVE" -eq 1 ]; then
      systemctl --user -M "${TARGET_USER}@" restart bunt-cross-screen.service >/dev/null 2>&1 \
        && systemctl --user -M "${TARGET_USER}@" is-active --quiet bunt-cross-screen.service \
        || rollback_failures=$((rollback_failures + 1))
    elif systemctl --user -M "${TARGET_USER}@" is-active --quiet bunt-cross-screen.service 2>/dev/null; then
      systemctl --user -M "${TARGET_USER}@" stop bunt-cross-screen.service >/dev/null 2>&1 || rollback_failures=$((rollback_failures + 1))
    fi
  fi

  if [ "$rollback_failures" -eq 0 ]; then
    echo "Rollback of generation ${GEN_ID} succeeded cleanly (backup preserved at ${GEN_DIR})." >&2
  else
    echo "INCOMPLETE ROLLBACK of generation ${GEN_ID}: ${rollback_failures} step(s) failed (backup preserved at ${GEN_DIR})." >&2
    exit 1
  fi
  if [ "$rc" -eq 0 ]; then rc=1; fi
  exit "$rc"
}

if [ "$ROLLBACK_LATEST" -eq 1 ]; then
  generation_state check
  touch "${GEN_DIR}/rollback.in-progress"
  rollback_generation
fi

TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_GID="$(id -g "$TARGET_USER")"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"
if [ -z "$TARGET_HOME" ] || [ ! -d "$TARGET_HOME" ]; then
  echo "Invalid home directory for ${TARGET_USER}: ${TARGET_HOME}" >&2
  exit 1
fi

trap rollback_generation EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

record_backup() {
  local dst="$1"
  if [ -n "${RECORDED_PATHS[$dst]+x}" ]; then
    return 0
  fi
  RECORDED_PATHS["$dst"]=1
  if [ -e "$dst" ] && [ ! -L "$dst" ] && [ ! -f "$dst" ]; then
    echo "ERROR: expected a regular file or symlink at ${dst}" >&2
    return 1
  fi
  if [ -e "$dst" ] || [ -L "$dst" ]; then
    local rel_dir
    rel_dir="$(dirname "${GEN_DIR}/files${dst}")"
    mkdir -p "$rel_dir"
    cp -a "$dst" "${GEN_DIR}/files${dst}"
    printf 'EX\t%s\n' "$dst" >> "$MANIFEST"
  else
    printf 'NEW\t%s\n' "$dst" >> "$MANIFEST"
  fi
}

is_elf() {
  local path="$1"
  [ -f "$path" ] || return 1
  python3 - "$path" <<'PY'
import sys
with open(sys.argv[1], "rb") as f:
    ok = f.read(4) == b"\x7fELF"
raise SystemExit(0 if ok else 1)
PY
}

# Atomically write src -> dst on dst's filesystem (prevents ETXTBSY on running binaries & partial reads).
atomic_install() {
  local src="$1" dst="$2" mode="$3" owner="$4" group="$5"
  local dir base tmp
  record_backup "$dst"
  dir="$(dirname "$dst")"
  base="$(basename "$dst")"
  install -d -m 0755 "$dir"
  tmp="$(mktemp "${dir}/.${base}.tmp.XXXXXX")"
  if ! { cp -f "$src" "$tmp" && chown "${owner}:${group}" "$tmp" && chmod "$mode" "$tmp" && sync "$tmp" && mv -fT "$tmp" "$dst"; }; then
    rm -f "$tmp"
    return 1
  fi
}

verify_boot_artifacts() {
  local artifact source_path destination mode metadata
  for artifact in "${BOOT_ARTIFACTS[@]}"; do
    IFS='|' read -r source_path destination mode <<< "$artifact"
    metadata="$(stat -c '%a:%u:%g' "$destination")"
    if [ "$metadata" != "${mode#0}:0:0" ] || ! cmp -s "${REMOTE_STAGE}/${source_path}" "$destination"; then
      echo "ERROR: installed boot artifact ${destination} differs from the staging payload or its expected mode" >&2
      return 1
    fi
  done
}

verify_unit_exec() {
  local unit="$1" path="$2" command
  command="$(systemctl show --property=ExecStart --value "$unit")"
  if [[ "$command" != "{ path=${path} ;"* || "${command#*\}}" == *'{ path='* ]]; then
    echo "ERROR: effective ExecStart for ${unit} is not ${path}" >&2
    return 1
  fi
}

verify_board_boot() {
  local wifi=buntos-wifi-boot-kick.service slot=buntos-slot-keep.service
  local unit fragment normal_wants normal_after slot_after charging_units
  for unit in "$wifi" "$slot"; do
    fragment="$(systemctl show --property=FragmentPath --value "$unit")"
    if [ "$fragment" != "/etc/systemd/system/${unit}" ]; then
      echo "ERROR: systemd loaded ${unit} from '${fragment}'" >&2
      return 1
    fi
  done
  normal_wants="$(systemctl show --property=Wants --value multi-user.target)"
  normal_after="$(systemctl show --property=After --value multi-user.target)"
  slot_after="$(systemctl show --property=After --value "$slot")"
  if [[ " $normal_wants " != *" $wifi "* || " $normal_wants " != *" $slot "* ||
        " $normal_after " == *" $wifi "* || " $normal_after " == *" $slot "* ||
        " $slot_after " != *" $wifi "* || " $slot_after " != *' multi-user.target '* ]]; then
    echo 'ERROR: normal boot must launch Wi-Fi recovery independently and restore slot retries after multi-user and recovery' >&2
    return 1
  fi
  charging_units="$(systemctl --plain --full --no-pager list-dependencies --all buntos-charging.target)"
  if ! grep -Eq "^[[:space:]]+${slot//./\\.}$" <<< "$charging_units" ||
     grep -Eq '^[[:space:]]+(buntos-wifi(-boot-kick)?\.service|multi-user\.target)$' <<< "$charging_units"; then
    echo 'ERROR: charge-only boot must restore slot retries without launching Wi-Fi or multi-user.target' >&2
    return 1
  fi
  verify_unit_exec "$wifi" /usr/libexec/buntos/wifi-boot-kick
  verify_unit_exec "$slot" /usr/libexec/buntos/slot-keep
  verify_unit_exec buntos-charge.service /usr/libexec/buntos/charge-guard
  if [ "$INSTALL_USB_FALLBACK" -eq 1 ]; then
    verify_unit_exec tb-usb-net-fallback.service /usr/local/sbin/tb-usb-net-fallback
  fi
  echo '  verified normal and charge-only systemd boot ordering'
}

# Record backup of a user-home file strictly under TARGET_USER privileges (never follow user-controlled symlinks as root).
record_backup_user_file() {
  local dst="$1"
  if [ -n "${RECORDED_PATHS[$dst]+x}" ]; then
    return 0
  fi
  RECORDED_PATHS["$dst"]=1
  if su - "$TARGET_USER" -c '[ -L "$1" ]' _ "$dst"; then
    echo "ERROR: refusing to overwrite symlinked user file: ${dst}" >&2
    return 1
  fi
  if su - "$TARGET_USER" -c '[ -f "$1" ]' _ "$dst"; then
    local rel_dir umode
    rel_dir="$(dirname "${GEN_DIR}/files${dst}")"
    mkdir -p "$rel_dir"
    umode="$(su - "$TARGET_USER" -c 'stat -c %a "$1"' _ "$dst" 2>/dev/null || echo 0644)"
    su - "$TARGET_USER" -c 'cat "$1"' _ "$dst" > "${GEN_DIR}/files${dst}"
    chmod "$umode" "${GEN_DIR}/files${dst}"
    printf 'UEX\t%s\n' "$dst" >> "$MANIFEST"
  else
    printf 'UNEW\t%s\n' "$dst" >> "$MANIFEST"
  fi
}

# Atomically install a file into TARGET_HOME strictly under TARGET_USER privileges (zero root FS ops in user-controlled paths).
atomic_install_user_file() {
  local src="$1" dst="$2" mode="$3"
  record_backup_user_file "$dst"
  su - "$TARGET_USER" -c '
    set -euo pipefail
    dst="$1"; mode="$2"
    dir="$(dirname "$dst")"; base="$(basename "$dst")"
    [ ! -L "$dir" ] && [ ! -L "$dst" ]
    [ -d "$dir" ] || install -d -m 0755 "$dir"
    tmp="$(mktemp "${dir}/.${base}.tmp.XXXXXX")"
    trap "rm -f \"$tmp\"" ERR
    cat > "$tmp"
    chmod "$mode" "$tmp"
    sync "$tmp"
    mv -f "$tmp" "$dst"
  ' _ "$dst" "$mode" < "$src"
}

# Check exit-with-shell without ever reading user-controlled config as root.
comp_exit_with_shell_enabled() {
  if [ -f /etc/buntos/comp.toml ] && grep -Eq '^[[:space:]]*exit-with-shell[[:space:]]*=[[:space:]]*true' /etc/buntos/comp.toml 2>/dev/null; then
    return 0
  fi
  su - "$TARGET_USER" -c '[ -f "$1" ] && [ ! -L "$1" ] && grep -Eq "^[[:space:]]*exit-with-shell[[:space:]]*=[[:space:]]*true" "$1"' _ "${TARGET_HOME}/.config/buntos/comp.toml" 2>/dev/null
}

# Capture pre-deploy service & compositor continuity baseline (M5).
AB_WAS_ACTIVE=0
if systemctl --user -M "${TARGET_USER}@" is-active --quiet buntos-auto-brightness.service 2>/dev/null; then
  AB_WAS_ACTIVE=1
fi
AGENT_WAS_ACTIVE=0
AGENT_BASELINE_STATE=""
AGENT_BASELINE_RC=1
for _ in $(seq 1 20); do
  AGENT_BASELINE_RC=0
  AGENT_BASELINE_STATE="$(systemctl --user -M "${TARGET_USER}@" is-active buntd-agent.service 2>/dev/null)" || AGENT_BASELINE_RC=$?
  if [ "$AGENT_BASELINE_RC" -eq 3 ]; then
    case "$AGENT_BASELINE_STATE" in
      activating|reloading|deactivating) sleep 0.25; continue ;;
    esac
  fi
  break
done
if [ "$AGENT_BASELINE_RC" -eq 0 ] && [ "$AGENT_BASELINE_STATE" = "active" ]; then
  AGENT_WAS_ACTIVE=1
elif [ "$AGENT_BASELINE_RC" -eq 3 ] && { [ "$AGENT_BASELINE_STATE" = "inactive" ] || [ "$AGENT_BASELINE_STATE" = "failed" ]; }; then
  AGENT_WAS_ACTIVE=0
else
  echo "ERROR: unable to confirm pre-deploy buntd-agent.service baseline state (state='${AGENT_BASELINE_STATE:-empty}', rc=${AGENT_BASELINE_RC})" >&2
  exit 1
fi
if systemctl --user -M "${TARGET_USER}@" is-active --quiet tb-snip-pin.service 2>/dev/null; then
  SNIP_WAS_ACTIVE=1
fi
if systemctl --user -M "${TARGET_USER}@" is-active --quiet bunt-cross-screen.service 2>/dev/null; then
  CS_WAS_ACTIVE=1
fi
OLD_COMP_PID="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
COMP_WAS_RUNNING=0
if [ -n "$OLD_COMP_PID" ]; then
  COMP_WAS_RUNNING=1
  OLD_SHELL_PID="$(pgrep -u "$TARGET_UID" -P "$OLD_COMP_PID" -f 'bunt-shell' | head -n1 || true)"
fi
if [ -n "$OLD_COMP_PID" ]; then
  if [ ! -r "/proc/${OLD_COMP_PID}/exe" ]; then
    echo "ERROR: running bunt-comp PID ${OLD_COMP_PID} /proc/exe is unreadable; refusing to mutate without verified baseline!" >&2
    exit 1
  fi
  OLD_COMP_EXE_SHA="$(sha256sum "/proc/${OLD_COMP_PID}/exe" | awk '{print $1}')"
  if [ -z "$OLD_COMP_EXE_SHA" ]; then
    echo "ERROR: failed to hash running bunt-comp PID ${OLD_COMP_PID} /proc/exe!" >&2
    exit 1
  fi
elif [ -f /usr/bin/bunt-comp ]; then
  OLD_COMP_EXE_SHA="$(sha256sum /usr/bin/bunt-comp | awk '{print $1}')"
fi
if [ -n "$OLD_SHELL_PID" ]; then
  if [ ! -r "/proc/${OLD_SHELL_PID}/exe" ]; then
    echo "ERROR: running bunt-shell PID ${OLD_SHELL_PID} /proc/exe is unreadable; refusing to mutate without verified baseline!" >&2
    exit 1
  fi
  OLD_SHELL_EXE_SHA="$(sha256sum "/proc/${OLD_SHELL_PID}/exe" | awk '{print $1}')"
  if [ -z "$OLD_SHELL_EXE_SHA" ]; then
    echo "ERROR: failed to hash running bunt-shell PID ${OLD_SHELL_PID} /proc/exe!" >&2
    exit 1
  fi
elif [ -f /usr/local/libexec/tb375fc/bunt-shell ]; then
  OLD_SHELL_EXE_SHA="$(sha256sum /usr/local/libexec/tb375fc/bunt-shell | awk '{print $1}')"
fi

# 1. Stage stripped release binaries & auto-brightness daemon (NEVER touch /usr/bin/bunt-shell or /usr/bin/bunt-settings!).
# NOTE: buntd-agent MUST be installed directly at /usr/bin/buntd-agent (no drop-in override) because bunt-comp authenticates
# it by matching caller device+inode against /usr/bin/buntd-agent (comp/src/dbus.rs).
atomic_install "${REMOTE_STAGE}/bin/bunt-comp" /usr/bin/bunt-comp 0755 root root
atomic_install "${REMOTE_STAGE}/bin/bunt-shell" /usr/local/libexec/tb375fc/bunt-shell 0755 root root
atomic_install "${REMOTE_STAGE}/bin/bunt-settings" /usr/local/libexec/tb375fc/bunt-settings 0755 root root
AGENT_INSTALLED=1
atomic_install "${REMOTE_STAGE}/bin/buntd-agent" /usr/bin/buntd-agent 0755 root root
if [ "$RELOAD_COMP" -eq 1 ]; then
  atomic_install "${REMOTE_STAGE}/bin/bunt-greeter" /usr/bin/bunt-greeter 0755 root root
  atomic_install "${REMOTE_STAGE}/bin/bunt-lock" /usr/bin/bunt-lock 0755 root root
fi
atomic_install "${REMOTE_STAGE}/libexec/auto-brightness" /usr/local/libexec/tb375fc/auto-brightness 0755 root root
atomic_install "${REMOTE_STAGE}/libexec/greeter-brightness" /usr/local/libexec/tb375fc/greeter-brightness 0755 root root

# 2. Launcher, Tablet UX preflight controller, Chromium flags & idempotent WeChatAppEx wrapper.
atomic_install "${REMOTE_STAGE}/tools/tb-app-launch" /usr/local/bin/tb-app-launch 0755 root root
atomic_install "${REMOTE_STAGE}/tools/tb-ux-ctl" /usr/local/bin/tb-ux-ctl 0755 root root
atomic_install "${REMOTE_STAGE}/tools/90-buntos-wayland" /etc/chromium.d/90-buntos-wayland 0644 root root

atomic_install "${REMOTE_STAGE}/tools/tb-webapp-launch" /usr/local/bin/tb-webapp-launch 0755 root root
atomic_install "${REMOTE_STAGE}/tools/90-buntos-mozilla-wayland.sh" /etc/profile.d/90-buntos-mozilla-wayland.sh 0644 root root
atomic_install "${REMOTE_STAGE}/tools/90-buntos-wayland.conf" /usr/lib/environment.d/90-buntos-wayland.conf 0644 root root
atomic_install "${REMOTE_STAGE}/tools/buntos-touch.js" /etc/firefox-esr/buntos-touch.js 0644 root root
atomic_install "${REMOTE_STAGE}/tools/buntos-refresh.js" /etc/firefox-esr/buntos-refresh.js 0644 root root
atomic_install "${REMOTE_STAGE}/tools/91-buntos-webkit-mesa.sh" /etc/profile.d/91-buntos-webkit-mesa.sh 0644 root root
atomic_install "${REMOTE_STAGE}/tools/91-buntos-webkit-mesa" /usr/lib/systemd/user-environment-generators/91-buntos-webkit-mesa 0755 root root
atomic_install "${REMOTE_STAGE}/libexec/session-file-modes" /usr/libexec/buntos/session-file-modes 0755 root root
atomic_install "${REMOTE_STAGE}/tools/packagekit.rules" "$PACKAGEKIT_RULE" 0644 root root

for event in /sys/class/input/event*; do
  if [ -r "$event/device/name" ] && grep -Fxq 'Novatek NT36532 Stylus' "$event/device/name"; then
    STYLUS_PATHS+=("$event")
  fi
done
atomic_install "${REMOTE_STAGE}/tools/internal-input.rules" "$STYLUS_RULE" 0644 root root
STYLUS_RULE_INSTALLED=1
refresh_stylus_rules

WECHAT_DIR="/opt/wechat/RadiumWMPF/runtime"
if [ -d "$WECHAT_DIR" ] && { [ -e "${WECHAT_DIR}/WeChatAppEx" ] || [ -e "${WECHAT_DIR}/WeChatAppEx.real" ]; }; then
  if [ ! -e "${WECHAT_DIR}/WeChatAppEx.real" ]; then
    if ! is_elf "${WECHAT_DIR}/WeChatAppEx"; then
      echo "Refusing to wrap ${WECHAT_DIR}/WeChatAppEx: not an ELF binary and WeChatAppEx.real is missing!" >&2
      exit 1
    fi
    record_backup "${WECHAT_DIR}/WeChatAppEx.real"
    ln "${WECHAT_DIR}/WeChatAppEx" "${WECHAT_DIR}/WeChatAppEx.real"
  else
    if ! is_elf "${WECHAT_DIR}/WeChatAppEx.real"; then
      echo "Corrupt ${WECHAT_DIR}/WeChatAppEx.real: not an ELF binary!" >&2
      exit 1
    fi
  fi
  atomic_install "${REMOTE_STAGE}/tools/WeChatAppEx-wrapper" "${WECHAT_DIR}/WeChatAppEx" 0755 root root
fi

# 3. GTK4 & GTK3 touch ergonomics CSS.
atomic_install "${REMOTE_STAGE}/theme/gtk4-apps.css" /usr/share/buntos/gtk-4.0/buntos.css 0644 root root
atomic_install "${REMOTE_STAGE}/theme/gtk3-apps.css" /usr/share/buntos/gtk-3.0/buntos.css 0644 root root

# Board units shadow the packaged units while preserving existing enablement links.
BOOT_ARTIFACTS=(
  'systemd/buntos-wifi-boot-kick.service|/etc/systemd/system/buntos-wifi-boot-kick.service|0644'
  'systemd/buntos-slot-keep.service|/etc/systemd/system/buntos-slot-keep.service|0644'
  'libexec/wifi-boot-kick|/usr/libexec/buntos/wifi-boot-kick|0755'
  'libexec/charge-guard|/usr/libexec/buntos/charge-guard|0755'
  'libexec/usb-host-watch|/usr/libexec/buntos/usb-host-watch|0755'
  'libexec/irq-balance|/usr/libexec/buntos/irq-balance|0755'
  'systemd/buntos-irq-balance.service|/etc/systemd/system/buntos-irq-balance.service|0644'
  'systemd/buntos-root-compression.service|/etc/systemd/system/buntos-root-compression.service|0644'
  'systemd/buntos-desktop-ready.target|/usr/lib/systemd/user/buntos-desktop-ready.target|0644'
  'tools/90-tb375fc-ufs-rpm.rules|/etc/udev/rules.d/90-tb375fc-ufs-rpm.rules|0644'
  'sbin/buntos-factory|/usr/sbin/buntos-factory|0755'
  'sbin/buntos-usb-workstation|/usr/sbin/buntos-usb-workstation|0755'
)
if [ "$INSTALL_USB_FALLBACK" -eq 1 ]; then
  BOOT_ARTIFACTS+=('tools/tb-usb-net-fallback|/usr/local/sbin/tb-usb-net-fallback|0755')
fi
for artifact in "${BOOT_ARTIFACTS[@]}"; do
  IFS='|' read -r source_path destination mode <<< "$artifact"
  atomic_install "${REMOTE_STAGE}/${source_path}" "$destination" "$mode" root root
done

# 4. Systemd user drop-ins (ConditionUser=!root & auto-brightness override), modprobe.d override & sysctl.
atomic_install "${REMOTE_STAGE}/systemd/wireplumber-no-root.conf" \
  /etc/systemd/user/wireplumber.service.d/no-root.conf 0644 root root
atomic_install "${REMOTE_STAGE}/systemd/filter-chain-no-root.conf" \
  /etc/systemd/user/filter-chain.service.d/no-root.conf 0644 root root
atomic_install "${REMOTE_STAGE}/systemd/buntos-auto-brightness-override.conf" \
  /etc/systemd/user/buntos-auto-brightness.service.d/override.conf 0644 root root
atomic_install "${REMOTE_STAGE}/systemd/buntos-greeter-brightness.service" \
  /etc/systemd/system/buntos-greeter-brightness.service 0644 root root
atomic_install "${REMOTE_STAGE}/modprobe/tb375fc-scp.conf" \
  /etc/modprobe.d/tb375fc-scp.conf 0644 root root

if [ -w /sys/module/tb375fc_scp/parameters/poll_ms ]; then
  PREV_POLL_MS="$(cat /sys/module/tb375fc_scp/parameters/poll_ms 2>/dev/null || true)"
  POLL_MS_CHANGED=1
  printf '500\n' > /sys/module/tb375fc_scp/parameters/poll_ms || true
fi

systemctl daemon-reload
verify_board_boot
for unit in buntos-irq-balance.service buntos-root-compression.service; do
  if ! systemctl is-enabled --quiet "$unit"; then
    record_backup "/etc/systemd/system/multi-user.target.wants/$unit"
    systemctl enable "$unit" >/dev/null
  fi
done
if ! systemctl is-enabled --quiet buntos-greeter-brightness.service 2>/dev/null; then
  record_backup /etc/systemd/system/multi-user.target.wants/buntos-greeter-brightness.service
  systemctl enable buntos-greeter-brightness.service >/dev/null
fi
if systemctl --user -M root@ daemon-reload >/dev/null 2>&1; then
  ROOT_USER_MGR_TOUCHED=1
  if systemctl --user -M root@ is-active --quiet wireplumber.service 2>/dev/null; then
    ROOT_WP_STOPPED=1
    systemctl --user -M root@ stop wireplumber.service >/dev/null 2>&1 || true
  fi
  if systemctl --user -M root@ is-active --quiet filter-chain.service 2>/dev/null; then
    ROOT_FC_STOPPED=1
    systemctl --user -M root@ stop filter-chain.service >/dev/null 2>&1 || true
  fi
fi
systemctl --user -M "${TARGET_USER}@" daemon-reload

# Restart auto-brightness ONLY if it was already active; NEVER force-create ~/.config/buntos/auto-brightness.
if [ "$AB_WAS_ACTIVE" -eq 1 ]; then
  AB_RESTARTED=1
  systemctl --user -M "${TARGET_USER}@" restart buntos-auto-brightness.service
fi
if [ "$AGENT_WAS_ACTIVE" -eq 1 ]; then
  AGENT_RESTARTED=1
  systemctl --user -M "${TARGET_USER}@" restart buntd-agent.service
fi

# Capture previous live sysctl values before applying 90-tb375fc-quiet.conf (M1).
: > "$PREV_SYSCTL_FILE"
while IFS= read -r line; do
  line="${line%%#*}"
  key="$(printf '%s' "$line" | awk -F= 'NF>=2 {gsub(/^[ \t]+|[ \t]+$/, "", $1); print $1}')"
  if [ -n "$key" ]; then
    prev_val="$(sysctl -n "$key" 2>/dev/null || true)"
    if [ -n "$prev_val" ]; then
      printf '%s = %s\n' "$key" "$prev_val" >> "$PREV_SYSCTL_FILE"
    fi
  fi
done < "${REMOTE_STAGE}/sysctl/90-tb375fc-quiet.conf"

atomic_install "${REMOTE_STAGE}/sysctl/90-tb375fc-quiet.conf" \
  /etc/sysctl.d/90-tb375fc-quiet.conf 0644 root root
SYSCTL_APPLIED=1
sysctl -p /etc/sysctl.d/90-tb375fc-quiet.conf >/dev/null

# 5. User foot.ini & .tmux.conf (NEVER overwrite existing user settings unless --seed-user-defaults is passed).
atomic_install "${REMOTE_STAGE}/deploy.rev" /etc/buntos/tb375fc-deploy.rev 0644 root root
CREATED_USER_DIRS=""
for udir in "${TARGET_HOME}/.config" "${TARGET_HOME}/.config/foot" "${TARGET_HOME}/.config/buntos" "${TARGET_HOME}/.config/buntos/actions.d"; do
  if su - "$TARGET_USER" -c '[ -L "$1" ]' _ "$udir"; then
    echo "ERROR: refusing to operate on symlinked user config dir: ${udir}" >&2
    exit 1
  fi
done
for spec in "0755:${TARGET_HOME}/.config" "0755:${TARGET_HOME}/.config/foot" "0755:${TARGET_HOME}/.config/buntos" "0700:${TARGET_HOME}/.config/buntos/actions.d"; do
  umode="${spec%%:*}"
  udir="${spec#*:}"
  if su - "$TARGET_USER" -c '[ ! -d "$1" ]' _ "$udir"; then
    su - "$TARGET_USER" -c 'install -d -m "$1" "$2"' _ "$umode" "$udir"
    CREATED_USER_DIRS="${udir} ${CREATED_USER_DIRS}"
  fi
done
if su - "$TARGET_USER" -c '[ ! -f "$1" ]' _ "${TARGET_HOME}/.config/foot/foot.ini" || [ "$SEED_USER_DEFAULTS" -eq 1 ]; then
  atomic_install_user_file "${REMOTE_STAGE}/tools/foot.ini" "${TARGET_HOME}/.config/foot/foot.ini" 0644
else
  echo "  preserving existing ${TARGET_HOME}/.config/foot/foot.ini"
fi
if su - "$TARGET_USER" -c '[ ! -f "$1" ]' _ "${TARGET_HOME}/.tmux.conf" || [ "$SEED_USER_DEFAULTS" -eq 1 ]; then
  if su - "$TARGET_USER" -c '[ -f "$1" ]' _ "${TARGET_HOME}/.tmux.conf"; then
    TMUX_CONF_EXISTED=1
  fi
  atomic_install_user_file "${REMOTE_STAGE}/tools/tmux.conf" "${TARGET_HOME}/.tmux.conf" 0644

  # Snapshot live tmux state before hot-sourcing tmux.conf so rollback restores exact prior options & bindings (MED-2).
  if su - "$TARGET_USER" -c "tmux list-sessions >/dev/null 2>&1"; then
    python3 - "$TARGET_USER" "$PREV_TMUX_RESTORE" <<'PY'
import re, shlex, subprocess, sys
user, out_path = sys.argv[1:3]
def run_tmux_strict(args):
    res = subprocess.run(
        ["su", "-", user, "-c", "tmux " + " ".join(shlex.quote(a) for a in args)],
        capture_output=True, text=True, check=False,
    )
    if res.returncode != 0:
        raise SystemExit(f"tmux {' '.join(args)} failed (rc={res.returncode}): {res.stderr.strip()}")
    return res.stdout

def parse_options(raw):
    scalars = {}
    arrays = {}
    for line in raw.splitlines():
        if not line.strip():
            continue
        m = re.match(r"^([^\s\[]+)\[(\d+)\]\s+(.*)$", line)
        if m:
            arrays.setdefault(m.group(1), []).append((int(m.group(2)), m.group(3)))
            continue
        parts = line.split(" ", 1)
        if len(parts) == 2:
            scalars[parts[0]] = parts[1]
    for vals in arrays.values():
        vals.sort(key=lambda pair: pair[0])
    return scalars, arrays

g_scalars, _ = parse_options(run_tmux_strict(["show-options", "-g"]))
s_scalars, s_arrays = parse_options(run_tmux_strict(["show-options", "-s"]))
w_scalars, _ = parse_options(run_tmux_strict(["show-window-options", "-g"]))

lines = []
scalar_specs = [
    ("set -g", "set -gu", g_scalars, "mouse"),
    ("set -g", "set -gu", g_scalars, "history-limit"),
    ("set -s", "set -su", s_scalars, "escape-time"),
    ("set -s", "set -su", s_scalars, "default-terminal"),
    ("set -s", "set -su", s_scalars, "set-clipboard"),
    ("set -g", "set -gu", g_scalars, "base-index"),
    ("setw -g", "setw -gu", w_scalars, "pane-base-index"),
    ("set -g", "set -gu", g_scalars, "renumber-windows"),
    ("setw -g", "setw -gu", w_scalars, "mode-keys"),
    ("set -g", "set -gu", g_scalars, "status-position"),
    ("set -g", "set -gu", g_scalars, "status-style"),
    ("set -g", "set -gu", g_scalars, "status-left"),
    ("set -g", "set -gu", g_scalars, "status-left-length"),
    ("set -g", "set -gu", g_scalars, "status-right"),
    ("setw -g", "setw -gu", w_scalars, "window-status-current-style"),
]
for set_cmd, unset_cmd, table, opt in scalar_specs:
    if opt in table:
        lines.append(f"{set_cmd} {opt} {table[opt]}")
    else:
        lines.append(f"{unset_cmd} {opt}")

# Server-scoped indexed/array option: terminal-overrides (preserve original explicit indices)
lines.append("set -su terminal-overrides")
for idx, val in s_arrays.get("terminal-overrides", []):
    lines.append(f"set -s terminal-overrides[{idx}] {val}")

key_specs = [
    ("root", "WheelUpPane"),
    ("root", "WheelDownPane"),
    ("copy-mode-vi", "v"),
    ("copy-mode-vi", "y"),
    ("copy-mode-vi", "Enter"),
    ("copy-mode-vi", "MouseDragEnd1Pane"),
    ("copy-mode", "MouseDragEnd1Pane"),
]
tables_cache = {}
for table, key in key_specs:
    if table not in tables_cache:
        tables_cache[table] = run_tmux_strict(["list-keys", "-T", table]).splitlines()
    pattern = re.compile(rf"^bind-key\s+(?:-\S+\s+)*-T\s+{re.escape(table)}\s+{re.escape(key)}(?:\s|$)")
    matched = [ln for ln in tables_cache[table] if pattern.match(ln)]
    if matched:
        lines.extend(matched)
    else:
        lines.append(f"unbind-key -T {table} {key}")

with open(out_path, "w", encoding="utf-8") as fh:
    fh.write("\n".join(lines) + "\n")
PY
    TMUX_SOURCED=1
    su - "$TARGET_USER" -c "tmux source-file '${TARGET_HOME}/.tmux.conf'" >/dev/null 2>&1 || true
  fi
else
  echo "  preserving existing ${TARGET_HOME}/.tmux.conf"
fi

# 6. User GSettings: preserve all user preferences on routine deploys; only apply tablet defaults with --seed-user-defaults.
if [ "$SEED_USER_DEFAULTS" -eq 1 ] && [ -S "/run/user/${TARGET_UID}/bus" ]; then
  PREV_DOCK_AUTOHIDE="$(su - "$TARGET_USER" -c "
    export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
    export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
    gsettings get org.buntos.shell dock-autohide
  ")"
  PREV_CC_LAYOUT="$(su - "$TARGET_USER" -c "
    export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
    export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
    gsettings get org.buntos.shell control-center-layout
  ")"
  GSETTINGS_CHANGED=1
  su - "$TARGET_USER" -c "
    set -euo pipefail
    export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
    export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
    gsettings set org.buntos.shell dock-autohide \"'maximized'\"
    current=\"\$(gsettings get org.buntos.shell control-center-layout)\"
    updated=\"\$(python3 - \"\$current\" <<'PY'
import ast, sys
raw = sys.argv[1].strip()
if raw.startswith('@as '):
    raw = raw[4:].strip()
items = list(ast.literal_eval(raw))
existing_ids = {entry.split(':', 1)[0] for entry in items if ':' in entry}
additions = [
    ('screen-rotation', 'screen-rotation:medium'),
    ('auto-brightness', 'auto-brightness:small'),
    ('on-screen-keyboard', 'on-screen-keyboard:small'),
]
to_insert = [spec for cid, spec in additions if cid not in existing_ids]
if to_insert:
    idx = next((i for i, e in enumerate(items) if e.startswith('display:')), len(items))
    items[idx:idx] = to_insert
print(repr(items))
PY
)\"
    gsettings set org.buntos.shell control-center-layout \"\$updated\"
  "
fi

# 7. Zero-window-loss hot-reload of bunt-shell (default), or full auto-relogin compositor reload (--reload-comp).
comp_pid="$OLD_COMP_PID"
if [ "$RELOAD_COMP" -eq 1 ]; then
  echo "  reloading full Wayland compositor session for ${TARGET_USER} via greetd auto-relogin..."
  ORIG_GREETD_SHA="$(sha256sum /etc/greetd/config.toml | awk '{print $1}')"
  orig_greetd_staging="$(mktemp /etc/greetd/.config.toml.orig.XXXXXX)"
  if ! cp -a /etc/greetd/config.toml "$orig_greetd_staging" || [ ! -s "$orig_greetd_staging" ]; then
    rm -f "$orig_greetd_staging"
    echo "ERROR: failed to back up /etc/greetd/config.toml" >&2
    exit 1
  fi
  ORIG_GREETD_CFG="$orig_greetd_staging"
  TMP_GREETD_CFG="$(mktemp /etc/greetd/.config.toml.relogin.XXXXXX)"
  cat "$ORIG_GREETD_CFG" > "$TMP_GREETD_CFG"
  printf '\n[initial_session]\ncommand = "/usr/libexec/buntos/session"\nuser = "%s"\n' "$TARGET_USER" >> "$TMP_GREETD_CFG"
  chmod 0644 "$TMP_GREETD_CFG"
  mv -f "$TMP_GREETD_CFG" /etc/greetd/config.toml
  TMP_GREETD_CFG=""

  GREETD_STOPPED=1
  systemctl stop greetd.service
  rm -f /run/greetd.run
  COMP_RELOADED=1
  systemctl start greetd.service

  new_comp_pid=""
  new_shell_pid=""
  for _ in $(seq 1 40); do
    sleep 0.25
    cand_comp="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
    if [ -n "$cand_comp" ] && [ "$cand_comp" != "$comp_pid" ]; then
      cand_shell="$(pgrep -u "$TARGET_UID" -P "$cand_comp" -f 'bunt-shell' | head -n1 || true)"
      if [ -n "$cand_shell" ]; then
        new_comp_pid="$cand_comp"
        new_shell_pid="$cand_shell"
        break
      fi
    fi
  done
  restore_greetd

  if [ -z "$new_comp_pid" ] || [ -z "$new_shell_pid" ]; then
    echo "ERROR: new bunt-comp / bunt-shell did not start within 10s" >&2
    exit 1
  fi
  AUX_SERVICES_RESTARTED=1
  systemctl --user -M "${TARGET_USER}@" restart tb-snip-pin.service bunt-cross-screen.service >/dev/null 2>&1 || true
  echo "  compositor session reloaded cleanly (bunt-comp PID ${new_comp_pid}, bunt-shell PID ${new_shell_pid})"
elif [ "$RELOAD_SHELL" -eq 1 ] && [ -n "$comp_pid" ]; then
  if comp_exit_with_shell_enabled; then
    echo "  skipping bunt-shell hot-reload because exit-with-shell=true is configured"
  else
    old_shell_pid="$(pgrep -u "$TARGET_UID" -P "$comp_pid" -f 'bunt-shell' | head -n1 || true)"
    if [ -n "$old_shell_pid" ]; then
      SHELL_RESTARTED=1
      kill -TERM "$old_shell_pid"
      new_shell_pid=""
      for _ in $(seq 1 25); do
        sleep 0.2
        cand="$(pgrep -u "$TARGET_UID" -P "$comp_pid" -f 'bunt-shell' | head -n1 || true)"
        if [ -n "$cand" ] && [ "$cand" != "$old_shell_pid" ]; then
          new_shell_pid="$cand"
          break
        fi
      done
      now_comp_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
      if [ "$now_comp_pid" != "$comp_pid" ]; then
        echo "ERROR: bunt-comp PID changed unexpectedly (${comp_pid} -> ${now_comp_pid})" >&2
        exit 1
      fi
      if [ -z "$new_shell_pid" ]; then
        echo "ERROR: bunt-shell did not respawn within 5s after SIGTERM" >&2
        exit 1
      fi
      echo "  bunt-shell hot-reloaded cleanly (PID ${old_shell_pid} -> ${new_shell_pid}; bunt-comp PID ${comp_pid} untouched)"
    fi
  fi
fi

# 8. Mandatory post-deploy verification INSIDE the rollback-protected transaction (H1, M5).
echo "[5/5] Verifying SHA-256 digests, unit continuity & running /proc/<pid>/exe before commit..."
verify_sha() {
  local path="$1" expected="$2"
  local actual
  actual="$(sha256sum "$path" | awk '{print $1}')"
  if [ "$actual" != "$expected" ]; then
    echo "ERROR: SHA-256 mismatch on ${path}: got ${actual}, expected ${expected}" >&2
    exit 1
  fi
}

verify_sha /usr/bin/bunt-comp "$EXPECTED_COMP_SHA"
verify_sha /usr/local/libexec/tb375fc/bunt-shell "$EXPECTED_SHELL_SHA"
verify_sha /usr/local/libexec/tb375fc/bunt-settings "$EXPECTED_SETTINGS_SHA"
verify_sha /usr/bin/buntd-agent "$EXPECTED_AGENT_SHA"
if [ "$RELOAD_COMP" -eq 1 ]; then
  verify_sha /usr/bin/bunt-greeter "$EXPECTED_GREETER_SHA"
  verify_sha /usr/bin/bunt-lock "$EXPECTED_LOCK_SHA"
fi
verify_sha /usr/local/libexec/tb375fc/auto-brightness "$EXPECTED_AB_SHA"
verify_sha /usr/local/libexec/tb375fc/greeter-brightness "$EXPECTED_GB_SHA"
verify_sha /usr/local/bin/tb-ux-ctl "$EXPECTED_UX_CTL_SHA"
verify_boot_artifacts
runuser -u polkitd -- test -r "$PACKAGEKIT_RULE"
for event in "${STYLUS_PATHS[@]}"; do
  udevadm info --query=property --path="$event" | grep -Fx 'BUNTOS_INPUT_INTERNAL=1' >/dev/null
done


# Verify effective target-user session & live compositor PATH resolution for both wrapper-launched apps (HIGH-3).
session_path="$(systemctl --user -M "${TARGET_USER}@" show-environment 2>/dev/null | sed -n 's/^PATH=//p' | head -n1 || true)"
if [ -z "$session_path" ]; then
  session_path="$(su - "$TARGET_USER" -c 'printf %s "$PATH"' 2>/dev/null || true)"
fi
if [ -z "$session_path" ]; then
  echo "ERROR: unable to determine target user session PATH for ${TARGET_USER}" >&2
  exit 1
fi
post_comp_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
post_comp_path=""
if [ -n "$post_comp_pid" ]; then
  if [ ! -r "/proc/${post_comp_pid}/environ" ]; then
    echo "ERROR: live bunt-comp PID ${post_comp_pid} environ is unreadable during post-deploy verification" >&2
    exit 1
  fi
  post_comp_path="$(tr '\0' '\n' < "/proc/${post_comp_pid}/environ" | sed -n 's/^PATH=//p' | head -n1 || true)"
  if [ -z "$post_comp_path" ]; then
    echo "ERROR: live bunt-comp PID ${post_comp_pid} has no PATH in environ during post-deploy verification" >&2
    exit 1
  fi
fi
for app in bunt-shell bunt-settings; do
  resolved_app="$(su - "$TARGET_USER" -c 'PATH="$1" command -v "$2" 2>/dev/null || true' _ "$session_path" "$app")"
  if [ "$resolved_app" != "/usr/local/bin/${app}" ] || [ ! -x "/usr/local/libexec/tb375fc/${app}" ]; then
    echo "ERROR: effective launcher resolution failed for ${app} in ${TARGET_USER} session PATH (${session_path}); resolved=${resolved_app:-none}" >&2
    exit 1
  fi
  if [ -n "$post_comp_path" ]; then
    comp_resolved_app="$(su - "$TARGET_USER" -c 'PATH="$1" command -v "$2" 2>/dev/null || true' _ "$post_comp_path" "$app")"
    if [ "$comp_resolved_app" != "/usr/local/bin/${app}" ]; then
      echo "ERROR: effective launcher resolution failed for ${app} in live bunt-comp PATH (${post_comp_path}); resolved=${comp_resolved_app:-none}" >&2
      exit 1
    fi
  fi
done

test -f /etc/systemd/user/buntos-auto-brightness.service.d/override.conf
test -f /etc/systemd/system/buntos-greeter-brightness.service
test -f /etc/modprobe.d/tb375fc-scp.conf

ab_state="$(systemctl --user -M "${TARGET_USER}@" is-active buntos-auto-brightness.service 2>/dev/null || true)"
echo "  buntos-auto-brightness.service=${ab_state:-inactive}"
if [ "$AB_WAS_ACTIVE" -eq 1 ] && [ "$ab_state" != "active" ]; then
  echo "ERROR: buntos-auto-brightness.service was active before deploy but is now '${ab_state:-inactive}'" >&2
  exit 1
fi
if [ "$ab_state" = "active" ]; then
  ab_pid="$(systemctl --user -M "${TARGET_USER}@" show -p MainPID --value buntos-auto-brightness.service)"
  if [ -z "$ab_pid" ] || [ "$ab_pid" = "0" ] || [ ! -r "/proc/${ab_pid}/cmdline" ]; then
    echo "ERROR: buntos-auto-brightness.service is active but MainPID=${ab_pid} is invalid" >&2
    exit 1
  fi
  ab_cmd="$(tr '\0' ' ' < "/proc/${ab_pid}/cmdline")"
  if [[ "$ab_cmd" != *"/usr/local/libexec/tb375fc/auto-brightness"* ]]; then
    echo "ERROR: auto-brightness MainPID ${ab_pid} is not running override binary: ${ab_cmd}" >&2
    exit 1
  fi
  echo "  verified auto-brightness PID ${ab_pid}: ${ab_cmd}"
fi

agent_state=""
agent_rc=1
for _ in $(seq 1 20); do
  agent_rc=0
  agent_state="$(systemctl --user -M "${TARGET_USER}@" is-active buntd-agent.service 2>/dev/null)" || agent_rc=$?
  if [ "$agent_rc" -eq 3 ]; then
    case "$agent_state" in
      activating|reloading|deactivating) sleep 0.25; continue ;;
    esac
  fi
  break
done
echo "  buntd-agent.service=${agent_state:-empty} (rc=${agent_rc})"
if [ "$agent_state" = "failed" ]; then
  echo "ERROR: buntd-agent.service is in failed state after deploy" >&2
  exit 1
fi
agent_exec="$(systemctl --user -M "${TARGET_USER}@" show -p ExecStart --value buntd-agent.service 2>/dev/null || true)"
agent_exec_paths="$(printf '%s\n' "$agent_exec" | sed -n 's/^[[:space:]]*{[[:space:]]*path=\([^ ;]*\)[[:space:]]*;.*/\1/p')"
if [ "$agent_exec_paths" != "/usr/bin/buntd-agent" ]; then
  echo "ERROR: buntd-agent.service effective ExecStart path is '${agent_exec_paths:-none}' (expected exactly /usr/bin/buntd-agent; raw=${agent_exec})" >&2
  exit 1
fi
if [ "$AGENT_WAS_ACTIVE" -eq 1 ] && { [ "$agent_rc" -ne 0 ] || [ "$agent_state" != "active" ]; }; then
  echo "ERROR: buntd-agent.service was active before deploy but is now '${agent_state:-empty}' (rc=${agent_rc})" >&2
  exit 1
fi
if [ "$agent_rc" -eq 0 ] && [ "$agent_state" = "active" ]; then
  agent_pid="$(systemctl --user -M "${TARGET_USER}@" show -p MainPID --value buntd-agent.service)"
  if [ -z "$agent_pid" ] || [ "$agent_pid" = "0" ] || [ ! -r "/proc/${agent_pid}/exe" ]; then
    echo "ERROR: buntd-agent.service is active but MainPID=${agent_pid} is invalid" >&2
    exit 1
  fi
  agent_exe="$(readlink -f "/proc/${agent_pid}/exe" || true)"
  if [ "$agent_exe" != "/usr/bin/buntd-agent" ]; then
    echo "ERROR: buntd-agent MainPID ${agent_pid} exe=${agent_exe} (expected /usr/bin/buntd-agent)" >&2
    exit 1
  fi
  verify_sha "/proc/${agent_pid}/exe" "$EXPECTED_AGENT_SHA"
  echo "  verified buntd-agent PID ${agent_pid}: ${agent_exe}"
elif [ "$agent_rc" -eq 3 ] && [ "$agent_state" = "inactive" ]; then
  agent_sock_rc=0
  agent_sock_state="$(systemctl --user -M "${TARGET_USER}@" is-active buntd-agent.socket 2>/dev/null)" || agent_sock_rc=$?
  if [ "$agent_sock_rc" -ne 0 ] || [ "$agent_sock_state" != "active" ]; then
    echo "ERROR: buntd-agent.service is inactive and buntd-agent.socket is '${agent_sock_state:-empty}' (rc=${agent_sock_rc}, expected active)" >&2
    exit 1
  fi
  echo "  verified buntd-agent.socket=active (ExecStart=/usr/bin/buntd-agent)"
else
  echo "ERROR: buntd-agent.service is in unexpected state '${agent_state:-empty}' (rc=${agent_rc}; expected active/rc=0 or inactive/rc=3)" >&2
  exit 1
fi

now_comp_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
if [ -z "$now_comp_pid" ]; then
  if [ "$RELOAD_COMP" -eq 1 ] || [ "$COMP_WAS_RUNNING" -eq 1 ]; then
    echo "ERROR: bunt-comp is not running after deploy" >&2
    exit 1
  fi
else
  if [ "$RELOAD_COMP" -eq 0 ] && [ "$COMP_WAS_RUNNING" -eq 1 ] && [ "$now_comp_pid" != "$OLD_COMP_PID" ]; then
    echo "ERROR: bunt-comp PID changed without --reload-comp (${OLD_COMP_PID} -> ${now_comp_pid})" >&2
    exit 1
  fi
  comp_exe="$(readlink -f "/proc/${now_comp_pid}/exe" || true)"
  comp_sha="$(sha256sum "/proc/${now_comp_pid}/exe" | awk '{print $1}')"
  echo "  bunt-comp PID ${now_comp_pid} exe=${comp_exe} sha256=${comp_sha}"
  if [ "$RELOAD_COMP" -eq 1 ] && [ "$comp_exe" != "/usr/bin/bunt-comp" ]; then
    echo "ERROR: bunt-comp PID ${now_comp_pid} exe=${comp_exe} (expected /usr/bin/bunt-comp)" >&2
    exit 1
  fi
  if [ "$RELOAD_COMP" -eq 1 ]; then
    verify_sha "/proc/${now_comp_pid}/exe" "$EXPECTED_COMP_SHA"
  elif [ "$comp_sha" != "$EXPECTED_COMP_SHA" ]; then
    echo '  the staged compositor will load when the desktop session next starts'
  fi
  exit_with_shell=0
  if comp_exit_with_shell_enabled; then
    exit_with_shell=1
  fi
  shell_pid="$(pgrep -u "$TARGET_UID" -P "$now_comp_pid" -f 'bunt-shell' | head -n1 || true)"
  if [ -z "$shell_pid" ]; then
    if [ "$RELOAD_COMP" -eq 1 ] || { [ "$RELOAD_SHELL" -eq 1 ] && [ "$exit_with_shell" -eq 0 ]; }; then
      echo "ERROR: bunt-shell is not running under bunt-comp PID ${now_comp_pid}" >&2
      exit 1
    fi
  else
    shell_exe="$(readlink -f "/proc/${shell_pid}/exe" || true)"
    echo "  bunt-shell PID ${shell_pid} exe=${shell_exe}"
    if [ "$RELOAD_COMP" -eq 1 ] || { [ "$RELOAD_SHELL" -eq 1 ] && [ "$exit_with_shell" -eq 0 ]; }; then
      if [ "$shell_exe" != "/usr/local/libexec/tb375fc/bunt-shell" ]; then
        echo "ERROR: bunt-shell PID ${shell_pid} exe=${shell_exe} (expected /usr/local/libexec/tb375fc/bunt-shell)" >&2
        exit 1
      fi
      verify_sha "/proc/${shell_pid}/exe" "$EXPECTED_SHELL_SHA"
    fi
  fi
fi

# Publish the rollback pointer only after all installations and live checks succeed.
generation_state record
CURRENT_GENERATION_TMP="$(mktemp "${BACKUP_ROOT}/.current.XXXXXX")"
printf '%s\n' "$GEN_ID" > "$CURRENT_GENERATION_TMP"
sync "$CURRENT_GENERATION_TMP"
mv -fT "$CURRENT_GENERATION_TMP" "$CURRENT_GENERATION"
trap - EXIT HUP INT TERM
echo "  generation ${GEN_ID} committed (backup retained at ${GEN_DIR})"
if ! find "$BACKUP_ROOT" -mindepth 1 -maxdepth 1 -type d -name 'gen-*' | sort | head -n -5 | xargs -r rm -rf --; then
  echo 'WARNING: deployment committed, but older backup generations could not be pruned' >&2
fi
APPLY

if [ "$ROLLBACK_LATEST" -eq 0 ]; then
  echo 'Deployment complete.'
fi

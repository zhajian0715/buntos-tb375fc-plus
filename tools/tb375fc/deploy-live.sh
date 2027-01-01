#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Idempotent, atomic live deployment script for Lenovo Xiaoxin Pad Pro 12.7 2025 (TB375FC) buntOS.
# Stages stripped release binaries (bunt-comp, bunt-shell, bunt-settings), activates all non-disruptive
# user/system fixes immediately, and hot-reloads bunt-shell via bunt-comp's built-in 500ms shell supervisor
# WITHOUT killing bunt-comp or closing open Wayland application windows (unless --reload-comp is passed).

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
  --dry-run                Validate inputs, strip staging bundle, and run remote preflight without mutating
  -h, --help               Show this help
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

REQUIRED_FILES=(
  "${REPO_ROOT}/tools/tb375fc/tb-app-launch"
  "${REPO_ROOT}/tools/tb375fc/WeChatAppEx-wrapper"
  "${REPO_ROOT}/tools/tb375fc/90-buntos-wayland"
  "${REPO_ROOT}/tools/tb375fc/foot.ini"
  "${REPO_ROOT}/tools/tb375fc/tmux.conf"
  "${REPO_ROOT}/theme/gtk4-apps.css"
  "${REPO_ROOT}/theme/gtk3-apps.css"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/wireplumber.service.d/no-root.conf"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/systemd/user/filter-chain.service.d/no-root.conf"
  "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/sysctl.d/90-tb375fc-quiet.conf"
)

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
         "${STAGE_DIR}/payload/tools" \
         "${STAGE_DIR}/payload/theme" \
         "${STAGE_DIR}/payload/systemd" \
         "${STAGE_DIR}/payload/sysctl"

echo "[1/5] Preparing stripped aarch64 release binaries..."
if [ "$(uname -s)" = "Darwin" ]; then
  for bin in bunt-comp bunt-shell bunt-settings; do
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
  for bin in bunt-comp bunt-shell bunt-settings; do
    src="${LIMA_RELEASE_DIR}/${bin}"
    [ -x "$src" ] || { echo "Missing binary: $src" >&2; exit 1; }
    cp -f "$src" "${STAGE_DIR}/payload/bin/${bin}"
    strip --strip-unneeded "${STAGE_DIR}/payload/bin/${bin}"
    chmod 0755 "${STAGE_DIR}/payload/bin/${bin}"
  done
fi

# Verify every staged binary is a valid non-empty AArch64 ELF (e_machine == 0xB7 == 183).
python3 - "${STAGE_DIR}/payload/bin" <<'PY'
import os, struct, sys
bin_dir = sys.argv[1]
for name in ("bunt-comp", "bunt-shell", "bunt-settings"):
    p = os.path.join(bin_dir, name)
    st = os.stat(p)
    if st.st_size < 1024 * 1024:
        raise SystemExit(f"{name}: unexpectedly small ({st.st_size} bytes)")
    with open(p, "rb") as f:
        hdr = f.read(20)
    if hdr[:4] != b"\x7fELF" or hdr[4] != 2 or hdr[5] != 1:
        raise SystemExit(f"{name}: not a 64-bit little-endian ELF")
    (e_type, e_machine) = struct.unpack("<HH", hdr[16:20])
    if e_machine != 183:
        raise SystemExit(f"{name}: expected EM_AARCH64 (183), got {e_machine}")
    print(f"  verified {name}: ELF64 AArch64, {st.st_size / (1024*1024):.2f} MiB")
PY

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
cp -f "${REPO_ROOT}/bsp/lenovo-tb375fc/mkosi.extra/etc/sysctl.d/90-tb375fc-quiet.conf" \
      "${STAGE_DIR}/payload/sysctl/90-tb375fc-quiet.conf"

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=8)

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

# Verify /usr/local/bin/{bunt-shell,bunt-settings} override guards still match /usr/bin stock binaries.
if [ -x /usr/local/bin/bunt-shell ]; then
  expected_shell_sha="$(awk '/\/usr\/bin\/bunt-shell/ {print $1; exit}' /usr/local/bin/bunt-shell)"
  actual_shell_sha="$(sha256sum /usr/bin/bunt-shell | awk '{print $1}')"
  if [ -n "$expected_shell_sha" ] && [ "$expected_shell_sha" != "$actual_shell_sha" ]; then
    echo "SHA256 mismatch on /usr/bin/bunt-shell (${actual_shell_sha} != ${expected_shell_sha}); /usr/local/libexec/tb375fc/bunt-shell would be bypassed!" >&2
    exit 1
  fi
fi

if [ -x /usr/local/bin/bunt-settings ]; then
  expected_settings_sha="$(awk '/\/usr\/bin\/bunt-settings/ {print $1; exit}' /usr/local/bin/bunt-settings)"
  actual_settings_sha="$(sha256sum /usr/bin/bunt-settings | awk '{print $1}')"
  if [ -n "$expected_settings_sha" ] && [ "$expected_settings_sha" != "$actual_settings_sha" ]; then
    echo "SHA256 mismatch on /usr/bin/bunt-settings (${actual_settings_sha} != ${expected_settings_sha}); /usr/local/libexec/tb375fc/bunt-settings would be bypassed!" >&2
    exit 1
  fi
fi

echo "  remote preflight OK (arch=aarch64, free=$((avail_kb / 1024)) MiB, wrapper guards verified)"
PREFLIGHT

if [ "$DRY_RUN" -eq 1 ]; then
  echo "[DRY-RUN] All preflight and binary checks succeeded; exiting without modifying ${HOST}."
  exit 0
fi

echo "[3/5] Uploading staging payload to ${HOST}..."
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

echo "[4/5] Applying atomic installs & live non-disruptive activations on ${HOST}..."
ssh "${SSH_OPTS[@]}" "$HOST" \
  "REMOTE_STAGE='${REMOTE_STAGE}' TARGET_USER='${TARGET_USER}' RELOAD_SHELL='${RELOAD_SHELL}' RELOAD_COMP='${RELOAD_COMP}' bash -s" <<'APPLY'
set -euo pipefail

TARGET_UID="$(id -u "$TARGET_USER")"
TARGET_GID="$(id -g "$TARGET_USER")"
TARGET_HOME="$(getent passwd "$TARGET_USER" | cut -d: -f6)"

if [ -z "$TARGET_HOME" ] || [ ! -d "$TARGET_HOME" ]; then
  echo "Invalid home directory for ${TARGET_USER}: ${TARGET_HOME}" >&2
  exit 1
fi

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

backup_once() {
  local dst="$1"
  local bak="${dst}.bak-pre-unified"
  if [ -e "$dst" ] && [ ! -e "$bak" ]; then
    cp -a "$dst" "$bak"
  fi
}

# Atomically write src -> dst on dst's filesystem (prevents ETXTBSY on running binaries & partial reads).
atomic_install() {
  local src="$1" dst="$2" mode="$3" owner="$4" group="$5"
  local dir base tmp
  dir="$(dirname "$dst")"
  base="$(basename "$dst")"
  install -d -m 0755 "$dir"
  tmp="$(mktemp "${dir}/.${base}.tmp.XXXXXX")"
  if ! { cp -f "$src" "$tmp" && chown "${owner}:${group}" "$tmp" && chmod "$mode" "$tmp" && sync "$tmp" && mv -f "$tmp" "$dst"; }; then
    rm -f "$tmp"
    return 1
  fi
}

# 1. Stage stripped release binaries (NEVER touch /usr/bin/bunt-shell or /usr/bin/bunt-settings!).
backup_once /usr/bin/bunt-comp
backup_once /usr/local/libexec/tb375fc/bunt-shell
backup_once /usr/local/libexec/tb375fc/bunt-settings

atomic_install "${REMOTE_STAGE}/bin/bunt-comp" /usr/bin/bunt-comp 0755 root root
atomic_install "${REMOTE_STAGE}/bin/bunt-shell" /usr/local/libexec/tb375fc/bunt-shell 0755 root root
atomic_install "${REMOTE_STAGE}/bin/bunt-settings" /usr/local/libexec/tb375fc/bunt-settings 0755 root root

# 2. Launcher, Chromium flags & idempotent WeChatAppEx wrapper.
backup_once /usr/local/bin/tb-app-launch
atomic_install "${REMOTE_STAGE}/tools/tb-app-launch" /usr/local/bin/tb-app-launch 0755 root root
atomic_install "${REMOTE_STAGE}/tools/90-buntos-wayland" /etc/chromium.d/90-buntos-wayland 0644 root root

WECHAT_DIR="/opt/wechat/RadiumWMPF/runtime"
if [ -d "$WECHAT_DIR" ] && { [ -e "${WECHAT_DIR}/WeChatAppEx" ] || [ -e "${WECHAT_DIR}/WeChatAppEx.real" ]; }; then
  if [ ! -e "${WECHAT_DIR}/WeChatAppEx.real" ]; then
    if ! is_elf "${WECHAT_DIR}/WeChatAppEx"; then
      echo "Refusing to wrap ${WECHAT_DIR}/WeChatAppEx: not an ELF binary and WeChatAppEx.real is missing!" >&2
      exit 1
    fi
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
backup_once /usr/share/buntos/gtk-4.0/buntos.css
backup_once /usr/share/buntos/gtk-3.0/buntos.css
atomic_install "${REMOTE_STAGE}/theme/gtk4-apps.css" /usr/share/buntos/gtk-4.0/buntos.css 0644 root root
atomic_install "${REMOTE_STAGE}/theme/gtk3-apps.css" /usr/share/buntos/gtk-3.0/buntos.css 0644 root root

# 4. Systemd user drop-ins (ConditionUser=!root) & sysctl console quiet.
atomic_install "${REMOTE_STAGE}/systemd/wireplumber-no-root.conf" \
  /etc/systemd/user/wireplumber.service.d/no-root.conf 0644 root root
atomic_install "${REMOTE_STAGE}/systemd/filter-chain-no-root.conf" \
  /etc/systemd/user/filter-chain.service.d/no-root.conf 0644 root root
systemctl --user -M root@ daemon-reload >/dev/null 2>&1 || true
systemctl --user -M root@ stop wireplumber.service filter-chain.service >/dev/null 2>&1 || true
systemctl --user -M "${TARGET_USER}@" daemon-reload >/dev/null 2>&1 || true

atomic_install "${REMOTE_STAGE}/sysctl/90-tb375fc-quiet.conf" \
  /etc/sysctl.d/90-tb375fc-quiet.conf 0644 root root
sysctl -p /etc/sysctl.d/90-tb375fc-quiet.conf >/dev/null

# 5. User foot.ini, .tmux.conf & auto-brightness state file.
install -d -m 0755 -o "$TARGET_USER" -g "${TARGET_GID}" "${TARGET_HOME}/.config/foot" "${TARGET_HOME}/.config/buntos"
backup_once "${TARGET_HOME}/.config/foot/foot.ini"
backup_once "${TARGET_HOME}/.tmux.conf"
atomic_install "${REMOTE_STAGE}/tools/foot.ini" "${TARGET_HOME}/.config/foot/foot.ini" 0644 "$TARGET_USER" "$TARGET_GID"
atomic_install "${REMOTE_STAGE}/tools/tmux.conf" "${TARGET_HOME}/.tmux.conf" 0644 "$TARGET_USER" "$TARGET_GID"

if [ ! -f "${TARGET_HOME}/.config/buntos/auto-brightness" ]; then
  tmp_ab="$(mktemp "${TARGET_HOME}/.config/buntos/.auto-brightness.tmp.XXXXXX")"
  printf '0\n' > "$tmp_ab"
  chown "${TARGET_USER}:${TARGET_GID}" "$tmp_ab"
  chmod 0644 "$tmp_ab"
  mv -f "$tmp_ab" "${TARGET_HOME}/.config/buntos/auto-brightness"
fi

systemctl --user -M "${TARGET_USER}@" enable --now buntos-auto-brightness.service >/dev/null 2>&1 || \
  systemctl --user -M "${TARGET_USER}@" start buntos-auto-brightness.service >/dev/null 2>&1 || true

# Hot-source tmux.conf if a user tmux server is active.
su - "$TARGET_USER" -c "tmux list-sessions >/dev/null 2>&1 && tmux source-file '${TARGET_HOME}/.tmux.conf' || true"

# 6. Update user GSettings (dock-autohide='maximized' + gap-free 4-column tablet row in control-center-layout).
if [ -S "/run/user/${TARGET_UID}/bus" ]; then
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
comp_pid="$(pgrep -u "$TARGET_UID" -x bunt-comp | head -n1 || true)"
if [ "$RELOAD_COMP" -eq 1 ]; then
  echo "  reloading full Wayland compositor session for ${TARGET_USER} via greetd auto-relogin..."
  ORIG_CFG="$(mktemp /etc/greetd/.config.toml.orig.XXXXXX)"
  TMP_CFG="$(mktemp /etc/greetd/.config.toml.relogin.XXXXXX)"
  cp -a /etc/greetd/config.toml "$ORIG_CFG"
  restore_greetd() {
    if [ -f "$ORIG_CFG" ]; then
      mv -f "$ORIG_CFG" /etc/greetd/config.toml
    fi
    rm -f "$TMP_CFG"
  }
  trap restore_greetd EXIT
  cat "$ORIG_CFG" > "$TMP_CFG"
  printf '\n[initial_session]\ncommand = "/usr/libexec/buntos/session"\nuser = "%s"\n' "$TARGET_USER" >> "$TMP_CFG"
  chmod 0644 "$TMP_CFG"
  mv -f "$TMP_CFG" /etc/greetd/config.toml

  systemctl stop greetd.service
  rm -f /run/greetd.run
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
  trap - EXIT

  if [ -z "$new_comp_pid" ] || [ -z "$new_shell_pid" ]; then
    echo "ERROR: new bunt-comp / bunt-shell did not start within 10s" >&2
    exit 1
  fi
  systemctl --user -M "${TARGET_USER}@" restart tb-snip-pin.service bunt-cross-screen.service >/dev/null 2>&1 || true
  echo "  compositor session reloaded cleanly (bunt-comp PID ${new_comp_pid}, bunt-shell PID ${new_shell_pid})"
elif [ "$RELOAD_SHELL" -eq 1 ] && [ -n "$comp_pid" ]; then
  if grep -Eq '^[[:space:]]*exit-with-shell[[:space:]]*=[[:space:]]*true' \
      /etc/buntos/comp.toml "${TARGET_HOME}/.config/buntos/comp.toml" 2>/dev/null; then
    echo "  skipping bunt-shell hot-reload because exit-with-shell=true is configured"
  else
    old_shell_pid="$(pgrep -u "$TARGET_UID" -P "$comp_pid" -f 'bunt-shell' | head -n1 || true)"
    if [ -n "$old_shell_pid" ]; then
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
APPLY

echo "[5/5] Verifying post-deploy state on ${HOST}..."
ssh "${SSH_OPTS[@]}" "$HOST" "TARGET_USER='${TARGET_USER}' bash -s" <<'VERIFY_POST'
set -euo pipefail
TARGET_UID="$(id -u "$TARGET_USER")"
ls -lh /usr/bin/bunt-comp /usr/local/libexec/tb375fc/bunt-shell /usr/local/libexec/tb375fc/bunt-settings /usr/local/bin/tb-app-launch
if [ -d /opt/wechat/RadiumWMPF/runtime ]; then
  ls -lh /opt/wechat/RadiumWMPF/runtime/WeChatAppEx /opt/wechat/RadiumWMPF/runtime/WeChatAppEx.real
fi
systemctl --user -M "${TARGET_USER}@" is-active buntos-auto-brightness.service
su - "$TARGET_USER" -c "
  export XDG_RUNTIME_DIR='/run/user/${TARGET_UID}'
  export DBUS_SESSION_BUS_ADDRESS='unix:path=/run/user/${TARGET_UID}/bus'
  echo \"dock-autohide=\$(gsettings get org.buntos.shell dock-autohide)\"
  echo \"control-center-layout=\$(gsettings get org.buntos.shell control-center-layout)\"
"
ps -ef | grep -E "bunt-comp|bunt-shell" | grep -v grep
VERIFY_POST

echo "Deployment complete."

#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Update optional tools found only on an installed workstation.
set -euo pipefail
account=${1:?usage: align-workstation.sh USER [--restore-startup]}
mode=${2:-apply}
[[ "$mode" == apply || "$mode" == --restore-startup ]]
[[ "$account" =~ ^[a-z_][a-z0-9_-]*$ && $(id -u) = 0 ]]
test "$(findmnt -n -o FSROOT /)" = /buntos-full
systemctl is-active --quiet buntos-usb-sshd.service
systemctl is-active --quiet tailscaled.service
hub=/usr/local/bin/tb-agent-hub
if [[ "$mode" == apply && -f "$hub" && ! -L "$hub" && -x /usr/bin/firefox-esr ]] && grep -Fq /usr/bin/chromium "$hub"; then
  backup=$(mktemp -d /var/backups/tb375fc-workstation.XXXXXXXX)
  chmod 0700 "$backup"
  echo "Workstation backup: $backup"
  cp -a "$hub" "$backup/"
  python3 - "$hub" <<'PY'
import os,sys,stat,tempfile
from pathlib import Path
path=Path(sys.argv[1])
s=path.read_text()
if '/usr/bin/chromium' in s:
    lines=s.splitlines(keepends=True)
    rows=[i for i,line in enumerate(lines) if '("chromium", "Chromium' in line]
    if len(rows)!=1:
        raise SystemExit("unrecognized hub browser list")
    slot=rows[0]
    if any('("firefox' in line for line in lines):
        lines.pop(slot)
    else:
        lines[slot]='            ("firefox-esr", "Firefox ESR", "Wayland 浏览器", "firefox-esr", "/usr/bin/firefox-esr", ["raw", "/usr/bin/firefox-esr"], True, 600),\n'
    updated=''.join(lines).replace('elif app_id == "chromium":','elif app_id == "firefox-esr":').replace('"/usr/lib/chromium/chromium"', '"/usr/lib/firefox-esr/firefox-esr"')
    compile(updated,str(path),'exec')
    if '/usr/bin/chromium' in updated:
        raise SystemExit('unknown legacy Chromium path')
    with tempfile.NamedTemporaryFile('w',dir=path.parent,delete=False) as temp:
        temp.write(updated)
        temp.flush()
        os.fchmod(temp.fileno(), stat.S_IMODE(path.stat().st_mode))
        os.fsync(temp.fileno())
    os.replace(temp.name,path)
    print('Agent Hub browser now points at Firefox ESR')
PY
fi

# A local unit may have its own environment and launch command. Only migrate
# the desktop link and its lifecycle, and do it under the owning user.
runuser -u "$account" -- env XDG_RUNTIME_DIR="/run/user/$(id -u "$account")" bash -se -- "$mode" <<'USER'
set -euo pipefail
mode=$1
if [ "$mode" = apply ]; then
    test -f /usr/lib/systemd/user/buntos-desktop-ready.target
    if [ -e /etc/buntos/comp.toml ] && ! grep -Fq buntos-desktop-ready.target /etc/buntos/comp.toml; then
        echo 'Custom compositor configuration has no desktop target' >&2
        exit 1
    fi
fi
[ -d "$HOME/.config/systemd/user" ] || exit 0
cd "$HOME/.config/systemd/user"
dropin_text=$'[Unit]\nPartOf=buntos-desktop-ready.target\n\n[Install]\nWantedBy=\nWantedBy=buntos-desktop-ready.target'

for unit in tb-snip-pin.service bunt-cross-screen-hud.service; do
    test -f "$unit" || continue
    legacy="default.target.wants/$unit"
    target="buntos-desktop-ready.target.wants/$unit"
    if [ ! -L "$legacy" ] && [ ! -L "$target" ]; then continue; fi
    if [[ -L "$legacy" && $(realpath "$legacy") != "$PWD/$unit" ]]; then
        echo "$unit has a custom startup link; leaving it alone" >&2
        continue
    fi
    dropin="$unit.d/90-buntos-session.conf"
    if [[ -e "$dropin" || -L "$dropin" ]]; then
        test ! -L "$dropin" && test -f "$dropin" && test "$(cat "$dropin")" = "$dropin_text" || {
            echo "Refusing to replace custom $dropin" >&2
            exit 1
        }
    fi
    if [ "$mode" = --restore-startup ]; then
        [[ -f "$dropin" && -L "$target" ]] || continue
        test "$(realpath "$target")" = "$PWD/$unit"
        mkdir -p default.target.wants
        if [ ! -L "$legacy" ]; then ln -s "$PWD/$unit" "$legacy"; fi
        rm -- "$target" "$dropin"
        echo "$unit restored to default.target"
        continue
    fi
    if [ ! -L "$legacy" ]; then continue; fi
    mkdir -p "$unit.d" buntos-desktop-ready.target.wants
    tmp=$(mktemp "$unit.d/.session.XXXXXX")
    printf '%s\n' "$dropin_text" > "$tmp"
    mv -fT "$tmp" "$dropin"
    if [ ! -e "$target" ]; then ln -s "../$unit" "$target"; fi
    test "$(realpath "$target")" = "$PWD/$unit"
    rm -- "$legacy"
    echo "$unit follows buntos-desktop-ready.target"
done
systemctl --user daemon-reload
USER

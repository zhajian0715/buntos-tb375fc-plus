#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Update optional tools found only on an installed workstation.
set -euo pipefail
account=${1:?usage: align-workstation.sh USER}
[[ "$account" =~ ^[a-z_][a-z0-9_-]*$ && $(id -u) = 0 ]]
test "$(findmnt -n -o FSROOT /)" = /buntos-full
systemctl is-active --quiet buntos-usb-sshd.service
systemctl is-active --quiet tailscaled.service
backup=$(mktemp -d /var/backups/tb375fc-workstation.XXXXXXXX)
chmod 0700 "$backup"
echo "Workstation backup: $backup"
hub=/usr/local/bin/tb-agent-hub
if [[ -f "$hub" && ! -L "$hub" && -x /usr/bin/firefox-esr ]]; then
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
runuser -u "$account" -- env XDG_RUNTIME_DIR="/run/user/$(id -u "$account")" bash -se <<'USER'
set -euo pipefail
cd "$HOME/.config/systemd/user"
for unit in tb-snip-pin.service bunt-cross-screen-hud.service; do
    test -f "$unit" || continue
    legacy="default.target.wants/$unit"
    target="buntos-desktop-ready.target.wants/$unit"
    if [ ! -L "$legacy" ] && [ ! -L "$target" ]; then continue; fi
    if [[ -L "$legacy" && $(realpath "$legacy") != "$PWD/$unit" ]]; then
        echo "$unit has a custom startup link; leaving it alone" >&2
        continue
    fi
    mkdir -p "$unit.d" buntos-desktop-ready.target.wants
    tmp=$(mktemp "$unit.d/.session.XXXXXX")
    printf '[Unit]\nPartOf=buntos-desktop-ready.target\n\n[Install]\nWantedBy=\nWantedBy=buntos-desktop-ready.target\n' > "$tmp"
    mv -fT "$tmp" "$unit.d/90-buntos-session.conf"
    if [ ! -e "$target" ]; then ln -s "../$unit" "$target"; fi
    test "$(realpath "$target")" = "$PWD/$unit"
    if [ -L "$legacy" ]; then rm -- "$legacy"; fi
    echo "$unit follows buntos-desktop-ready.target"
done
systemctl --user daemon-reload
USER

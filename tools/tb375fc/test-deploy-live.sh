#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

# Run on an aarch64 Linux test machine with bubblewrap, as root.
if [ "${1:-}" != --fixture ]; then
  repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
  [ "$(uname -m)" = aarch64 ] && [ "$(id -u)" = 0 ] || {
    echo 'Run this test as root on a disposable aarch64 Linux test machine.' >&2
    exit 1
  }
  exec bwrap --unshare-net --unshare-pid --unshare-ipc --unshare-uts --die-with-parent --ro-bind / / \
    --cap-add CAP_SETUID --cap-add CAP_SETGID --cap-add CAP_CHOWN --cap-add CAP_DAC_OVERRIDE \
    --overlay-src /usr --tmp-overlay /usr --overlay-src /etc --tmp-overlay /etc \
    --tmpfs /root --tmpfs /tmp --tmpfs /var/backups --tmpfs /run --tmpfs /sys \
    --proc /proc --dev /dev --ro-bind "$repo" /tmp/repo --chdir /tmp/repo \
    --setenv BUNTOS_DEPLOY_FIXTURE 1 \
    -- bash /tmp/repo/tools/tb375fc/test-deploy-live.sh --fixture
fi

[ "${BUNTOS_DEPLOY_FIXTURE:-}" = 1 ]
trap 'test ! -f /tmp/log || cat /tmp/log >&2' ERR
mkdir -p /tmp/mock /tmp/release /run/lock /root/.config/foot /usr/local/sbin /usr/local/bin /usr/libexec/buntos
printf 'int main(void) { return 0; }\nchar payload[1048576] = {1};\n' | cc -x c -o /tmp/release/bunt-comp -
for app in bunt-shell bunt-settings buntd-agent; do
  cp /tmp/release/bunt-comp "/tmp/release/$app"
done
for app in bunt-shell bunt-settings; do
  printf 'stock %s\n' "$app" > "/usr/bin/$app"
  chmod 0755 "/usr/bin/$app"
  label="${app#bunt-}"
  sha="$(sha256sum "/usr/bin/$app" | cut -d ' ' -f 1)"
  cat > "/usr/local/bin/$app" <<EOF
#!/bin/sh
# Revert to the packaged ${label} on a system update.
if [ -x /usr/local/libexec/tb375fc/$app ] && /usr/bin/sha256sum --status -c - <<'VERIFY'
$sha  /usr/bin/$app
VERIFY
then
    exec /usr/local/libexec/tb375fc/$app "\$@"
fi
exec /usr/bin/$app "\$@"
EOF
  chmod 0755 "/usr/local/bin/$app"
done
printf 'stock guard\n' > /usr/libexec/buntos/charge-guard
printf 'stock host watch\n' > /usr/libexec/buntos/usb-host-watch
printf 'local fallback\n' > /usr/local/sbin/tb-usb-net-fallback
printf 'stock factory\n' > /usr/sbin/buntos-factory
chmod 0755 /usr/libexec/buntos/{charge-guard,usb-host-watch} /usr/local/sbin/tb-usb-net-fallback /usr/sbin/buntos-factory
printf 'custom foot\n' > /root/.config/foot/foot.ini
printf 'custom tmux\n' > /root/.tmux.conf

cat > /tmp/mock/ssh <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
while [ "$1" = -o ]; do shift 2; done
[ "$1" = root@fixture ]
exec bash -c "$2"
EOF
cat > /tmp/mock/systemctl <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> /tmp/systemctl.log
case "$*" in
  *show-environment) echo 'PATH=/usr/local/bin:/usr/bin:/bin' ;;
  *'is-active buntd-agent.service') echo inactive; exit 3 ;;
  *'is-active buntd-agent.socket') echo active ;;
  *'is-active '*) exit 3 ;;
  *'show -p ExecStart --value buntd-agent.service')
    echo '{ path=/usr/bin/buntd-agent ; argv[]=/usr/bin/buntd-agent ; }' ;;
  'show --property=FragmentPath --value '*) echo "/etc/systemd/system/${@: -1}" ;;
  'show --property=Wants --value multi-user.target') echo 'buntos-wifi-boot-kick.service buntos-slot-keep.service' ;;
  'show --property=After --value multi-user.target')
    if [ -e /tmp/gate-fail ]; then echo 'buntos-wifi-boot-kick.service'; fi ;;
  'show --property=After --value buntos-slot-keep.service') echo 'multi-user.target buntos-wifi-boot-kick.service' ;;
  *'list-dependencies --all buntos-charging.target') printf '%s\n' buntos-charging.target '  buntos-slot-keep.service' ;;
  'show --property=ExecStart --value buntos-wifi-boot-kick.service') echo '{ path=/usr/libexec/buntos/wifi-boot-kick ; argv[]=/usr/libexec/buntos/wifi-boot-kick ; }' ;;
  'show --property=ExecStart --value buntos-slot-keep.service') echo '{ path=/usr/libexec/buntos/slot-keep ; argv[]=/usr/libexec/buntos/slot-keep ; }' ;;
  'show --property=ExecStart --value buntos-charge.service') echo '{ path=/usr/libexec/buntos/charge-guard ; argv[]=/usr/libexec/buntos/charge-guard ; }' ;;
  'show --property=ExecStart --value tb-usb-net-fallback.service') echo '{ path=/usr/local/sbin/tb-usb-net-fallback ; argv[]=/usr/local/sbin/tb-usb-net-fallback ; }' ;;
  'is-enabled --quiet buntos-irq-balance.service'|'is-enabled --quiet buntos-root-compression.service')
    test -L "/etc/systemd/system/multi-user.target.wants/${@: -1}" ;;
  'enable buntos-irq-balance.service'|'enable buntos-root-compression.service')
    mkdir -p /etc/systemd/system/multi-user.target.wants
    ln -s "/etc/systemd/system/${@: -1}" /etc/systemd/system/multi-user.target.wants/ ;;
  'is-enabled --quiet buntos-greeter-brightness.service')
    test -L /etc/systemd/system/multi-user.target.wants/buntos-greeter-brightness.service ;;
  'enable buntos-greeter-brightness.service')
    mkdir -p /etc/systemd/system/multi-user.target.wants
    ln -s /etc/systemd/system/buntos-greeter-brightness.service /etc/systemd/system/multi-user.target.wants/ ;;
  daemon-reload) test ! -e /tmp/reload-fail ;;
  *daemon-reload) : ;;
  *) echo "unexpected systemctl call: $*" >&2; exit 1 ;;
esac
EOF
cat > /tmp/mock/sysctl <<'EOF'
#!/usr/bin/env bash
if [ "$1" = -n ]; then echo 0; fi
EOF
chmod 0755 /tmp/mock/*
export PATH="/tmp/mock:$PATH"

deploy=(bash tools/tb375fc/deploy-live.sh --host root@fixture --user root)
options=(--allow-dirty --release-dir /tmp/release --no-reload-shell --usb-net-fallback)
backup=/var/backups/tb375fc-deploy
refresh=/etc/firefox-esr/buntos-refresh.js
mesa=/etc/profile.d/91-buntos-webkit-mesa.sh
generator=/usr/lib/systemd/user-environment-generators/91-buntos-webkit-mesa
mkdir -p /etc/firefox-esr
printf 'pref("layout.frame_rate", 144);\n' > "$refresh"
wifi_unit=/etc/systemd/system/buntos-wifi-boot-kick.service
guard=/usr/libexec/buntos/charge-guard
host_watch=/usr/libexec/buntos/usb-host-watch
fallback=/usr/local/sbin/tb-usb-net-fallback
factory=/usr/sbin/buntos-factory
workstation=/usr/sbin/buntos-usb-workstation
irq_link=/etc/systemd/system/multi-user.target.wants/buntos-irq-balance.service
greeter_link=/etc/systemd/system/multi-user.target.wants/buntos-greeter-brightness.service

"${deploy[@]}" "${options[@]}" --dry-run > /tmp/log
grep -F '[DRY-RUN]' /tmp/log
[ ! -e "$backup" ]
[ ! -e "$wifi_unit" ]

touch /tmp/gate-fail
if "${deploy[@]}" "${options[@]}" > /tmp/log 2>&1; then
  echo 'The deployment succeeded despite failed boot ordering.' >&2
  exit 1
fi
grep -F 'succeeded cleanly' /tmp/log
[ ! -e "$wifi_unit" ]
[ ! -e "$backup/current" ]
grep -Fx 'stock guard' "$guard"
grep -Fx 'stock host watch' "$host_watch"
grep -Fx 'local fallback' "$fallback"
grep -Fx 'stock factory' "$factory"
[ ! -e "$workstation" ]
rm /tmp/gate-fail

"${deploy[@]}" "${options[@]}" > /tmp/log
grep -F 'verified normal and charge-only systemd boot ordering' /tmp/log
[ -f "$backup/current" ]
[ -f "$wifi_unit" ]
[ -L "$greeter_link" ]
[ -L "$irq_link" ]
[ -x /usr/libexec/buntos/irq-balance ]
grep -Fq 'pref("layout.frame_rate", -1);' "$refresh"
[ -r "$mesa" ] && [ -x "$generator" ]
! grep -q 'WEBKIT_DISABLE_DMABUF_RENDERER=' /usr/local/bin/tb-app-launch
cmp -s tools/tb375fc/tb-usb-net-fallback "$fallback"
cmp -s bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/usb-host-watch "$host_watch"
cmp -s bsp/lenovo-tb375fc/mkosi.extra/usr/sbin/buntos-factory "$factory"
cmp -s bsp/lenovo-tb375fc/mkosi.extra/usr/sbin/buntos-usb-workstation "$workstation"

printf 'newer local customization\n' >> "$fallback"
if "${deploy[@]}" --rollback-latest > /tmp/log 2>&1; then
  echo 'Rollback discarded a newer local customization.' >&2
  exit 1
fi
grep -F 'rollback refused' /tmp/log
[ -f "$backup/current" ]
[ -f "$wifi_unit" ]
cp tools/tb375fc/tb-usb-net-fallback "$fallback"
printf 'foot edited after deploy\n' > /root/.config/foot/foot.ini

touch /tmp/reload-fail
if "${deploy[@]}" --rollback-latest > /tmp/log 2>&1; then
  echo 'Rollback succeeded despite the failed systemd reload.' >&2
  exit 1
fi
grep -F 'INCOMPLETE ROLLBACK' /tmp/log
[ -f "$backup/current" ]
rm /tmp/reload-fail

"${deploy[@]}" --rollback-latest > /tmp/log
grep -F 'Restored system files' /tmp/log
[ ! -e "$backup/current" ]
[ ! -e "$wifi_unit" ]
[ ! -L "$greeter_link" ]
[ ! -L "$irq_link" ]
grep -Fx 'stock guard' "$guard"
grep -Fx 'stock host watch' "$host_watch"
grep -Fx 'local fallback' "$fallback"
grep -Fx 'stock factory' "$factory"
[ ! -e "$workstation" ]
grep -Fx 'foot edited after deploy' /root/.config/foot/foot.ini
if grep -E '^(start|restart|stop) (buntos-wifi|buntos-slot|buntos-charge|NetworkManager|.*usb)' /tmp/systemctl.log; then
  exit 1
fi

grep -Fx 'pref("layout.frame_rate", 144);' "$refresh"
[ ! -e "$mesa" ] && [ ! -e "$generator" ]

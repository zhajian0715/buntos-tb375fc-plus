#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
source "$here/tb-usb-net-fallback"

fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
TAILSCALED_PAUSED="$fixture/tailscaled-paused"

wifi=0
socks=0
child_alive=0
tailscale_active=1
start_fail=0
stop_fail=0
starts=0
stops=0
route_removals=0

wifi_has_default_route() { (( wifi )); }
mac_socks_reachable() { (( socks )); }
wait() { :; }
kill() {
  case "$1 $2" in
    '-0 test-child') (( child_alive )) ;;
    '-TERM test-child') child_alive=0 ;;
    *) return 2 ;;
  esac
}
ip() {
  case "$*" in
    '-4 route del 100.64.0.0/10 dev tb-usb-tun'|'-4 route del default dev tb-usb-tun metric 900')
      route_removals=$((route_removals + 1)) ;;
    *) return 2 ;;
  esac
}
systemctl() {
  case "$*" in
    'is-active --quiet tailscaled.service') (( tailscale_active )) ;;
    'stop tailscaled.service')
      stops=$((stops + 1))
      (( ! stop_fail )) || return 1
      tailscale_active=0 ;;
    'start tailscaled.service')
      starts=$((starts + 1))
      (( ! start_fail )) || return 1
      tailscale_active=1 ;;
    *) return 2 ;;
  esac
}

prepare_tunnel() {
  pause_tailscaled
  [[ -f "$TAILSCALED_PAUSED" && "$tailscale_active" = 0 ]]
  child_pid=test-child
  child_alive=1
}

for scenario in wifi-first usb-unplugged child-exited; do
  (
    prepare_tunnel
    case "$scenario" in
      usb-unplugged|child-exited)
        if [[ "$scenario" == child-exited ]]; then child_alive=0; fi
        reconcile
        [[ -z "$child_pid" && -f "$TAILSCALED_PAUSED" && "$starts" = 0 ]]
        ;;
    esac
    wifi=1
    reconcile
    reconcile
    [[ -z "$child_pid" && ! -e "$TAILSCALED_PAUSED" && "$tailscale_active" = 1 &&
       "$starts" = 1 && "$stops" = 1 && "$route_removals" -ge 2 ]]
  )
  # Each subshell shares the fixture file but leaves it restored and absent.
  printf 'PASS: %s restores the service and scoped routes exactly as intended\n' "$scenario"
done

(
  tailscale_active=0
  : >"$TAILSCALED_PAUSED"
  wifi=1
  start_fail=1
  reconcile
  [[ -f "$TAILSCALED_PAUSED" && "$starts" = 1 && "$tailscale_active" = 0 ]]
  start_fail=0
  reconcile
  [[ ! -e "$TAILSCALED_PAUSED" && "$starts" = 2 && "$tailscale_active" = 1 ]]
)
echo 'PASS: a supervisor restart and a failed start do not lose ownership'

(
  tailscale_active=0
  pause_tailscaled
  wifi=1
  reconcile
  [[ ! -e "$TAILSCALED_PAUSED" && "$starts" = 0 && "$stops" = 0 ]]
)
echo 'PASS: an already inactive service is left inactive'

(
  stop_fail=1
  if pause_tailscaled; then exit 1; fi
  [[ "$tailscale_active" = 1 && ! -e "$TAILSCALED_PAUSED" ]]
)
echo 'PASS: a failed pause does not leave a stale marker'

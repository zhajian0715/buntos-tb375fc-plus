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
usb=1
socks=0
probes=0
child_alive=0
tailscale_active=1
start_fail=0
stop_fail=0
starts=0
stops=0
route_removals=0

wifi_has_default_route() { (( wifi )); }
usb_ready() { (( usb )); }
mac_socks_reachable() { probes=$((probes + 1)); (( socks )); }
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

for scenario in wifi-first usb-unplugged child-exited socks-stopped; do
  (
    prepare_tunnel
    socks=1
    case "$scenario" in
      wifi-first) wifi=1 ;;
      usb-unplugged) usb=0 ;;
      child-exited) child_alive=0 ;;
      socks-stopped) socks=0 ;;
    esac
    reconcile
    [[ -z "$child_pid" && ! -e "$TAILSCALED_PAUSED" && "$starts" = 1 ]]
    case "$scenario" in
      wifi-first|usb-unplugged) [[ "$retry_after" = 0 && "$probes" = 0 ]] ;;
      child-exited) [[ "$retry_after" = "$retry_seconds" && "$probes" = 0 ]] ;;
      socks-stopped) [[ "$retry_after" = "$retry_seconds" && "$probes" = 1 ]] ;;
    esac
    wifi=1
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
  usb=0
  start_fail=1
  reconcile
  [[ -f "$TAILSCALED_PAUSED" && "$starts" = 1 && "$tailscale_active" = 0 && "$retry_after" = "$retry_seconds" ]]
  start_fail=0
  reconcile
  [[ ! -e "$TAILSCALED_PAUSED" && "$starts" = 2 && "$tailscale_active" = 1 && "$retry_after" = 0 ]]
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

(
  start_tunnel() { return 1; }
  reconcile
  [[ "$retry_after" = "$retry_seconds" && "$probes" = 1 ]]
  socks=1
  reconcile
  [[ "$retry_after" = "$retry_seconds" && "$probes" = 2 ]]
  prepare_tunnel
  reconcile
  [[ "$retry_after" = "$health_seconds" && "$probes" = 3 && "$starts" = 0 ]]
  usb=0
  reconcile
  [[ "$retry_after" = 0 && "$probes" = 3 && "$starts" = 1 ]]
)
echo 'PASS: USB-only gateway loss, failed startup and active tunnel schedule the appropriate checks'

(
  unset -f wait kill
  mkfifo "$fixture/events"
  exec {event_fd}<>"$fixture/events"
  printf '%s\n' 'default dev tb-usb-tun' '2: tailscale0: <UP>' \
    'Deleted default via 192.168.0.1 dev wlan0' 'marker' >&"$event_fd"
  wait_for_change
  read -r -u "$event_fd" -t 1 line && [[ "$line" = marker ]] || exit 1

  retry_after=10
  sleep 0.2 &
  child_pid=$!
  before=$SECONDS
  wait_for_change
  [[ -z "$reader_pid" && $((SECONDS - before)) -lt 3 ]]
  if kill -0 "$child_pid" 2>/dev/null; then exit 1; fi
  child_pid=""

  retry_after=1
  wait_for_change
  exec {event_fd}<&-
  exec {event_fd}</dev/null
  if wait_for_change; then exit 1; fi
)
echo 'PASS: unrelated events are ignored, child exit wakes the supervisor, timeout retries and EOF fails'

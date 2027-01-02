#!/bin/bash
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
# Run on the ARM64 Linux build host with GTK4 headers and a built qemu-aarch64 image.
# Pass an existing output directory for screenshots and the guest journal.
set -euo pipefail

suite=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$suite/../../.." && pwd)
evidence=$(realpath "${1:?Usage: verify.sh OUTPUT_DIRECTORY}")
[[ -d "$evidence" ]]
board="qemu-aarch64"
image_dir="${BUNTOS_IMAGE_DIR:-${BUNTOS_BUILD_DIR:-$HOME/buntos-build}/$board}"
exec 9>"$image_dir.lock"
flock -s 9
user="buntos"
password="buntos"
account="$user:buntOS:$password"
work=$(mktemp -d /tmp/verify-ux.XXXXXX)
log="$work/console.log"
mkfifo "$work/console.in"
deadline=$((SECONDS + 600))
started=$SECONDS

elapsed() {
    echo "$((SECONDS - started))s"
}

cleanup() {
    exec 3>&- 2>/dev/null || true
    if [[ -n "${vm_pid:-}" ]] && kill -0 "$vm_pid" 2>/dev/null; then
        kill "$vm_pid" 2>/dev/null || true
        sleep 1
        kill -9 "$vm_pid" 2>/dev/null || true
    fi
    wait "${vm_pid:-0}" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

console() {
    sed -E "s/\x1b\[[0-9;?]*[A-Za-z]//g; s/\r//g" "$log"
}

wait_for() {
    until (($(console | grep -a -c -E "$1") > 0)); do
        if ! kill -0 "$vm_pid" 2>/dev/null || ((SECONDS >= deadline)); then
            return 1
        fi
        sleep 0.2
    done
}

fail() {
    echo "FAIL: $1" >&2
    if [[ -S "$work/qmp.sock" ]]; then
        timeout 20 python3 -I "$repo/tools/image/qmp.py" "$work/qmp.sock" "screen:$evidence/vm-fail.png" >/dev/null 2>&1 || true
    fi
    console | tail -60 >&2
    exit 1
}

qmp() {
    python3 -I "$repo/tools/image/qmp.py" "$work/qmp.sock" "$@"
}

pushes=0
push_file() {
    local src="$1" dst="$2" want n chunk
    want=$(sha256sum "$src" | cut -c1-16)
    pushes=$((pushes + 1))
    n=0
    echo "rm -f $dst.b64" >&3
    while IFS= read -r chunk; do
        n=$((n + 1))
        echo "echo $chunk >>$dst.b64; echo PUSH${pushes}_\$((0 + $n))" >&3
        wait_for "^PUSH${pushes}_$n\$" || fail "push chunk $n failed for $dst"
    done < <(base64 -w 1000 "$src")
    echo "base64 -d $dst.b64 >$dst; rm -f $dst.b64; echo PUSHED${pushes}_\$(sha256sum <$dst | cut -c1-16)" >&3
    wait_for "^PUSHED${pushes}_$want\$" || fail "push checksum failed for $dst"
}

cmd_seq=0
EVAL_OUT=""
guest_eval() {
    cmd_seq=$((cmd_seq + 1))
    local tag="G${cmd_seq}"
    echo "{ $1; } 2>&1 | tail -n 1 > /tmp/.gout; echo \"${tag}=\$(cat /tmp/.gout)\"" >&3
    wait_for "^${tag}=" || fail "guest_eval timed out: $1"
    EVAL_OUT="$(console | grep -a "^${tag}=" | tail -1 | sed "s/^${tag}=//")"
}

wait_state() {
    local label="$1" expr="$2" timeout_s="${3:-6}"
    local end_t=$((SECONDS + timeout_s))
    local last=""
    while true; do
        guest_eval "cat /tmp/ux_state.json"
        last="$EVAL_OUT"
        if python3 - "$last" "$expr" << "PYEOF"
import json, sys
s = json.loads(sys.argv[1])
raise SystemExit(0 if eval(sys.argv[2], {"s": s}) else 1)
PYEOF
        then
            echo "PASS [$label]: $last"
            return 0
        fi
        if ((SECONDS >= end_t)); then
            echo "TIMEOUT [$label]: expr=($expr) last_state=$last" >&2
            guest_eval "journalctl -b -n 40 --no-pager | tr \"\\n\" \"|\""
            echo "GUEST JOURNAL TAIL: $EVAL_OUT" >&2
            fail "wait_state timed out on $label"
        fi
        sleep 0.2
    done
}

get_mode() {
    local want="$1" tries="${2:-30}"
    guest_eval "for i in \$(seq $tries); do m=\$(sudo -u $user XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus busctl --user call org.buntos.Compositor /org/buntos/Compositor org.buntos.Compositor1 GetInputMode | sed -E \"s/^s \\\"(.*)\\\"$/\\1/\"); [ \"\$m\" = \"$want\" ] && break; sleep 0.3; done; echo \"\$m\""
}

cc -Os -s -Wall -Wextra "$suite/gtk4-probe.c" -o "$work/gtk4-probe" $(pkg-config --cflags --libs gtk4)
cc -std=c11 -Os -s -Wall -Wextra "$suite/pen-fixture.c" -o "$work/pen-fixture"
gzip -n -9 "$work/gtk4-probe" "$work/pen-fixture"

echo "=== Booting qemu-aarch64 VM (smp=4, touch before tablet) ==="
BUNTOS_IMAGE_DIR="$image_dir" "$repo/tools/image/build.sh" "$board" vm -- -S \
    -smp 4 \
    -qmp "unix:$work/qmp.sock,server=on,wait=off" \
    -device virtio-gpu-pci \
    -device pcie-root-port,id=e2e-keyboard-port,chassis=11,slot=11 \
    -device virtio-keyboard-pci,id=e2e-keyboard,bus=e2e-keyboard-port \
    -device pcie-root-port,id=e2e-touch-port,chassis=13,slot=13 \
    -device virtio-multitouch-pci,id=e2e-touch,bus=e2e-touch-port \
    -device pcie-root-port,id=e2e-tablet-port,chassis=12,slot=12 \
    -device virtio-tablet-pci,id=e2e-tablet,bus=e2e-tablet-port \
    -smbios "type=11,value=io.systemd.credential:buntos.account=$account" \
    <"$work/console.in" >"$log" 2>&1 &
vm_pid=$!
exec 3>"$work/console.in"

qmp "overlay:$work/disk.qcow2" cont || fail "overlay/cont failed"
wait_for "automatic login" || fail "serial autologin timeout"
sleep 3
echo "echo E2E_SHELL_\$((6*7))" >&3
wait_for "^E2E_SHELL_42$" || fail "serial shell prompt not ready"
echo "Serial login ready at $(elapsed)"

guest_eval "for i in \$(seq 120); do journalctl -b -q -t bunt-greeter --no-pager 2>/dev/null | grep -q \"bunt-greeter: ready (login)\" && echo READY && break; sleep 1; done"
[[ "$EVAL_OUT" == "READY" ]] || fail "bunt-greeter did not become ready ($EVAL_OUT)"
echo "Greeter ready at $(elapsed)"

for attempt in 1 2 3; do
    qmp keys:esc sleep:0.5 "type:$password" sleep:0.5 keys:ret
    guest_eval "for i in \$(seq 40); do pgrep -u $user -x bunt-shell >/dev/null && break; sleep 1; done; pgrep -c -u $user -x bunt-shell"
    if [[ "$EVAL_OUT" =~ ^[1-9][0-9]*$ ]]; then
        break
    fi
    ((attempt < 3)) || fail "could not log in to bunt-shell ($EVAL_OUT)"
done
guest_eval "for i in \$(seq 45); do p=\$(sudo -u $user XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus systemctl --user is-active xdg-desktop-portal.service 2>/dev/null || true); s=0; test -S /run/user/1000/bunt-cross-screen.sock && s=1; f=0; journalctl -b --no-pager 2>/dev/null | grep -q \"buntos-faced: no camera\" && f=1; m=0; journalctl -b --no-pager 2>/dev/null | grep -q \"Wayland native input method\" && m=1; if [ \"\$p\" = \"active\" ] && [ \"\$s\" = 1 ] && [ \"\$f\" = 1 ] && [ \"\$m\" = 1 ]; then echo SETTLED; break; fi; if [ \"\$i\" = 45 ]; then echo \"UNSETTLED:p=\$p,s=\$s,f=\$f,m=\$m\"; fi; sleep 1; done"
echo "Session settle check at $(elapsed): $EVAL_OUT"
[[ "$EVAL_OUT" == "SETTLED" ]] || fail "Desktop services failed to settle"
sleep 2
echo "Desktop session ready at $(elapsed)"

echo "=== Pushing probes ==="
push_file "$work/gtk4-probe.gz" /tmp/gtk4_ux_probe.gz
push_file "$suite/cross-screen-probe.py" /tmp/cross_screen_probe.py
push_file "$work/pen-fixture.gz" /tmp/pen-fixture.gz

guest_eval "gunzip -f /tmp/gtk4_ux_probe.gz && chmod 0755 /tmp/gtk4_ux_probe && rm -f /tmp/ux_coords.json /tmp/ux_state.json; setsid sudo -u $user env XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus WAYLAND_DISPLAY=wayland-1 GSK_RENDERER=cairo /tmp/gtk4_ux_probe >/tmp/probe.log 2>&1 </dev/null & echo LAUNCHED"
guest_eval "for i in \$(seq 120); do test -s /tmp/ux_coords.json && echo OK && break; if [ \"\$i\" -ge 20 ] && ! pgrep -u $user -x gtk4_ux_probe >/dev/null; then echo PROBE_EXITED; break; fi; sleep 0.5; done"
if [[ "$EVAL_OUT" != "OK" ]]; then
    echo "Probe readiness: ${EVAL_OUT:-waiting for the first allocation}" >&2
    guest_eval "{ ps -u $user -o pid,stat,wchan:22,args | grep -E 'gtk4_ux_probe|bunt-(shell|comp)'; ls -l /run/user/1000/wayland-*; tail -n 18 /tmp/probe.log; } | tr \"\\n\" \"|\""
    echo "Probe diagnostics: $EVAL_OUT" >&2
    fail "GTK4 probe did not map"
fi
sleep 1.5

guest_eval "cat /tmp/ux_coords.json"
coords="$EVAL_OUT"
echo "COORDS: $coords"
eval "$(python3 - "$coords" << "PYEOF"
import json, sys
c = json.loads(sys.argv[1])
print(f"WIN_W={int(c['win_w'])}; WIN_H={int(c['win_h'])}")
for name in ("entry", "hover_btn", "menu_btn", "scale", "hscroll", "cb1", "cb2", "cb3", "blank"):
    d = c[name]
    for k in ("x", "y", "w", "h", "cx", "cy"):
        print(f"{name.upper()}_{k}={int(round(d[k]))}")
PYEOF
)"
SCALE_ty=$((SCALE_y + SCALE_h * 75 / 100))

echo "=== Scenario A: Hover never turns into click ==="
qmp "move:40,14" sleep:0.15 "move:180,14" sleep:0.15 "move:320,14" sleep:0.15 "move:420,14" sleep:0.15 \
    "move:$BLANK_cx,$BLANK_cy" sleep:0.2 \
    "move:$HOVER_BTN_cx,$HOVER_BTN_cy" sleep:0.25 \
    "move:$CB1_cx,$CB1_cy" sleep:0.15 \
    "move:$CB2_cx,$CB2_cy" sleep:0.15 \
    "move:$CB3_cx,$CB3_cy" sleep:0.15 \
    "move:$BLANK_cx,$BLANK_cy" sleep:0.2 \
    "move:$HOVER_BTN_cx,$HOVER_BTN_cy" sleep:0.25
wait_state "A1-cold-hover" "s[\"hovers\"] >= 1 and s[\"unintended_clicks\"] == 0 and s[\"cbs\"] == [False, False, False]" 6

echo "=== Scenario B: Post-click & Escape-closed popover -> hover, horizontal drag & checkboxes ==="
qmp "click:$CB1_cx,$CB1_cy"
wait_state "B0-entry-starts-unfocused" 's["entry_focus"] is False and s["cbs"][0] is True' 6
qmp "click:$CB1_cx,$CB1_cy"
wait_state "B0-checkbox-restored" 's["cbs"][0] is False' 6
qmp "click:$ENTRY_cx,$ENTRY_cy"
wait_state "B0a-entry-focus" "s[\"entry_focus\"] is True" 6

qmp "click:$MENU_BTN_cx,$MENU_BTN_cy"
wait_state "B0b-popover-open" "s[\"popover_open\"] is True" 6

qmp keys:esc
wait_state "B0c-popover-closed" "s[\"popover_open\"] is False" 6

guest_eval "cat /tmp/ux_state.json"
prev_hovers=$(python3 -c "import json,sys; print(json.loads(sys.argv[1])[\"hovers\"])" "$EVAL_OUT")
qmp "move:$HOVER_BTN_cx,$HOVER_BTN_cy"
wait_state "B0d-post-popup-hover" "s[\"hovers\"] > $prev_hovers and s[\"unintended_clicks\"] == 0" 6

qmp "drag:$((SCALE_x + SCALE_w * 11 / 100)),$SCALE_ty,$((SCALE_x + SCALE_w * 85 / 100)),$SCALE_ty"
wait_state "B1a-horiz-drag" "s[\"scale\"] >= 60.0 and s[\"win_h\"] >= 790" 6

qmp "click:$CB1_cx,$CB1_cy" "click:$CB2_cx,$CB2_cy" "click:$CB3_cx,$CB3_cy"
wait_state "B1b-all-cbs-checked" "s[\"cbs\"] == [True, True, True] and s[\"win_h\"] >= 790" 6

qmp "click:$CB1_cx,$CB1_cy"
wait_state "B2-cb1-unchecked" "s[\"cbs\"] == [False, True, True] and s[\"win_h\"] >= 790" 6
qmp "screen:$evidence/vm-verified.png"

echo "=== Scenario C1: Interleaved Touch <-> Mouse race ==="
cb1_toggles=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["cb1_toggles"])' "$EVAL_OUT")
qmp "touch:$CB1_cx,$CB1_cy" press sleep:0.06 release
wait_state "C1a-fast-click-cb1" \
    "s[\"cbs\"][0] is False and s[\"cb1_toggles\"] == $((cb1_toggles + 2)) and s[\"touch_up\"] > 0 and ((s[\"mouse_down\"] - s[\"touch_up\"]) & 0xffffffff) < 300" 6

qmp "tdrag:$((HSCROLL_cx + 140)),$HSCROLL_cy,$((HSCROLL_cx - 140)),$HSCROLL_cy,10"
wait_state "C1b-touch-hscroll" "s[\"hscroll\"] > 0.0" 6

qmp "touch:$CB1_cx,$CB1_cy"
wait_state "C1c-touch-cb1" "s[\"cbs\"][0] is True" 6
sleep 0.5
qmp press sleep:0.06 release
wait_state "C1c-stationary-post-300ms-click" \
    "s[\"cbs\"][0] is False and s[\"cb1_toggles\"] == $((cb1_toggles + 4)) and s[\"mouse_down\"] > 0 and 300 <= ((s[\"mouse_down\"] - s[\"touch_up\"]) & 0xffffffff) < 5000" 6

echo "=== Scenario C2: CrossScreen IPC ==="
qmp unplug:e2e-keyboard unplug:e2e-tablet
get_mode touch 40
[[ "$EVAL_OUT" == "touch" ]] || fail "Expected touch mode after unplugging keyboard/tablet, got: $EVAL_OUT"
echo "PASS [C2a-mode-touch]: $EVAL_OUT"

guest_eval "rm -f /tmp/cs_hold.json; setsid sudo -u $user python3 /tmp/cross_screen_probe.py enter_verify_hold /tmp/cs_hold.json 20 >/tmp/cs_hold.log 2>&1 </dev/null & echo STARTED"
guest_eval "for i in \$(seq 40); do test -s /tmp/cs_hold.json && cat /tmp/cs_hold.json && break; sleep 0.2; done"
echo "CS enter_verify_hold: $EVAL_OUT"
python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['enter']['ok'] and d['mode']=='pointer', d" "$EVAL_OUT"
echo "PASS [C2b-cs-mode-pointer]: $EVAL_OUT"

# Inject real touch while CrossScreen socket stays open -> TouchOverride must revert mode to touch!
qmp "touch:$BLANK_cx,$BLANK_cy"
get_mode touch 20
[[ "$EVAL_OUT" == "touch" ]] || fail "Expected touch mode after TouchOverride, got: $EVAL_OUT"
echo "PASS [C2c-touch-override-mode-touch]: $EVAL_OUT"
guest_eval "rm -f /tmp/cs_hold.json"
sleep 0.6

# Touch cb2 itself so pointer_follows_touch parks the cursor over cb2 (focus=None after 300ms)
qmp "touch:$CB2_cx,$CB2_cy"
wait_state "C2d-touch-cb2-off" "s[\"cbs\"][1] is False" 6
sleep 0.5
guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py set_active_click"
echo "CS set_active_click: $EVAL_OUT"
wait_state "C2d-cs-stationary-cb2" "s[\"cbs\"][1] is True" 6

sx_hi=$((SCALE_x + SCALE_w * 85 / 100))
sx_lo=$((SCALE_x + SCALE_w * 15 / 100))
guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py drag_horiz $sx_hi $SCALE_ty $sx_lo"
wait_state "C2e-cs-horiz-drag" "s[\"scale\"] <= 35.0" 6

# Tap hscroll itself so pointer_follows_touch parks the cursor over hscroll (focus=None after 300ms)
qmp "touch:$HSCROLL_cx,$HSCROLL_cy"
sleep 0.5
guest_eval "cat /tmp/ux_state.json"
before_hs=$(python3 -c "import json,sys; print(json.loads(sys.argv[1])[\"hscroll\"])" "$EVAL_OUT")
guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py set_active_hscroll 160"
echo "CS set_active_hscroll: $EVAL_OUT"
wait_state "C2e2-cs-post-touch-hscroll" "s[\"hscroll\"] > $before_hs" 6

guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py renew_and_revoke"
echo "CS renew_and_revoke: $EVAL_OUT"
python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['mode_on']=='pointer' and d['mode_off']=='touch' and d['renewed_seconds']>=2.25 and d['expired']=='lease_expired' and d['mode_after_expiry']=='touch', d" "$EVAL_OUT"
echo "PASS [C2f-cs-renew-revoke-expire]: $EVAL_OUT"

echo "=== Scenario C3: Pen wake-only contact and shared pen/mouse button ==="
guest_eval 'modprobe uinput && gunzip -f /tmp/pen-fixture.gz && chmod 0755 /tmp/pen-fixture && mkfifo /tmp/tablet-pen.in && { /tmp/pen-fixture <> /tmp/tablet-pen.in >/tmp/tablet-pen.log 2>&1 & } && echo STARTED'
[[ "$EVAL_OUT" == STARTED ]] || fail "Could not start the virtual pen"
guest_eval 'for i in $(seq 40); do node=$(sed -n "s/^DEVICE //p" /tmp/tablet-pen.log); if [ -n "$node" ] && udevadm info -q property -n "$node" | grep -qx ID_INPUT_TABLET=1; then echo TABLET; break; fi; sleep 0.2; done'
[[ "$EVAL_OUT" == TABLET ]] || fail "The virtual pen did not enumerate as a tablet"

pen() {
    local command="$1"
    guest_eval "timeout 3 bash -c 'printf \"%s\\n\" \"\$1\" > /tmp/tablet-pen.in' pen '$command' && echo SENT"
    [[ "$EVAL_OUT" == SENT ]] || fail "Virtual pen command failed: $command"
}

session_comp() {
    guest_eval "sudo -u $user XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus busctl --user call org.buntos.Compositor /org/buntos/Compositor org.buntos.Compositor1 $*"
}

cs_snapshot() {
    guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py snapshot"
}

pen_x=$((CB1_cx * 32767 / (WIN_W - 1)))
pen_y=$((CB1_cy * 32767 / (WIN_H - 1)))
guest_eval "cat /tmp/ux_state.json"
read -r pen_presses pen_releases <<< "$(python3 -c 'import json,sys; s=json.loads(sys.argv[1]); print(s["pointer_presses"], s["pointer_releases"])' "$EVAL_OUT")"
session_comp SetLockAfter u 4294967295
session_comp SetStayAwake b false
guest_eval 'journalctl -b -q -t bunt-comp --no-pager -o cat | grep -c "idle: waking" || true'
initial_wakes=$EVAL_OUT
session_comp SetIdle uu 8 0
guest_eval 'for i in $(seq 80); do if journalctl -b -q -t bunt-comp --no-pager -o cat | grep -q "idle: turning .* off"; then echo BLANKED; break; fi; sleep 0.2; done'
[[ "$EVAL_OUT" == BLANKED ]] || fail "Idle display did not blank"
session_comp GetLocked
[[ "$EVAL_OUT" == 'b false' ]] || fail "Pen wake test requires the regular test desktop to stay unlocked"
pen "in $pen_x $pen_y"
guest_eval 'journalctl -b -q -t bunt-comp --no-pager -o cat | grep -c "idle: waking" || true'
[[ "$EVAL_OUT" == "$initial_wakes" ]] || fail "Hover woke the display ahead of pen contact"
pen down
pen up
guest_eval "for i in \$(seq 40); do n=\$(journalctl -b -q -t bunt-comp --no-pager -o cat | grep -c 'idle: waking' || true); if [ \"\$n\" -gt $initial_wakes ]; then echo WOKE; break; fi; sleep 0.2; done"
[[ "$EVAL_OUT" == WOKE ]] || fail "Pen contact did not wake the display"
session_comp SetIdle uu 0 0
wait_state C3-wake-only "s[\"cbs\"][0] is False and s[\"pointer_presses\"] == $pen_presses and s[\"pointer_releases\"] == $pen_releases"
pen down
pen up
wait_state C3-next-pen-click "s[\"cbs\"][0] is True and s[\"pointer_presses\"] == $((pen_presses + 1)) and s[\"pointer_releases\"] == $((pen_releases + 1))"

qmp plug:virtio-tablet-pci,e2e-tablet,e2e-tablet-port sleep:1.2
pen down
wait_state C3-pen-hold "s[\"pointer_presses\"] == $((pen_presses + 2)) and s[\"pointer_releases\"] == $((pen_releases + 1))"
cs_snapshot
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["pointer_grabbed_by_local"]' "$EVAL_OUT"
guest_eval "sudo -u $user python3 /tmp/cross_screen_probe.py check_local_hold"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["reject_reason"] == "busy"' "$EVAL_OUT"
echo "PASS [C3-crossscreen-rejected-during-pen-hold]: $EVAL_OUT"
qmp press
pen up
cs_snapshot
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["pointer_grabbed_by_local"]' "$EVAL_OUT"
wait_state C3-mouse-holds-after-pen-up "s[\"cbs\"][0] is True and s[\"pointer_presses\"] == $((pen_presses + 2)) and s[\"pointer_releases\"] == $((pen_releases + 1))"
qmp release
wait_state C3-last-source-releases "s[\"cbs\"][0] is False and s[\"pointer_presses\"] == $((pen_presses + 2)) and s[\"pointer_releases\"] == $((pen_releases + 2))"
cs_snapshot
python3 -c 'import json,sys; assert not json.loads(sys.argv[1])["pointer_grabbed_by_local"]' "$EVAL_OUT"
for side in 1 2; do
    # The pen stays over CB1 while a real mouse moves away. A side button must
    # use its tablet position even though no new pen axis event preceded it.
    # A pen move does not update the virtual mouse's last absolute position.
    qmp "move:$((BLANK_cx - 25)),$BLANK_cy" sleep:0.15 "move:$BLANK_cx,$BLANK_cy" sleep:0.5
    cs_snapshot
    python3 -c 'import json,sys; s=json.loads(sys.argv[1]); x,y=map(int,sys.argv[2:]); assert abs(s["pointer_x"]-x) < 3 and abs(s["pointer_y"]-y) < 3,s' \
        "$EVAL_OUT" "$BLANK_cx" "$BLANK_cy"
    pen "side$side-down"
    wait_state "C3-side$side-button-code" \
        "s[\"pointer_presses\"] == $((pen_presses + 2 + side)) and s[\"pointer_button\"] == $((4 - side))"
    cs_snapshot
    python3 -c 'import json,sys; s=json.loads(sys.argv[1]); x,y=map(int,sys.argv[2:]); assert s["pointer_grabbed_by_local"] and abs(s["pointer_x"]-x) < 3 and abs(s["pointer_y"]-y) < 3,s' \
        "$EVAL_OUT" "$CB1_cx" "$CB1_cy"
    echo "PASS [C3-side$side-uses-pen-position]"
    pen "side$side-up"
    wait_state "C3-side$side-releases" "s[\"pointer_releases\"] == $((pen_releases + 2 + side))"
done
pen out
pen remove
session_comp SetLockAfter u 0
qmp unplug:e2e-tablet
get_mode touch
[[ "$EVAL_OUT" == touch ]] || fail "Could not restore touch mode after pen tests"

echo "=== Scenario D: Floating + Docked OSK, distant checkbox guard + adaptation files ==="
frame() {
    python3 -IB "$suite/osk-frame.py" "$repo/tools/image" "$work/qmp.sock" "$@"
}

wait_frame() {
    local action=$1 result end=$((SECONDS + 8))
    until result=$(frame "$action" "$work/without-osk.ppm" 2>&1); do
        if ((SECONDS >= end)); then
            fail "$result"
        fi
        sleep 0.25
    done
    echo "$result"
}

frame capture "$work/without-osk.ppm"
# Tap beside the text caret. Clicking empty padding in an already focused field can
# leave its text-input state unchanged under GTK.
entry_tap_x=$((ENTRY_x + 12))
qmp "touch:$entry_tap_x,$ENTRY_cy"
wait_state "D1a-floating-entry-focus" "s[\"entry_focus\"] is True and s[\"win_h\"] >= 790" 6
wait_frame floating
qmp "screen:$evidence/vm-osk-floating.png"

guest_eval "install -d -o $user -g $user /home/$user/.config/buntos && printf \"[keyboard]\nprototype = \\\"docked\\\"\n\" > /home/$user/.config/buntos/tablet-ux.toml.tmp && chown $user:$user /home/$user/.config/buntos/tablet-ux.toml.tmp && mv /home/$user/.config/buntos/tablet-ux.toml.tmp /home/$user/.config/buntos/tablet-ux.toml && echo RELOADED"
[[ "$EVAL_OUT" == "RELOADED" ]] || fail "Could not update the docked preset"
wait_state "D1b-docked-osk-open" "s[\"win_h\"] < 600 and s[\"entry_focus\"] is True" 8
wait_frame docked
qmp "screen:$evidence/vm-osk-docked.png"

# These points are inside the q and Hide keys on the 1280x800 VM at the default scale.
qmp "touch:60,510"
wait_state "D1b-docked-key-press" "s[\"entry_len\"] == 1 and s[\"win_h\"] < 600" 6
qmp "touch:1221,714"
wait_state "D1c-docked-osk-dismissed" "s[\"win_h\"] >= 790 and s[\"entry_focus\"] is True" 6
wait_frame hidden

qmp "touch:$CB3_cx,$CB3_cy"
wait_state "D1d-touch-cb3-no-osk" "s[\"cbs\"][2] is False and s[\"entry_focus\"] is True and s[\"win_h\"] >= 790" 6
qmp sleep:0.7 "screen:$evidence/vm-osk-dismissed.png"
frame hidden "$work/without-osk.ppm"

# The layer has been unmapped. Reopen it from the still-focused entry and use the
# toolbar's independent Hide control to verify a second map/unmap cycle.
qmp "touch:$entry_tap_x,$ENTRY_cy"
wait_state "D1e-docked-reopen" "s[\"win_h\"] < 600 and s[\"entry_focus\"] is True" 8
wait_frame docked
qmp "touch:1256,411"
wait_state "D1f-toolbar-dismissed" "s[\"win_h\"] >= 790 and s[\"entry_focus\"] is True" 6
wait_frame hidden
guest_eval "rm -f /home/$user/.config/buntos/tablet-ux.toml && echo CLEANED"

guest_eval "stat -c \"%a\" /usr/lib/environment.d/90-buntos-wayland.conf /etc/firefox-esr/buntos-touch.js /usr/share/buntos/gtk-4.0/buntos.css /usr/share/buntos/gtk-3.0/buntos.css | tr \"\\n\" \",\""
echo "ADAPT MODES: $EVAL_OUT"
[[ "$EVAL_OUT" == "644,644,644,644," ]] || fail "Unexpected adaptation file modes: $EVAL_OUT"
guest_eval "grep -q MOZ_ENABLE_WAYLAND=1 /usr/lib/environment.d/90-buntos-wayland.conf && grep -q MOZ_USE_XINPUT2=1 /usr/lib/environment.d/90-buntos-wayland.conf && grep -q ELECTRON_OZONE_PLATFORM_HINT=wayland /usr/lib/environment.d/90-buntos-wayland.conf && grep -q dom.w3c_touch_events.enabled /etc/firefox-esr/buntos-touch.js && grep -q apz.gtk.kinetic_scroll.enabled /etc/firefox-esr/buntos-touch.js && grep -q widget.wayland.fractional-scale.enabled /etc/firefox-esr/buntos-touch.js && grep -q \"checkbutton > check\" /usr/share/buntos/gtk-4.0/buntos.css && grep -q \"checkbutton check\" /usr/share/buntos/gtk-3.0/buntos.css && echo OK"
[[ "$EVAL_OUT" == "OK" ]] || fail "Adaptation file content check failed"
echo "PASS [D2-adaptation-files]: OK"


echo "=== Scenario D3: Bundled Firefox ESR on native Wayland ==="
push_file "$suite/firefox-probe.py" /tmp/firefox-probe.py
guest_eval "setsid sudo -u $user python3 /tmp/firefox-probe.py </dev/null >/tmp/firefox-probe.state 2>/tmp/firefox-probe.log & echo SERVER"
guest_eval "for i in \$(seq 40); do grep -qx LISTENING /tmp/firefox-probe.state && echo LISTENING && break; sleep 0.25; done"
if [[ "$EVAL_OUT" != LISTENING ]]; then
    guest_eval "tail -n 12 /tmp/firefox-probe.log | tr \"\\n\" \"|\""
    fail "Firefox fixture did not bind its loopback listener: $EVAL_OUT"
fi
guest_eval "profile=\$(mktemp -d /tmp/firefox-probe-profile.XXXXXX); chown $user:$user \$profile; setsid sudo -u $user env -u DISPLAY XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus WAYLAND_DISPLAY=wayland-1 GDK_BACKEND=wayland firefox-esr --no-remote --profile \$profile --kiosk http://127.0.0.1:18765/ </dev/null >/tmp/firefox-probe.browser.log 2>&1 & echo LAUNCHED"
guest_eval "for i in \$(seq 90); do grep -q 'width=1280 height=800' /tmp/firefox-probe.state && break; sleep 1; done; tail -1 /tmp/firefox-probe.state"
if [[ "$EVAL_OUT" != "touch=0 checked=0 x=0 width=1280 height=800" ]]; then
    echo "Firefox probe state: $EVAL_OUT" >&2
    guest_eval "{ ps -u $user -o pid,stat,wchan:20,args | grep -E 'firefox-esr|firefox-probe'; tail -n 12 /tmp/firefox-probe.browser.log /tmp/firefox-probe.log; } | tr \"\\n\" \"|\""
    fail "Firefox Wayland page not ready: $EVAL_OUT"
fi
qmp "touch:94,213"
guest_eval "for i in \$(seq 20); do grep -q 'checked=1' /tmp/firefox-probe.state && break; sleep 0.25; done; tail -1 /tmp/firefox-probe.state"
[[ "$EVAL_OUT" =~ ^touch=[1-9][0-9]*\ checked=1\ x=0\ width=1280\ height=800$ ]] || fail "Firefox touch checkbox: $EVAL_OUT"
echo "PASS [D3-firefox-touch-checkbox]: $EVAL_OUT"
qmp "tdrag:555,347,165,347,14"
guest_eval "for i in \$(seq 20); do grep -qE 'checked=1 x=[1-9]' /tmp/firefox-probe.state && break; sleep 0.25; done; tail -1 /tmp/firefox-probe.state"
[[ "$EVAL_OUT" =~ ^touch=[1-9][0-9]*\ checked=1\ x=[1-9][0-9]*\ width=1280\ height=800$ ]] || fail "Firefox touch horizontal scrolling: $EVAL_OUT"
echo "PASS [D3-firefox-touch-hscroll]: $EVAL_OUT"
qmp "screen:$evidence/vm-firefox-touch.png"

echo "=== Scenario E: System health audit ==="
# Normalize and keep warning/error entries for diagnosis even if an assertion fails.
guest_eval "journalctl -b -p warning --no-pager -o short-monotonic | base64 -w0"
printf '%s' "$EVAL_OUT" | base64 -d > "$evidence/guest-warnings.log"
guest_eval "units=\$(systemctl --failed --no-legend --plain) && printf '%s' \"\$units\" | grep -c . || true"
echo "Failed system units count: $EVAL_OUT"
if [[ "$EVAL_OUT" != "0" ]]; then
    guest_eval "systemctl --failed --no-legend --plain | tr \"\\n\" \";\""
    echo "Failed units: $EVAL_OUT" >&2
    fail "Guest has failed systemd units"
fi
guest_eval "units=\$(sudo -u $user XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus systemctl --user --failed --no-legend --plain) && printf '%s' \"\$units\" | grep -c . || true"
echo "Failed user units count: $EVAL_OUT"
[[ "$EVAL_OUT" == 0 ]] || fail "Guest has failed user units"
guest_eval "rule=/usr/share/polkit-1/rules.d/49-buntos-packagekit.rules; test \"\$(stat -c '%u:%g:%a' \"\$rule\")\" = 0:0:644 && runuser -u polkitd -- test -r \"\$rule\" && echo READABLE"
[[ "$EVAL_OUT" == READABLE ]] || fail "PackageKit authorization rule is missing or unreadable by polkitd"
echo "PASS [E-packagekit-rule-readable]"
health_failed=0
for pat in "marked world-inaccessible" "duplicate child name in GtkStack" "GtkWindow is not a layer surface" "Received an event for non-existent source" "Error loading script /usr/share/polkit-1/rules.d/49-buntos-packagekit.rules"; do
    guest_eval "journalctl -b --no-pager | grep -Fc \"$pat\" || true"
    echo "Journal count [$pat]: $EVAL_OUT"
    [[ "$EVAL_OUT" == "0" ]] || health_failed=1
done

[[ "$health_failed" == 0 ]] || fail "Guest has known journal warnings"
echo "=== ALL SCENARIOS A-E PASSED ==="
echo "systemctl poweroff" >&3
while kill -0 "$vm_pid" 2>/dev/null; do
    ((SECONDS < deadline)) || fail "VM shutdown timed out"
    sleep 1
done
wait "$vm_pid" || fail "VM exited unsuccessfully"
echo "VM shutdown complete in $(elapsed)"

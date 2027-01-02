#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
import json
import os
import socket
import subprocess
import sys
import time

SOCK_PATH = "/run/user/1000/bunt-cross-screen.sock"

def call(sock, f, req):
    sock.sendall((json.dumps(req) + "\n").encode("utf-8"))
    line = f.readline()
    if not line:
        raise RuntimeError(f"EOF from compositor on {req}")
    return json.loads(line)

def get_input_mode():
    env = os.environ.copy()
    env.setdefault("XDG_RUNTIME_DIR", "/run/user/1000")
    env.setdefault("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")
    out = subprocess.check_output(
        [
            "busctl", "--user", "call",
            "org.buntos.Compositor", "/org/buntos/Compositor",
            "org.buntos.Compositor1", "GetInputMode",
        ],
        env=env, text=True
    ).strip()
    if out.startswith("s \"") and out.endswith("\""):
        return out[3:-1]
    return out

def wait_mode(want, timeout=5.0):
    end = time.monotonic() + timeout
    last = ""
    while time.monotonic() < end:
        last = get_input_mode()
        if last == want:
            return last
        time.sleep(0.15)
    return last

def main():
    action = sys.argv[1]
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(SOCK_PATH)
    f = s.makefile("r", encoding="utf-8")
    try:
        if action == "snapshot":
            print(json.dumps(call(s, f, {"op": "snapshot"})["state"]))
        elif action == "check_local_hold":
            result = call(s, f, {"op": "enter_session", "x": 200.0, "y": 200.0, "lease_ms": 1000})
            if result["ok"]:
                call(s, f, {"op": "revoke"})
            assert result["resp"] == "entered" and not result["ok"] and result["reject_reason"] == "busy", result
            print(json.dumps(result))
        elif action == "enter_verify_hold":
            # Keep socket alive, verify mode becomes pointer, write flag, wait for sentinel removal
            flag = sys.argv[2]
            hold_secs = float(sys.argv[3]) if len(sys.argv) > 3 else 15.0
            r0 = call(s, f, {"op": "enter_session", "x": 200.0, "y": 200.0, "lease_ms": 4000})
            mode = wait_mode("pointer", 4.0)
            with open(flag, "w", encoding="utf-8") as fh:
                json.dump({"enter": r0, "mode": mode}, fh)
            end = time.monotonic() + hold_secs
            while time.monotonic() < end and os.path.exists(flag):
                call(s, f, {"op": "renew_lease", "lease_ms": 4000})
                time.sleep(0.4)
        elif action == "drag_horiz":
            x1, y, x2 = float(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4])
            r0 = call(s, f, {"op": "enter_session", "x": x1, "y": y, "lease_ms": 4000})
            r1 = call(s, f, {"op": "button", "button": "left", "pressed": True})
            time.sleep(0.08)
            for i in range(1, 13):
                xi = x1 + (x2 - x1) * i / 12.0
                call(s, f, {"op": "move_abs", "x": xi, "y": y})
                time.sleep(0.03)
            time.sleep(0.08)
            r2 = call(s, f, {"op": "button", "button": "left", "pressed": False})
            time.sleep(0.25)
            print(json.dumps({"enter": r0, "down": r1, "up": r2}))
        elif action == "renew_and_revoke":
            r0 = call(s, f, {"op": "enter_session", "x": 200.0, "y": 200.0, "lease_ms": 1500})
            assert r0["ok"], r0
            started = time.monotonic()
            while True:
                heartbeat = call(s, f, {"op": "renew_lease", "lease_ms": 1500})
                assert heartbeat["resp"] == "snapshot" and heartbeat["state"]["remote_active"], heartbeat
                held_for = time.monotonic() - started
                if held_for >= 2.25:
                    break
                time.sleep(0.10)
            mode_on = get_input_mode()
            r_rev = call(s, f, {"op": "revoke"})
            assert r_rev["resp"] == "ok", r_rev
            mode_off = wait_mode("touch", 4.0)
            second_enter = call(s, f, {"op": "enter_session", "x": 200.0, "y": 200.0, "lease_ms": 1000})
            assert second_enter["ok"], second_enter
            deadline = time.monotonic() + 4.0
            while True:
                state = call(s, f, {"op": "snapshot"})["state"]
                if not state["remote_active"]:
                    assert state["latched_revoke_reason"] == "lease_expired", state
                    break
                assert time.monotonic() < deadline, state
                time.sleep(0.10)
            print(json.dumps({
                "mode_on": mode_on, "mode_off": mode_off,
                "renewed_seconds": round(held_for, 2),
                "expired": state["latched_revoke_reason"],
                "mode_after_expiry": wait_mode("touch", 4.0),
            }))
        elif action == "warp_and_revoke":
            x, y = float(sys.argv[2]), float(sys.argv[3])
            r0 = call(s, f, {"op": "enter_session", "x": x, "y": y, "lease_ms": 2000})
            r_rev = call(s, f, {"op": "revoke"})
            mode_off = wait_mode("touch", 4.0)
            print(json.dumps({"enter": r0, "revoke": r_rev, "mode_off": mode_off}))
        elif action == "set_active_click":
            r0 = call(s, f, {"op": "set_active", "active": True, "lease_ms": 3000})
            mode = wait_mode("pointer", 4.0)
            r1 = call(s, f, {"op": "button", "button": "left", "pressed": True})
            time.sleep(0.06)
            r2 = call(s, f, {"op": "button", "button": "left", "pressed": False})
            time.sleep(0.25)
            print(json.dumps({"set_active": r0, "mode": mode, "down": r1, "up": r2}))
        elif action == "set_active_hscroll":
            dx = float(sys.argv[2])
            r0 = call(s, f, {"op": "set_active", "active": True, "lease_ms": 3000})
            mode = wait_mode("pointer", 4.0)
            r1 = call(s, f, {"op": "scroll", "dx": dx, "dy": 0.0, "is_stop": False})
            time.sleep(0.08)
            r2 = call(s, f, {"op": "scroll", "dx": 0.0, "dy": 0.0, "is_stop": True})
            time.sleep(0.25)
            print(json.dumps({"set_active": r0, "mode": mode, "scroll": r1, "stop": r2}))
        else:
            raise SystemExit(f"unknown action: {action}")
    finally:
        f.close()
        s.close()

if __name__ == "__main__":
    main()

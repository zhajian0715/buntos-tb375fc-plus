#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for TB375FC auto-brightness and greeter-brightness governance."""

import importlib.machinery
import importlib.util
import os
import tempfile
import unittest

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))


def load_script(name, rel_path):
    path = os.path.join(REPO_ROOT, rel_path)
    loader = importlib.machinery.SourceFileLoader(name, path)
    spec = importlib.util.spec_from_loader(name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


ab = load_script("auto_brightness", "bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/auto-brightness")
gb = load_script("greeter_brightness", "bsp/lenovo-tb375fc/mkosi.extra/usr/libexec/buntos/greeter-brightness")


class AutoBrightnessTests(unittest.TestCase):
    def test_offset_migration_and_separation(self):
        with tempfile.TemporaryDirectory() as tmp:
            conf = os.path.join(tmp, "auto-brightness")
            off = os.path.join(tmp, "auto-brightness-offset")
            with open(conf, "w", encoding="utf-8") as f:
                f.write("0.294\n")
            val = ab.read_and_migrate_offset(conf, off)
            self.assertAlmostEqual(val, 0.294, places=3)
            self.assertTrue(os.path.exists(off))
            # Removing enable marker and saving a new offset must NOT recreate enable marker.
            os.unlink(conf)
            ab.save_offset(-0.125, off)
            self.assertFalse(os.path.exists(conf))
            self.assertAlmostEqual(ab.read_and_migrate_offset(conf, off), -0.125, places=3)

    def test_steady_indoor_light_does_not_jump(self):
        ctrl = ab.AutoBrightnessController(mx=100, offset=0.0)
        # Initial settle at ~76 lux
        action, want = ctrl.step(76.0, cur=76, bl_power=0, now=1.0, is_active=True)
        self.assertEqual(action, "set")
        ctrl.ours = want
        # Simulate noisy indoor light around 76 lux (70..82 lux) — must produce zero changes.
        for idx, lux in enumerate([75, 76, 74, 77, 72, 76, 75, 78, 73, 76, 75, 76], start=1):
            action, val = ctrl.step(float(lux), cur=ctrl.ours, bl_power=0, now=1.0 + idx * 0.5, is_active=True)
            self.assertEqual(action, "none", f"unexpected move at step {idx} lux={lux}: {val}")

    def test_transient_zero_glitch_rejected_until_sustained(self):
        ctrl = ab.AutoBrightnessController(mx=100, offset=0.0)
        action, want = ctrl.step(120.0, cur=50, bl_power=0, now=0.0, is_active=True)
        self.assertEqual(action, "set")
        ctrl.ours = want
        # 5 seconds of 0-lux glitches must be ignored.
        for i in range(1, 11):
            action, _ = ctrl.step(0.0, cur=ctrl.ours, bl_power=0, now=i * 0.5, is_active=True)
            self.assertEqual(action, "none")
        # Once 0 lux persists >= 6s + median/settle ticks, it eventually dims cleanly.
        dimmed = False
        for i in range(12, 35):
            action, val = ctrl.step(0.0, cur=ctrl.ours, bl_power=0, now=i * 0.5, is_active=True)
            if action == "set":
                self.assertLess(val, ctrl.ours)
                dimmed = True
                break
        self.assertTrue(dimmed)

    def test_bl_power_and_resume_grace_block_moves_and_learning(self):
        ctrl = ab.AutoBrightnessController(mx=100, offset=0.0)
        ctrl.ours = 45
        ctrl.anchor = 1.8
        # DPMS blanked (bl_power=4) with brightness still 45 must reset and do nothing.
        action, _ = ctrl.step(5.0, cur=45, bl_power=4, now=10.0, is_active=True)
        self.assertEqual(action, "none")
        self.assertIsNone(ctrl.ours)
        # Resume grace window must also suppress actions.
        action, _ = ctrl.step(1000.0, cur=45, bl_power=0, now=10.5, is_active=True, in_resume_grace=True)
        self.assertEqual(action, "none")

    def test_manual_offset_requires_hold_and_active_session(self):
        ctrl = ab.AutoBrightnessController(mx=100, offset=0.0)
        action, want = ctrl.step(80.0, cur=50, bl_power=0, now=0.0, is_active=True)
        ctrl.ours = want
        # User drags slider to 70; must wait HOLD ticks before learning.
        for i in range(ab.HOLD):
            action, _ = ctrl.step(80.0, cur=70, bl_power=0, now=1.0 + i * 0.5, is_active=True)
            self.assertEqual(action, "none")
        action, learned = ctrl.step(80.0, cur=70, bl_power=0, now=5.0, is_active=True)
        self.assertEqual(action, "learned")
        self.assertGreater(learned, 0.0)

    def test_non_linear_panel_fades_linearly_in_level_space(self):
        steps_nl, _ = ab.compute_fade_steps(20, 60, 100, panel_scale="non-linear")
        steps_lin, _ = ab.compute_fade_steps(20, 60, 100, panel_scale="linear")
        self.assertTrue(steps_nl)
        self.assertEqual(steps_nl[-1][1], 60)
        # Midpoint of linear-in-level smoothstep from 20 -> 60 is ~40; gamma 2.2 midpoint is lower.
        mid_nl = steps_nl[len(steps_nl) // 2][1]
        mid_lin = steps_lin[len(steps_lin) // 2][1]
        self.assertGreater(mid_nl, mid_lin)

    def test_valid_session_path_rejects_root_and_empty(self):
        self.assertFalse(ab.LogindClient._valid_session_path(None))
        self.assertFalse(ab.LogindClient._valid_session_path(""))
        self.assertFalse(ab.LogindClient._valid_session_path("/"))
        self.assertTrue(ab.LogindClient._valid_session_path("/org/freedesktop/login1/session/_31"))
        client = ab.LogindClient.__new__(ab.LogindClient)
        client.bus = None
        self.assertIsNone(client.session_active_state("/"))
        self.assertFalse(client.is_active("/"))


class GreeterBrightnessTests(unittest.TestCase):
    def test_clamps_factory_75_without_als(self):
        self.assertEqual(gb.compute_greeter_target(75, 100, lux=None), 38)
        self.assertEqual(gb.compute_greeter_target(28, 100, lux=None), 28)

    def test_als_greeter_target_never_blinds(self):
        # Dark room (5 lux) after shutting down outdoors at 80 -> drops to comfortable dark level.
        t_dark = gb.compute_greeter_target(80, 100, lux=5.0)
        self.assertLess(t_dark, 35)
        # Indoor (76 lux) after factory 75 -> drops to ~51 or lower.
        t_indoor = gb.compute_greeter_target(75, 100, lux=76.0)
        self.assertLess(t_indoor, 60)


if __name__ == "__main__":
    unittest.main()

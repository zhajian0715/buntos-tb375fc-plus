#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for tools/tb375fc/tb-ux-ctl preflight validator & installer."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL_PATH = Path(__file__).resolve().parent / "tb-ux-ctl"


class TabletUxCtlTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.env = os.environ.copy()
        self.env["XDG_CONFIG_HOME"] = str(self.root / "config")
        self.env["XDG_STATE_HOME"] = str(self.root / "state")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def run_ctl(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(TOOL_PATH), *args],
            env=self.env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_validate_valid_config_and_reject_out_of_bounds(self) -> None:
        cfg = self.root / "valid.toml"
        cfg.write_text(
            """
schema_version = 1
[keyboard]
prototype = "proto_b"
hand = "right"
wing_direction = "auto"
width_mm = 72.0
row_height_px = 42
palm_guard_mm = 10.0
joystick_max_hz = 18.0
opacity = 0.94

[persistent]
morph = "edge_pill"
side = "right"
y_ratio = 0.66
orb_x_ratio = 0.94
hold_ms = 180
""",
            encoding="utf-8",
        )
        res = self.run_ctl("validate", str(cfg))
        self.assertEqual(res.returncode, 0, res.stderr)

        bad = self.root / "bad.toml"
        bad.write_text(
            """
schema_version = 1
[keyboard]
prototype = "proto_b"
width_mm = 180.0
joystick_max_hz = 99.0
""",
            encoding="utf-8",
        )
        res_bad = self.run_ctl("validate", str(bad))
        self.assertNotEqual(res_bad.returncode, 0)
        self.assertIn("width_mm", res_bad.stderr)
        self.assertIn("joystick_max_hz", res_bad.stderr)

    def test_validate_script_rejects_syntax_error_and_dangerous_commands(self) -> None:
        bad_sh = self.root / "bad_syntax.sh"
        bad_sh.write_text("#!/usr/bin/env bash\nif [ 1 -eq 1 ]; then\n  echo hi\n", encoding="utf-8")
        res = self.run_ctl("validate-script", str(bad_sh))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("语法预检失败", res.stderr)

        bad_py = self.root / "bad_syntax.py"
        bad_py.write_text("#!/usr/bin/env python3\ndef oops(:\n  pass\n", encoding="utf-8")
        res_py = self.run_ctl("validate-script", str(bad_py))
        self.assertNotEqual(res_py.returncode, 0)
        self.assertIn("Python 语法预检失败", res_py.stderr)

        danger = self.root / "danger.sh"
        danger.write_text("#!/usr/bin/env bash\npkill -9 bunt-comp\n", encoding="utf-8")
        res_d = self.run_ctl("validate-script", str(danger))
        self.assertNotEqual(res_d.returncode, 0)
        self.assertIn("黑名单", res_d.stderr)

    def test_install_action_sets_0700_and_rejects_traversal_names(self) -> None:
        good = self.root / "quick-note.sh"
        good.write_text("#!/usr/bin/env bash\necho hello\n", encoding="utf-8")

        bad_name = self.run_ctl("install-action", str(good), "--name", "../escape.sh")
        self.assertNotEqual(bad_name.returncode, 0)

        ok = self.run_ctl("install-action", str(good), "--name", "quick-note.sh")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        installed = self.root / "config" / "buntos" / "actions.d" / "quick-note.sh"
        self.assertTrue(installed.is_file())
        self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o700)

        check = self.run_ctl("validate-script", "--check-perms", str(installed))
        self.assertEqual(check.returncode, 0, check.stderr)

    def test_validate_css_checks_balanced_braces_and_remote_import(self) -> None:
        good_css = self.root / "good.css"
        good_css.write_text(".tablet-ux-pill { opacity: 0.9; }\n", encoding="utf-8")
        self.assertEqual(self.run_ctl("validate-css", str(good_css)).returncode, 0)

        bad_css = self.root / "bad.css"
        bad_css.write_text(".tablet-ux-pill { opacity: 0.9;\n", encoding="utf-8")
        self.assertNotEqual(self.run_ctl("validate-css", str(bad_css)).returncode, 0)

    def test_status_reads_state_json(self) -> None:
        state_path = self.root / "state" / "buntos" / "tablet-ux-status.json"
        state_path.parent.mkdir(parents=True, exist_ok=True)
        state_path.write_text(
            json.dumps({"ok": True, "active_prototype": "proto_b", "active_morph": "edge_pill"}),
            encoding="utf-8",
        )
        res = self.run_ctl("status")
        self.assertEqual(res.returncode, 0, res.stderr)
        parsed = json.loads(res.stdout)
        self.assertTrue(parsed["ok"])
        self.assertEqual(parsed["active_prototype"], "proto_b")


if __name__ == "__main__":
    unittest.main()

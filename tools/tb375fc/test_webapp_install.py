#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later

import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import time
import unittest


class WebappInstallTest(unittest.TestCase):
    tool = Path(__file__).with_name("tb-webapp-install")
    url = "https://office.example.invalid/a%20b?view=a&ref=$team"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.data = Path(temporary.name)
        self.env = {**os.environ, "XDG_DATA_HOME": str(self.data)}
        self.shortcut = self.data / "applications/tb-webapp-office.desktop"

    def install(self, *args):
        return subprocess.run([self.tool, *args], env=self.env, capture_output=True, text=True)

    def test_preserves_existing_shortcut(self):
        result = self.install("office", "办公门户", self.url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(stat.S_IMODE(self.shortcut.stat().st_mode), 0o600)
        original = self.shortcut.read_bytes()
        result = self.install("office", "已更新", "https://other.example.invalid")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.shortcut.read_bytes(), original)

    def test_rejects_unsafe_shortcuts(self):
        for args in [
            ("../office", "Office", self.url),
            ("office", "Office\nExec=other", self.url),
            ("office", "Office", "https://alice:secret@office.example.invalid"),
            ("office", "Office", "https://office.example.invalid/a\" invalid"),
            ("office", "Office", "https://office.example.invalid:99999"),
            ("office", "Office", "file:///tmp/not-a-site"),
        ]:
            with self.subTest(args=args):
                self.assertEqual(self.install(*args).returncode, 2)
        self.assertFalse(self.shortcut.parent.exists())

    @unittest.skipUnless(shutil.which("gio"), "needs GLib's desktop entry launcher")
    def test_desktop_launch_preserves_url_as_one_argument(self):
        result = self.install("office", "办公门户", self.url)
        self.assertEqual(result.returncode, 0, result.stderr)
        launcher = self.data / "launcher"
        launcher.write_text('#!/bin/sh\n' + 'printf "%s\\n" "$@" > "$0.args"\n', encoding="utf-8")
        launcher.chmod(0o700)
        entry = self.shortcut.read_text(encoding="utf-8")
        self.shortcut.write_text(entry.replace("/usr/local/bin/tb-webapp-launch", str(launcher)), encoding="utf-8")
        subprocess.run(["gio", "launch", self.shortcut], env=self.env, check=True)
        captured = launcher.with_suffix(".args")
        for _ in range(100):
            if captured.exists():
                break
            time.sleep(0.02)
        self.assertEqual(captured.read_text(encoding="utf-8").splitlines(), ["office", "office", self.url])


if __name__ == "__main__":
    unittest.main()

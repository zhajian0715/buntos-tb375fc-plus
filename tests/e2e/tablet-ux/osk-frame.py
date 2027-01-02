# SPDX-FileCopyrightText: 2026 buntOS contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare QEMU frames in the blank area below the GTK probe's last checkbox."""
from pathlib import Path
import sys


def read_ppm(path):
    magic, size, depth, pixels = path.read_bytes().split(b"\n", 3)
    width, height = map(int, size.split())
    if (magic, depth, width, height, len(pixels)) != (b"P6", b"255", 1280, 800, 1280 * 800 * 3):
        raise ValueError(f"Unexpected QEMU frame format or size: {size!r}")
    return pixels


def changed_panel_rows(before, current):
    # Ignore thin shadows and cursor pixels. A keyboard row spans many columns
    # in the previously blank part of the probe.
    for y in range(550, 800):
        row = y * 1280 * 3
        changed = sum(
            max(abs(before[i + channel] - current[i + channel]) for channel in range(3)) >= 12
            for i in range(row + 16 * 3, row + 1248 * 3, 4 * 3)
        )
        if changed >= 45:
            yield y


def nav_puck_bottom(before, current):
    # The probe has no blue controls here. The puck's blue dot is near the last
    # row of keys. Require space below it so a partially revealed frame cannot pass.
    for y in range(799, 649, -1):
        row = y * 1280 * 3
        for x in range(30, 1248):
            i = row + x * 3
            red, green, blue = current[i:i + 3]
            if blue > 160 and blue - red > 60 and green - red > 25:
                if current[i:i + 3] != before[i:i + 3]:
                    return y
    return None


def main():
    qmp_dir, socket, action, baseline = sys.argv[1:]
    sys.path.insert(0, qmp_dir)
    from qmp import Qmp

    reference = Path(baseline)
    if action == "capture":
        Qmp(socket).command("screendump", filename=str(reference))
        return

    frame = reference.with_name("current.ppm")
    Qmp(socket).command("screendump", filename=str(frame))
    before, current = read_ppm(reference), read_ppm(frame)
    rows = list(changed_panel_rows(before, current))
    if action == "floating":
        if len(rows) < 100 or rows[-1] >= 795:
            raise SystemExit(f"Floating keyboard missing or clipped: {len(rows)} panel rows, bottom={rows[-1:]}")
        puck = nav_puck_bottom(before, current)
        if puck is None or rows[-1] - puck < 12:
            raise SystemExit(f"Floating keyboard navigation row is not fully visible: puck={puck}, bottom={rows[-1]}")
        print(f"PASS [D1a-floating-unclipped]: panel bottom={rows[-1]}, navigation puck bottom={puck}")
    elif action == "docked":
        if len(rows) < 200 or rows[-1] != 799:
            raise SystemExit(f"Docked keyboard missing: {len(rows)} panel rows, bottom={rows[-1:]}")
        print(f"PASS [D1b-docked-frame]: background differs on {len(rows)} rows, bottom=799")
    elif action == "hidden":
        if rows:
            raise SystemExit(f"Keyboard still visible below the last checkbox: {rows[0]}–{rows[-1]}")
        print("PASS [D1-keyboard-hidden]: lower frame matches the pre-keyboard view")
    else:
        raise SystemExit(f"Unknown frame action: {action}")


if __name__ == "__main__":
    main()

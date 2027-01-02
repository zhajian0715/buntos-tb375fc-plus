// SPDX-License-Identifier: GPL-3.0-or-later
// Follow the Wayland window's refresh driver. Positive layout.frame_rate
// values force a software timer, including on lower-power display modes.
pref("layout.frame_rate", -1);
pref("widget.wayland.vsync.enabled", true);

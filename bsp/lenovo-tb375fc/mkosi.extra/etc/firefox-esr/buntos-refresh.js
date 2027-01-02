// SPDX-License-Identifier: GPL-3.0-or-later
// TB375FC panel ceiling. Gecko ESR 153 otherwise delivers 60 Hz page ticks
// even when Wayland announces 120/144 Hz. This is a default, not a lock.
// The software refresh driver may run ahead of lower display modes.
pref("layout.frame_rate", 144);
